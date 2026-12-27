//! The end of this process without being told: the Node host's pid is gone, or
//! nobody is connected.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// How often both are looked at.
const LOOK: Duration = Duration::from_secs(1);
/// Looks in a row without any connection, after which the process ends: 30 s.
/// Counted, not timed, so a standstill of the machine uses up only one.
const LOOKS_ALONE: u32 = 30;

/// The Node host's open record. Opened before the file lock, watched after it.
pub struct Node {
    pid: i32,
    watch: Watch,
}

/// Opens `pid`'s record; exits this process at once if `pid` is gone, or is
/// not the process with this `start` time.
pub fn open_node(pid: i32, start: Option<u64>) -> Option<Node> {
    open(pid, start).map(|watch| Node { pid, watch })
}

/// The open connections, whoever is at the other end.
#[derive(Default)]
pub struct Peers(Mutex<Seen>);

#[derive(Default)]
struct Seen {
    open: usize,
    /// Looks since the start or the end of the last connection.
    alone: u32,
}

/// One open connection.
pub struct Present(Arc<Peers>);

impl Peers {
    pub fn enter(self: &Arc<Self>) -> Present {
        self.seen().open += 1;
        Present(Arc::clone(self))
    }

    /// One look: whether there was nobody for too long.
    fn is_left(&self) -> bool {
        let mut seen = self.seen();
        if seen.open > 0 {
            return false;
        }
        seen.alone += 1;
        // The first look may come right after the end of the last connection.
        seen.alone > LOOKS_ALONE
    }

    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Drop for Present {
    fn drop(&mut self) {
        let mut seen = self.0.seen();
        seen.open -= 1;
        seen.alone = 0;
    }
}

/// Exits this process once `node` is gone, or once nobody was connected for
/// 30 s: no supervisor and no host is left that would end it.
pub fn watch(node: Option<Node>, peers: Arc<Peers>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(LOOK);
        if let Some(Node { pid, watch }) = &node {
            if watch.is_gone() {
                exit_gone(*pid);
            }
        }
        if peers.is_left() {
            iso4_core::log!("[iso4-v8] nobody is connected, exiting");
            std::process::exit(0);
        }
    });
}

fn exit_gone(pid: i32) -> ! {
    iso4_core::log!("[iso4-v8] node host pid {pid} is gone, exiting");
    std::process::exit(0);
}

/// The state (field 3) of a `/proc/<pid>/stat` line, read after the last `)`
/// since comm may hold spaces and `)`.
#[cfg(any(target_os = "linux", test))]
fn parse_stat(line: &str) -> Option<char> {
    let (_, rest) = line.rsplit_once(')')?;
    rest.split_ascii_whitespace().next()?.chars().next()
}

/// The start time (field 22) of the same line.
#[cfg(any(target_os = "linux", test))]
fn parse_start(line: &str) -> Option<u64> {
    let (_, rest) = line.rsplit_once(')')?;
    rest.split_ascii_whitespace().nth(19)?.parse().ok()
}

/// A failed open of `/proc/<pid>/stat` means gone only if the pid is gone:
/// ENOENT may also be a `/proc` that hides the pid, so `kill` decides.
#[cfg(any(target_os = "linux", test))]
fn gone_at_open(open_errno: Option<i32>, kill_errno: impl FnOnce() -> Option<i32>) -> bool {
    match open_errno {
        Some(libc::ESRCH) => true,
        Some(libc::ENOENT) => kill_errno() == Some(libc::ESRCH),
        _ => false,
    }
}

#[cfg(target_os = "linux")]
use imp::{open, Watch};

#[cfg(target_os = "linux")]
mod imp {
    use std::fs::File;
    use std::os::unix::fs::FileExt;

    /// The open record is bound to one process, so a reused pid cannot answer.
    pub struct Watch(File);

    pub fn open(pid: i32, start: Option<u64>) -> Option<Watch> {
        let e = match File::open(format!("/proc/{pid}/stat")) {
            Ok(file) => {
                let watch = Watch(file);
                let found = watch.line().ok().and_then(|line| super::parse_start(&line));
                if start.is_some() && found.is_some() && found != start {
                    super::exit_gone(pid);
                }
                return Some(watch);
            }
            Err(e) => e,
        };
        // Before the file and syscall locks, so `kill` is still allowed here.
        let kill_errno = || {
            // SAFETY: signal 0 sends nothing; it only checks that the pid exists.
            match unsafe { libc::kill(pid, 0) } {
                0 => None,
                _ => std::io::Error::last_os_error().raw_os_error(),
            }
        };
        if super::gone_at_open(e.raw_os_error(), kill_errno) {
            super::exit_gone(pid);
        }
        iso4_core::log!("[iso4-v8] cannot watch node host pid {pid}: {e}");
        None
    }

    impl Watch {
        /// Exited or a zombie. Any other error or an empty read counts as alive.
        pub fn is_gone(&self) -> bool {
            match self.line() {
                Ok(line) => matches!(super::parse_stat(&line), Some('Z' | 'X')),
                Err(e) => e.raw_os_error() == Some(libc::ESRCH),
            }
        }

        fn line(&self) -> std::io::Result<String> {
            let mut buf = [0u8; 4096];
            let n = self.0.read_at(&mut buf, 0)?;
            // comm may end in a cut UTF-8 character.
            Ok(String::from_utf8_lossy(&buf[..n]).into_owned())
        }
    }
}

