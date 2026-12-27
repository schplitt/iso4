//! What is known about a child that died: the table it noted its programs in,
//! and its one line on the error log, `[iso4-pool] crash-record ` and a JSON
//! object (DESIGN.md §17).

use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::os::fd::AsRawFd as _;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use iso4_types::activity::{Load, Snapshot, BYTES};

use crate::hang::Hang;
use crate::layout::ChildId;
use crate::slot::{CrashFile, Culprit, GoneCause};

/// The bound of the JSON object. Programs that do not fit are counted.
const MAX_BYTES: usize = 3 * 1024;
/// Room for what follows the programs.
const TAIL_BYTES: usize = 256;

/// What a dead child left behind.
pub(crate) struct Remains {
    /// Its own end, if that came before the supervisor killed it.
    pub(crate) ended: Option<GoneCause>,
    pub(crate) crash: CrashFile,
    /// `None` if there is no table that can be read.
    pub(crate) activity: Option<Snapshot>,
    /// It is an old directory in which nothing shows that a child ever ran.
    pub(crate) no_trace: bool,
}

impl Remains {
    pub(crate) const NONE: Self = Self {
        ended: None,
        crash: CrashFile::Missing,
        activity: None,
        no_trace: false,
    };

    /// Whether the child had failed before the supervisor killed it.
    pub(crate) fn failed_itself(&self) -> bool {
        matches!(&self.ended, Some(GoneCause::Exited(status)) if !status.success())
    }
}

/// A child's activity table, held from before its start until it is read.
pub(crate) struct Table {
    file: File,
    #[cfg(target_os = "linux")]
    _resident: Resident,
}

/// Keeps the pages of a table in memory while it lives: once the child is gone,
/// reading them could otherwise wait for a swap disk.
#[cfg(target_os = "linux")]
struct Resident(*mut libc::c_void);

// SAFETY: the mapping belongs to the process, and nobody reads through it.
#[cfg(target_os = "linux")]
unsafe impl Send for Resident {}

