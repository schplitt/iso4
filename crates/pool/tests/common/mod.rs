//! The supervisor program as a host sees it: the start lines and `ctl.sock`.

use std::io::{Read as _, Write as _};
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use iso4_wire::frame::VERSION;

pub const TIMEOUT: Duration = Duration::from_secs(60);

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new() -> Self {
        // Two tests can read the same time, on macOS it counts microseconds only.
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let name = format!("iso4-sup-{}-{n}-{}", std::process::id(), nanos.as_nanos());
        let path = std::env::temp_dir().join(name);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Message {
    Ready {
        id: u64,
        pid: u32,
        socket: PathBuf,
    },
    Gone {
        id: u64,
        was_ready: bool,
        other_version: bool,
        no_memory: bool,
        container_full: bool,
        /// 0 unknown, 1 an exit code, 2 a signal.
        exit: (u8, i32),
        retry_ms: u32,
        text: String,
    },
    Unavailable {
        no_memory: bool,
        text: String,
    },
}

/// As [`run`]; a start that worked must also name the directory, which is left out.
pub fn start(program: &Path, dir: &Path, binary: &Path) -> Vec<String> {
    start_logging(program, dir, binary, Stdio::inherit())
}

/// As [`start`], with this as the error log of the supervisor and its processes.
pub fn start_logging(program: &Path, dir: &Path, binary: &Path, log: Stdio) -> Vec<String> {
    let mut lines = run(program, dir, binary, log);
    if lines.last().is_some_and(|last| last.starts_with("dir ")) {
        assert_eq!(lines.pop(), Some(format!("dir {}", dir.display())));
    }
    lines
}

/// Starts the program for `binary` with this process as the host; returns what
/// it said, once the first process is over.
pub fn run(program: &Path, dir: &Path, binary: &Path, log: Stdio) -> Vec<String> {
    let pid = std::process::id().to_string();
    let args = ["--node-pid", &pid, "--warm-budget-bytes", "1000000000"];
    let mut command = Command::new(program);
    command.args(["--dir".as_ref(), dir.as_os_str()]);
    command.args(["--binary".as_ref(), binary.as_os_str()]);
    command.args(args).args(["--host-reserve-bytes", "0"]);
    // Its output ends with the start although the supervisor goes on.
    let output = command.stdin(Stdio::null()).stderr(log).output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    text.lines().map(str::to_string).collect()
}

/// A member without settings of its own, welcomed.
pub fn join(dir: &Path) -> UnixStream {
    let mut stream = UnixStream::connect(dir.join("ctl.sock")).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    stream.write_all(&join_frame(VERSION, &[0; 6])).unwrap();
    let (kind, _) = frame(&mut stream).unwrap();
    assert_eq!(kind, 4, "not welcome");
    stream
}

/// `Join` with what follows the version.
pub fn join_frame(version: &str, rest: &[u8]) -> Vec<u8> {
    let mut bytes = ((1 + 4 + version.len() + rest.len()) as u32)
        .to_be_bytes()
        .to_vec();
    bytes.push(1);
    bytes.extend((version.len() as u32).to_be_bytes());
    bytes.extend(version.as_bytes());
    bytes.extend(rest);
    bytes
}

/// Type and payload; `None` once the other side has closed.
pub fn frame(stream: &mut UnixStream) -> Option<(u8, Vec<u8>)> {
    let mut head = [0; 5];
    match stream.read(&mut head[..1]).unwrap() {
        0 => return None,
        _ => stream.read_exact(&mut head[1..]).unwrap(),
    }
    let [l0, l1, l2, l3, kind] = head;
    let mut payload = vec![0; u32::from_be_bytes([l0, l1, l2, l3]) as usize - 1];
    stream.read_exact(&mut payload).unwrap();
    Some((kind, payload))
}

/// `None` once the other side has closed.
pub fn next(stream: &mut UnixStream) -> Option<Message> {
    let (kind, payload) = frame(stream)?;
    let mut rest = &payload[..];
    let mut take = |n: usize| {
        let (taken, left) = rest.split_at(n);
        rest = left;
        taken.to_vec()
    };
    let message = match kind {
        1 => Message::Ready {
            id: u64::from_be_bytes(take(8).try_into().unwrap()),
            pid: u32::from_be_bytes(take(4).try_into().unwrap()),
            socket: text(&mut take).into(),
        },
        2 => Message::Gone {
            id: u64::from_be_bytes(take(8).try_into().unwrap()),
            was_ready: take(1) == [1],
            other_version: take(1) == [1],
            no_memory: take(1) == [1],
            container_full: take(1) == [1],
            exit: (take(1)[0], i32::from_be_bytes(take(4).try_into().unwrap())),
            retry_ms: u32::from_be_bytes(take(4).try_into().unwrap()),
            text: text(&mut take),
        },
        3 => Message::Unavailable {
            no_memory: take(1) == [1],
            text: text(&mut take),
        },
        other => panic!("message type {other}"),
    };
    assert!(rest.is_empty(), "{rest:?}");
    Some(message)
}

fn text(take: &mut impl FnMut(usize) -> Vec<u8>) -> String {
    let len = u32::from_be_bytes(take(4).try_into().unwrap());
    String::from_utf8(take(len as usize)).unwrap()
}

/// Reads until the supervisor has cleaned up and closed.
pub fn read_to_end(mut stream: UnixStream) {
    while next(&mut stream).is_some() {}
}

pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}
