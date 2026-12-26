//! The supervisor program over the real sandbox program.
#![cfg(target_os = "linux")]
#![expect(clippy::unwrap_used, reason = "test helpers")]

#[path = "../../pool/tests/common/mod.rs"]
mod common;

use common::{join, next, read_to_end, start, wait_until, Message, TempDir};
use iso4_wire::frame;
use std::net::{Shutdown, TcpListener};
use std::os::fd::AsRawFd as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;

const BINARY: &str = env!("CARGO_BIN_EXE_iso4-v8");

/// Cargo names only this package's own programs.
fn program() -> PathBuf {
    let path = Path::new(BINARY).with_file_name("iso4-supervisor");
    assert!(
        path.exists(),
        "build it first: cargo build --package iso4-pool"
    );
    path
}

fn started(dir: &Path) -> UnixStream {
    let lines = start(&program(), dir, Path::new(BINARY));
    assert_eq!(lines, [frame::VERSION, "ready"]);
    join(dir)
}

fn ready(host: &mut UnixStream) -> (u64, u32, PathBuf) {
    match next(host) {
        Some(Message::Ready { id, pid, socket }) => (id, pid, socket),
        other => panic!("not ready: {other:?}"),
    }
}

/// Zombies count as gone.
fn is_gone(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat.rsplit_once(") ").unwrap().1.starts_with('Z'),
        Err(_) => true,
    }
}

fn signal(pid: u32, signal: i32) {
    // SAFETY: plain syscall; the pid is a process of this test.
    let sent = unsafe { libc::kill(i32::try_from(pid).unwrap(), signal) };
    assert_eq!(sent, 0);
}

/// The supervisor's own pid.
fn pid_of(host: &UnixStream) -> u32 {
    let mut peer = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `peer` is writable for `len` bytes and holds plain integers.
    let result = unsafe {
        libc::getsockopt(
            host.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut peer).cast(),
            &raw mut len,
        )
    };
    assert_eq!(result, 0);
    u32::try_from(peer.pid).unwrap()
}

#[test]
fn a_host_that_leaves_ends_the_process_and_the_directory_before_the_close() {
    let dir = TempDir::new();
    let mut host = started(&dir.0);
    let (id, pid, socket) = ready(&mut host);
    assert_eq!(id, 1 << 32 | 1);
    assert_eq!(socket, dir.0.join("1.1/sock"));
    UnixStream::connect(&socket).unwrap();
    let supervisor = pid_of(&host);
    host.shutdown(Shutdown::Write).unwrap();
    read_to_end(host);
    assert!(is_gone(pid));
    assert!(!dir.0.exists());
    wait_until("the supervisor goes on", || is_gone(supervisor));
}

#[test]
fn a_crash_is_told_and_the_next_process_comes_by_itself() {
    let dir = TempDir::new();
    let mut host = started(&dir.0);
    let (first, pid, _) = ready(&mut host);
    signal(pid, libc::SIGKILL);
    let gone = next(&mut host).unwrap();
    let Message::Gone {
        id,
        was_ready,
        other_version,
        exit,
        retry_ms,
        ..
    } = gone
    else {
        panic!("not gone: {gone:?}");
    };
    assert_eq!((id, was_ready, other_version), (first, true, false));
    assert_eq!((exit, retry_ms), ((2, libc::SIGKILL), 250));
    let (second, ..) = ready(&mut host);
    assert_eq!(second, first + 1);
    // A member that joins now is told both.
    let mut late = join(&dir.0);
    assert!(matches!(next(&mut late), Some(Message::Gone { id, .. }) if id == first));
    assert_eq!(ready(&mut late).0, second);
}

#[test]
fn a_new_supervisor_takes_the_process_over() {
    let dir = TempDir::new();
    let mut host = started(&dir.0);
    let (id, pid, _) = ready(&mut host);
    let supervisor = pid_of(&host);
    signal(supervisor, libc::SIGKILL);
    read_to_end(host);
    assert!(!is_gone(pid));

    let mut host = started(&dir.0);
    let (same, same_pid, _) = ready(&mut host);
    assert_eq!((same, same_pid), (id, pid));

    // Now the process ends while no supervisor is there.
    signal(pid_of(&host), libc::SIGKILL);
    read_to_end(host);
    signal(pid, libc::SIGKILL);
    wait_until("the process goes on", || is_gone(pid));
    let mut host = started(&dir.0);
    let gone = next(&mut host).unwrap();
    assert!(
        matches!(gone, Message::Gone { id: gone, .. } if gone == id),
        "{gone:?}"
    );
    let (next_id, pid, _) = ready(&mut host);
    assert_eq!(next_id, 3 << 32 | 1);
    // Without a goodbye, as when the host's thread ends.
    drop(host);
    wait_until("something is left", || is_gone(pid) && !dir.0.exists());
}

const HOST: &str = "ISO4_TEST_HOST_DIR";

/// Not a test: the host process that the next test kills.
#[test]
fn a_host() {
    let Some(dir) = std::env::var_os(HOST) else {
        return;
    };
    let dir = Path::new(&dir);
    let mut host = started(dir);
    let pid = ready(&mut host).1;
    let pids = format!("{pid} {}", pid_of(&host));
    std::fs::write(dir.with_extension("tmp"), pids).unwrap();
    std::fs::rename(dir.with_extension("tmp"), dir.with_extension("pids")).unwrap();
    std::thread::sleep(common::TIMEOUT * 2);
}

#[test]
fn a_killed_host_leaves_nothing() {
    let dir = TempDir::new();
    let mut host = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_host"])
        .env(HOST, &dir.0)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let noted = dir.0.with_extension("pids");
    wait_until("no process came", || noted.exists());
    let pids = std::fs::read_to_string(&noted).unwrap();
    std::fs::remove_file(noted).unwrap();
    host.kill().unwrap();
    host.wait().unwrap();
    for pid in pids.split(' ') {
        let pid = pid.parse().unwrap();
        wait_until("a process goes on", || is_gone(pid));
    }
    assert!(!dir.0.exists());
}

#[test]
fn nothing_the_host_has_open_is_inherited() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    // SAFETY: plain syscall on an open descriptor.
    let kept = unsafe { libc::fcntl(listener.as_raw_fd(), libc::F_SETFD, 0) };
    assert_eq!(kept, 0);
    let link = |path: PathBuf| std::fs::read_link(path).unwrap();
    let ours = link(format!("/proc/self/fd/{}", listener.as_raw_fd()).into());

    let dir = TempDir::new();
    let mut host = started(&dir.0);
    let (_, pid, _) = ready(&mut host);
    let stderr = link("/proc/self/fd/2".into());
    for pid in [pid, pid_of(&host)] {
        let of = |fd: &str| link(format!("/proc/{pid}/fd/{fd}").into());
        assert_eq!(of("1"), Path::new("/dev/null"));
        assert_eq!(of("2"), stderr);
        for entry in std::fs::read_dir(format!("/proc/{pid}/fd")).unwrap() {
            // One that was open for a moment only.
            let Ok(to) = std::fs::read_link(entry.unwrap().path()) else {
                continue;
            };
            assert_ne!(to, ours);
        }
    }
}