#[cfg(target_os = "linux")]
impl Resident {
    fn of(file: &File) -> io::Result<Self> {
        let (kind, fd) = (libc::MAP_SHARED, file.as_raw_fd());
        // SAFETY: a new mapping of an open file of this size.
        let start =
            unsafe { libc::mmap(std::ptr::null_mut(), BYTES, libc::PROT_READ, kind, fd, 0) };
        if start == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let resident = Self(start);
        // SAFETY: exactly the mapping above.
        match unsafe { libc::mlock(start, BYTES) } {
            0 => Ok(resident),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for Resident {
    fn drop(&mut self) {
        // SAFETY: the mapping that `of` made; nothing refers to it.
        unsafe { libc::munmap(self.0, BYTES) };
    }
}

impl Table {
    /// Creates an empty one, in memory and locked there: a turn that writes to it
    /// must never wait for a disk. Nobody can change its size.
    #[cfg(target_os = "linux")]
    pub(crate) fn create(_child_dir: &Path) -> io::Result<Self> {
        use std::os::fd::FromRawFd as _;
        let create = |flags: libc::c_uint| {
            // SAFETY: plain syscall with a valid name.
            let fd = unsafe { libc::memfd_create(c"iso4-activity".as_ptr(), flags) };
            if fd == -1 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: just opened, and nothing else has it.
            Ok(unsafe { File::from_raw_fd(fd) })
        };
        let flags = libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING;
        // Linux before 6.3 does not know the additional flag.
        let file = create(flags | libc::MFD_NOEXEC_SEAL).or_else(|_| create(flags))?;
        file.set_len(BYTES as u64)?;
        let seals = libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
        // SAFETY: plain syscall on an open descriptor.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let _resident = Resident::of(&file)?;
        above_stderr(file).map(|file| Self { file, _resident })
    }

    /// Creates an empty one as an owner-only file in the child's directory, with
    /// every block there: a write to a missing one could end the child.
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn create(child_dir: &Path) -> io::Result<Self> {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(child_dir.join("activity"))?;
        file.write_all(&vec![0; BYTES])?;
        above_stderr(file).map(|file| Self { file })
    }

    /// Leaves it open in the process that `command` starts, for as long as this
    /// value lives.
    pub(crate) fn hand_over(&self, command: &mut Command) {
        let fd = self.file.as_raw_fd();
        command.arg("--activity-fd").arg(fd.to_string());
        let keep_open = move || {
            // In the new process only: another child started now must not get it.
            // SAFETY: plain syscall on an open descriptor.
            match unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } {
                -1 => Err(io::Error::last_os_error()),
                _ => Ok(()),
            }
        };
        // SAFETY: the closure only makes one async-signal-safe call.
        unsafe { command.pre_exec(keep_open) };
    }

    /// What it says once the child is gone.
    pub(crate) fn read(&self) -> Option<Snapshot> {
        let mut file = &self.file;
        let mut bytes = Vec::with_capacity(BYTES + 1);
        file.seek(SeekFrom::Start(0)).ok()?;
        let read = file.take(BYTES as u64 + 1).read_to_end(&mut bytes);
        read.ok().and_then(|_| Snapshot::read(&bytes))
    }
}

/// The child has its own first three descriptors.
fn above_stderr(file: File) -> io::Result<File> {
    if file.as_raw_fd() > libc::STDERR_FILENO {
        return Ok(file);
    }
    Err(io::Error::other("a standard stream is closed"))
}

/// The JSON object for this end; `None` if it was wanted or nothing had started.
pub(crate) fn crash_record(
    id: ChildId,
    cause: &GoneCause,
    culprit: Culprit,
    remains: &Remains,
    now: SystemTime,
) -> Option<String> {
    let cause = match cause {
        // The supervisor gave it up and killed it, unless it died before that.
        GoneCause::Handshake(_) | GoneCause::ConnectionLost => remains.ended.as_ref()?,
        // The stop came first, but it had crashed by then.
        GoneCause::Stopped if remains.failed_itself() => remains.ended.as_ref()?,
        GoneCause::ReapedElsewhere if remains.no_trace => return None,
        cause => cause,
    };
    let (reason, code, signal) = match cause {
        GoneCause::Exited(status) => match status.signal() {
            Some(signal) => ("signal", None, Some(signal)),
            None => ("exit", status.code(), None),
        },
        GoneCause::ReapedElsewhere => ("unknown", None, None),
        GoneCause::Hung(Hang::Silent) => ("hang-silent", None, None),
        GoneCause::Hung(Hang::Turn(_)) => ("hang-turn", None, None),
        GoneCause::ContainerFull { .. } => ("container-full", None, None),
        GoneCause::Spawn(_)
        | GoneCause::NoMemory(_)
        | GoneCause::NoRoom
        | GoneCause::Version(_)
        | GoneCause::Handshake(_)
        | GoneCause::ConnectionLost
        | GoneCause::Idle
        | GoneCause::Stopped
        | GoneCause::Surplus => return None,
    };
    let number = |n: Option<i32>| n.map_or("null".to_string(), |n| n.to_string());
    let claimed = match &remains.crash {
        CrashFile::Untrusted(line) => claimed_cause(line),
        CrashFile::Empty | CrashFile::Missing => None,
    };
    let claimed = claimed.map_or("null".to_string(), |cause| format!("\"{cause}\""));
    let culprit = match culprit {
        Culprit::True => "true",
        Culprit::False => "false",
        Culprit::Unknown => "\"unknown\"",
    };
    let time = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let mut json = format!(
        "{{\"time\":{},\"child\":\"{id}\",\"reason\":\"{reason}\",\"exitCode\":{},\
         \"signal\":{},\"claimedCause\":{claimed},\"culprit\":{culprit},\"activity\":",
        time.as_millis(),
        number(code),
        number(signal),
    );
    match &remains.activity {
        Some(activity) => push_activity(&mut json, activity),
        None => json.push_str("null"),
    }
    json.push('}');
    Some(json)
}

fn push_activity(json: &mut String, activity: &Snapshot) {
    let mut programs: Vec<_> = activity.programs.iter().collect();
    // Those cut off last are the least likely to matter.
    programs.sort_by(|a, b| {
        let weight = |load: Load| (load.on_cpu, load.running);
        weight(b.load)
            .cmp(&weight(a.load))
            .then_with(|| (&a.id, a.hash).cmp(&(&b.id, b.hash)))
    });
    let mut left_out = 0;
    let mut more = activity.more;
    json.push_str("{\"programs\":[");
    for program in programs {
        let mut entry = String::from(if json.ends_with('[') { "" } else { "," });
        entry.push_str("{\"program\":");
        match &program.id {
            Some(id) => push_escaped(&mut entry, id),
            None => entry.push_str("null"),
        }
        entry.push_str(",\"version\":\"");
        for byte in program.hash {
            let _ = write!(entry, "{byte:02x}");
        }
        let _ = write!(entry, "\",{}}}", load(program.load));
        if left_out == 0 && json.len() + entry.len() + TAIL_BYTES <= MAX_BYTES {
            json.push_str(&entry);
        } else {
            left_out += 1;
            more.running = more.running.saturating_add(program.load.running);
            more.on_cpu = more.on_cpu.saturating_add(program.load.on_cpu);
        }
    }
    let _ = write!(
        json,
        "],\"more\":{{\"programs\":{left_out},{}}},\"unavailable\":{}}}",
        load(more),
        activity.unavailable
    );
}

fn load(load: Load) -> String {
    format!("\"running\":{},\"onCpu\":{}", load.running, load.on_cpu)
}

/// A JSON string of printable ASCII only, so no name can end the line, look
/// like another entry or steer a terminal.
fn push_escaped(json: &mut String, text: &str) {
    json.push('"');
    for c in text.chars() {
        match c {
            '"' | '\\' => json.extend(['\\', c]),
            ' '..='~' => json.push(c),
            _ => {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    let _ = write!(json, "\\u{unit:04x}");
                }
            }
        }
    }
    json.push('"');
}

/// The cause a crash line names, if it is one that the child can write
/// (`crates/server/src/crash.rs`). Code that escaped can write any of them.
fn claimed_cause(line: &[u8]) -> Option<&'static str> {
    const KNOWN: [&str; 10] = [
        "oom-heap",
        "oom-other",
        "v8-fatal",
        "seccomp",
        "SIGSEGV",
        "SIGBUS",
        "SIGTRAP",
        "SIGABRT",
        "SIGILL",
        "SIGSYS",
    ];
    let rest = line.strip_prefix(b"[iso4-v8] fatal cause=")?;
    let word = rest.split(|b| b.is_ascii_whitespace()).next()?;
    KNOWN.into_iter().find(|known| known.as_bytes() == word)
}