/// One read of a pid's process record. The start value is opaque: it is only
/// compared for equality on this machine.
#[cfg(not(target_os = "linux"))]
enum Record {
    Start(u64),
    Zombie,
    Unreadable,
}

#[cfg(not(target_os = "linux"))]
pub struct Watch {
    pid: i32,
    start: Option<u64>,
}

#[cfg(not(target_os = "linux"))]
fn open(pid: i32, start: Option<u64>) -> Option<Watch> {
    let start = start.or_else(|| match imp::record(pid) {
        Record::Start(s) => Some(s),
        Record::Zombie | Record::Unreadable => None,
    });
    Some(Watch { pid, start })
}

#[cfg(not(target_os = "linux"))]
impl Watch {
    /// Dead, zombie or reused. A record that cannot be read counts as alive.
    fn is_gone(&self) -> bool {
        // SAFETY: signal 0 sends nothing; it only checks that the pid exists.
        if unsafe { libc::kill(self.pid, 0) } != 0 {
            return std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        }
        match imp::record(self.pid) {
            Record::Zombie => true,
            Record::Start(now) => self.start.is_some_and(|s| s != now),
            Record::Unreadable => false,
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::Record;

    pub fn record(pid: i32) -> Record {
        // SAFETY: proc_bsdinfo is plain integers and byte arrays; all zeros is valid.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: `info` is a writable buffer of exactly `size` bytes.
        let n = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
        };
        if n == size {
            return Record::Start(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec);
        }
        // A pid that `kill` still reaches but has no BSD info is a zombie.
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => Record::Zombie,
            _ => Record::Unreadable,
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod imp {
    use super::Record;

    pub fn record(_pid: i32) -> Record {
        Record::Unreadable
    }
}

#[cfg(test)]
mod tests {
    use super::{gone_at_open, parse_start, parse_stat, Peers, LOOKS_ALONE};
    use std::sync::Arc;

    /// Looks until the process would end, at most `most` of them.
    fn looks(peers: &Peers, most: u32) -> Option<u32> {
        (1..=most).find(|_| peers.is_left())
    }

    #[test]
    fn a_process_that_nobody_ever_connected_to_ends() {
        let peers = Arc::new(Peers::default());
        assert_eq!(looks(&peers, 100), Some(LOOKS_ALONE + 1));
    }

    #[test]
    fn a_process_ends_only_long_after_its_last_connection() {
        let peers = Arc::new(Peers::default());
        assert_eq!(looks(&peers, LOOKS_ALONE), None);
        let (one, other) = (peers.enter(), peers.enter());
        assert_eq!(looks(&peers, 100), None);
        drop(one);
        assert_eq!(looks(&peers, 100), None, "one is left");
        drop(other);
        assert_eq!(looks(&peers, LOOKS_ALONE), None);
        // One that comes and goes between two looks counts too.
        drop(peers.enter());
        assert_eq!(looks(&peers, 100), Some(LOOKS_ALONE + 1));
    }

    fn line(comm: &str, state: char) -> String {
        // Fields 4..=21 are filler, then a full line's tail.
        let filler = (4..=21)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        format!("123 ({comm}) {state} {filler} 4242 999 1000\n")
    }

    #[test]
    fn reads_the_state() {
        assert_eq!(parse_stat(&line("node", 'S')), Some('S'));
        assert_eq!(parse_start(&line("a) b", 'S')), Some(4242));
    }

    #[test]
    fn a_paren_and_space_in_comm_do_not_shift_the_fields() {
        assert_eq!(parse_stat(&line("a) b", 'R')), Some('R'));
    }

    #[test]
    fn reads_a_zombie_state() {
        assert_eq!(parse_stat(&line("node", 'Z')), Some('Z'));
    }

    #[test]
    fn a_comm_cut_inside_a_utf8_character_still_parses() {
        let mut bytes = b"123 (".to_vec();
        bytes.extend_from_slice(&[0xc3, 0xa4].repeat(7));
        bytes.push(0xc3);
        let tail = line("x", 'Z');
        bytes.extend_from_slice(&tail.as_bytes()[tail.find(')').unwrap()..]);
        let text = String::from_utf8_lossy(&bytes);
        assert_eq!(parse_stat(&text), Some('Z'));
    }

    #[test]
    fn a_truncated_line_is_none() {
        let full = line("node", 'S');
        let cut = &full[..=full.find(')').unwrap()];
        assert_eq!(parse_stat(cut), None);
        assert_eq!(parse_stat("123 (node"), None);
    }

    #[test]
    fn an_open_without_the_pid_asks_kill() {
        // Gone: the pid no longer exists.
        assert!(gone_at_open(Some(libc::ENOENT), || Some(libc::ESRCH)));
        // Alive but hidden (hidepid across uids) or no /proc: stay up, no watch.
        assert!(!gone_at_open(Some(libc::ENOENT), || None));
        assert!(!gone_at_open(Some(libc::ENOENT), || Some(libc::EPERM)));
    }

    #[test]
    fn other_open_errors_never_ask_kill() {
        let no_kill = || -> Option<i32> { panic!("kill asked") };
        assert!(gone_at_open(Some(libc::ESRCH), no_kill));
        assert!(!gone_at_open(Some(libc::EACCES), no_kill));
        assert!(!gone_at_open(None, no_kill));
    }
}