#[cfg(test)]
mod tests {
    use super::*;
    use iso4_types::activity::Program;
    use std::process::ExitStatus;
    use std::time::Duration;

    const ID: ChildId = ChildId {
        incarnation: 3,
        n: 7,
    };

    fn killed_by(signal: i32) -> GoneCause {
        GoneCause::Exited(ExitStatus::from_raw(signal))
    }

    fn record(cause: &GoneCause, remains: &Remains) -> Option<String> {
        let now = UNIX_EPOCH + Duration::from_millis(1_234);
        crash_record(ID, cause, Culprit::Unknown, remains, now)
    }

    fn program(id: &str, hash: u8, running: u32, on_cpu: u32) -> Program {
        Program {
            id: Some(id.to_string()),
            hash: [hash; 16],
            load: Load { running, on_cpu },
        }
    }

    fn with_programs(programs: Vec<Program>) -> Remains {
        let activity = Snapshot {
            programs,
            ..Snapshot::default()
        };
        Remains {
            ended: None,
            crash: CrashFile::Empty,
            activity: Some(activity),
            no_trace: false,
        }
    }

    #[test]
    fn a_record_has_this_shape() {
        let one_off = Program {
            id: None,
            ..program("", 2, 4, 1)
        };
        let remains = Remains {
            ended: None,
            crash: CrashFile::Untrusted(b"[iso4-v8] fatal cause=SIGSEGV key=\"k\"\n".to_vec()),
            activity: Some(Snapshot {
                programs: vec![
                    program("idle one", 1, 2, 0),
                    program("busy", 0xab, 5, 1),
                    one_off,
                ],
                more: Load {
                    running: 5,
                    on_cpu: 0,
                },
                unavailable: 6,
            }),
            no_trace: false,
        };
        let expected = "{\"time\":1234,\"child\":\"3.7\",\"reason\":\"signal\",\"exitCode\":null,\
            \"signal\":11,\"claimedCause\":\"SIGSEGV\",\"culprit\":\"unknown\",\"activity\":\
            {\"programs\":[\
            {\"program\":\"busy\",\"version\":\"abababababababababababababababab\",\"running\":5,\"onCpu\":1},\
            {\"program\":null,\"version\":\"02020202020202020202020202020202\",\"running\":4,\"onCpu\":1},\
            {\"program\":\"idle one\",\"version\":\"01010101010101010101010101010101\",\"running\":2,\"onCpu\":0}],\
            \"more\":{\"programs\":0,\"running\":5,\"onCpu\":0},\"unavailable\":6}}";
        assert_eq!(
            record(&killed_by(libc::SIGSEGV), &remains).unwrap(),
            expected
        );
    }

    #[test]
    fn only_a_death_nobody_wanted_has_a_record() {
        let why = String::new;
        let exited = GoneCause::Exited(ExitStatus::from_raw(1 << 8));
        let full = GoneCause::ContainerFull {
            used_bytes: 1,
            limit_bytes: 1,
            rss_bytes: 1,
        };
        for (cause, reason, code, signal) in [
            (killed_by(libc::SIGKILL), "signal", "null", "9"),
            (exited, "exit", "1", "null"),
            (GoneCause::ReapedElsewhere, "unknown", "null", "null"),
            (GoneCause::Hung(Hang::Silent), "hang-silent", "null", "null"),
            (full, "container-full", "null", "null"),
        ] {
            let expected = format!(
                "{{\"time\":1234,\"child\":\"3.7\",\"reason\":\"{reason}\",\"exitCode\":{code},\
                 \"signal\":{signal},\"claimedCause\":null,\"culprit\":\"unknown\",\"activity\":null}}"
            );
            assert_eq!(record(&cause, &Remains::NONE), Some(expected));
        }
        for cause in [
            GoneCause::Spawn(why()),
            GoneCause::NoMemory(why()),
            GoneCause::NoRoom,
            GoneCause::Version(why()),
            GoneCause::Handshake(why()),
            GoneCause::ConnectionLost,
            GoneCause::Idle,
            GoneCause::Stopped,
            GoneCause::Surplus,
        ] {
            assert_eq!(record(&cause, &Remains::NONE), None, "{cause:?}");
        }
        // Given up, but it died before the kill.
        let died = Remains {
            ended: Some(killed_by(libc::SIGSEGV)),
            ..Remains::NONE
        };
        for cause in [GoneCause::Handshake(why()), GoneCause::ConnectionLost] {
            let json = record(&cause, &died).unwrap();
            assert!(json.contains("\"reason\":\"signal\",\"exitCode\":null,\"signal\":11,"));
        }
        assert_eq!(record(&GoneCause::Idle, &died), None);
    }

    #[test]
    fn a_name_cannot_leave_its_string() {
        let names = [
            (
                "a\nb\rc\x1b[31md\0\x7f",
                r"a\u000ab\u000dc\u001b[31md\u0000\u007f",
            ),
            ("q\"b\\", r#"q\"b\\"#),
            // Line and paragraph separator, C1 control, bidi override and isolate.
            (
                "\u{2028}\u{2029}\u{9b}\u{202e}\u{2066}",
                r"\u2028\u2029\u009b\u202e\u2066",
            ),
            ("é😀", r"\u00e9\ud83d\ude00"),
            (
                "x\"}]}}\n[iso4-pool] crash-record {\"culprit\":true}",
                r#"x\"}]}}\u000a[iso4-pool] crash-record {\"culprit\":true}"#,
            ),
        ];
        for (name, escaped) in names {
            let remains = with_programs(vec![program(name, 0xcd, 1, 0)]);
            let json = record(&killed_by(libc::SIGABRT), &remains).unwrap();
            let hash = "cd".repeat(16);
            let entry = format!("{{\"program\":\"{escaped}\",\"version\":\"{hash}\",");
            assert!(json.contains(&entry), "{json}");
            assert!(json.bytes().all(|b| (b' '..=b'~').contains(&b)), "{json}");
            assert!(json.contains("\"culprit\":\"unknown\""), "{json}");
        }
    }

    #[test]
    fn a_record_is_bounded_and_counts_what_it_leaves_out() {
        // Every character takes six.
        let long = "\u{1}".repeat(196);
        let mut programs: Vec<_> = (0..256)
            .map(|n| program(&format!("{n:03}{long}"), 1, 1, 0))
            .collect();
        programs.push(program("on a core", 2, 1, 1));
        let remains = with_programs(programs);
        let json = record(&killed_by(libc::SIGSEGV), &remains).unwrap();
        assert!(json.len() <= MAX_BYTES, "{}", json.len());
        let shown = json.matches("\"version\"").count();
        assert!(shown > 1, "{json}");
        assert!(json.contains("[{\"program\":\"on a core\""), "{json}");
        let left_out = 257 - shown;
        let more =
            format!("\"more\":{{\"programs\":{left_out},\"running\":{left_out},\"onCpu\":0}}");
        assert!(json.contains(&more), "{json}");

        // The largest numbers fit into the room for what follows the programs.
        let mut remains = remains;
        let all = Load {
            running: u32::MAX,
            on_cpu: u32::MAX,
        };
        if let Some(activity) = &mut remains.activity {
            activity.programs.truncate(256);
            (activity.more, activity.unavailable) = (all, u32::MAX);
        }
        let json = record(&killed_by(libc::SIGSEGV), &remains).unwrap();
        assert!(json.len() <= MAX_BYTES, "{}", json.len());
    }

    #[test]
    fn a_crash_line_only_names_a_known_cause() {
        let cause = |line: &[u8]| claimed_cause(line);
        assert_eq!(
            cause(b"[iso4-v8] fatal cause=seccomp syscall=41\n"),
            Some("seccomp")
        );
        assert_eq!(cause(b"[iso4-v8] fatal cause=SIGSYS\n"), Some("SIGSYS"));
        assert_eq!(cause(b"[iso4-v8] fatal cause=\"},\"culprit\":true\n"), None);
        assert_eq!(cause(b"[iso4-v8] fatal cause=oom-heaps\n"), None);
        assert_eq!(cause(b"fatal cause=seccomp\n"), None);
        assert_eq!(cause(b""), None);
        assert_eq!(cause(&[0xff; 64]), None);
    }

    #[test]
    fn a_child_writes_the_table_it_is_handed_and_no_other_process_has_it() {
        let dir = std::env::temp_dir().join(format!("iso4-record-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let table = Table::create(&dir).unwrap();
        let fd = table.file.as_raw_fd();
        assert_eq!(table.read(), None, "no child has written to it");
        // SAFETY: plain syscall on an open descriptor.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);

        let run = |command: &mut Command| command.status().unwrap().success();
        let script = "eval \"printf iso4act1 >&$2\"";
        let mut command = Command::new("bash");
        command.args(["-c", script, "sh"]);
        table.hand_over(&mut command);
        // The child writes from the start; the read above moved on.
        (&table.file).rewind().unwrap();
        assert!(run(&mut command));
        let test = format!("! (: >&{fd}) 2>/dev/null");
        assert!(run(Command::new("bash").args(["-c", &test])));
        // The magic word is a number, so its bytes are in the machine's order.
        let expected = cfg!(target_endian = "big").then(Snapshot::default);
        assert_eq!(table.read(), expected);

        #[cfg(target_os = "linux")]
        for len in [0, BYTES as u64 + 1] {
            assert!(table.file.set_len(len).is_err(), "{len}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
