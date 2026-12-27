//! The supervisor program without a sandbox behind it.
#![expect(clippy::unwrap_used, reason = "test helpers")]

mod common;
#[path = "../src/control.rs"]
mod control;
#[path = "../src/join.rs"]
mod join;

use common::{join, next, read_to_end, start, wait_until, Message, TempDir, TIMEOUT};
use iso4_pool::{ContainerMemory, HostProcess, Layout, Pool, PoolLimits, PoolTimes, Settings};
use iso4_wire::frame;
use std::io::ErrorKind;
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

const PROGRAM: &str = env!("CARGO_BIN_EXE_iso4-supervisor");
const VERSION: &str = iso4_wire::frame::VERSION;

fn script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(name)
}

#[test]
fn a_bad_start_names_the_version_and_the_reason() {
    let dir = TempDir::new();
    let path = dir.0.to_str().unwrap();
    let own = std::process::id().to_string();
    let rest = ["--warm-budget-bytes", "1", "--host-reserve-bytes", "0"];
    for (args, reason) in [
        (vec!["--flag", "x"], "unknown argument: --flag"),
        (vec!["--dir"], "--dir has no value"),
        (vec!["--node-pid", "x"], "--node-pid must be a whole number"),
        (vec!["--dir", path], "--binary is required"),
        (
            [
                &["--dir", path, "--binary", "/x", "--node-pid", "1"][..],
                &rest,
            ]
            .concat(),
            "did not start this one",
        ),
        (
            [
                &["--dir", path, "--binary", "/x", "--node-pid", &own][..],
                &["--main-pid", &own, "--main-start", "1"],
                &rest,
            ]
            .concat(),
            "the app's main process has ended",
        ),
        (
            vec!["--dir", path, "--main-pid", "1"],
            "--main-pid and --main-start go together",
        ),
        (vec![], "either --dir or --shared-in is required"),
        (
            vec!["--shared-in", path, "--connected"],
            "--script, --no-script or --thread is required",
        ),
        (
            [
                &["--dir", "/nowhere", "--binary", "/x", "--node-pid", &own][..],
                &rest,
            ]
            .concat(),
            "cannot use the pool directory: No such file",
        ),
    ] {
        let output = Command::new(PROGRAM).args(&args).output().unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0], VERSION);
        assert!(lines[1].starts_with("error: "), "{lines:?}");
        assert!(lines[1].contains(reason), "{lines:?}");
    }
}

#[test]
fn a_process_that_ends_before_it_is_ready_is_tried_again_after_a_doubling_wait() {
    let dir = TempDir::new();
    let lines = start(Path::new(PROGRAM), &dir.0, &script("exits.sh"));
    assert_eq!(lines, [VERSION, "ready"]);
    let mut host = join(&dir.0);
    let mut last = 0;
    for retry in [250, 500, 1000] {
        let Some(Message::Gone {
            id,
            was_ready,
            exit,
            retry_ms,
            ..
        }) = next(&mut host)
        else {
            panic!("not gone");
        };
        assert!(id > last);
        last = id;
        assert_eq!((was_ready, exit, retry_ms), (false, (1, 3), retry));
    }
    // One that joins later is told the last end.
    let mut other = join(&dir.0);
    assert!(matches!(next(&mut other), Some(Message::Gone { id, .. }) if id >= last));
    other.shutdown(Shutdown::Write).unwrap();
    read_to_end(other);
    assert!(dir.0.exists(), "the first is still there");
    host.shutdown(Shutdown::Write).unwrap();
    read_to_end(host);
    assert!(!dir.0.exists());
}

/// Answers the supervisor in the place of the child in `dir`, whose id is `id`.
fn be_ready(dir: &Path, id: u64) -> UnixStream {
    let listener = UnixListener::bind(dir.join("sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut accepted = None;
    wait_until("the supervisor does not connect", || {
        accepted = match listener.accept() {
            Err(e) if e.kind() == ErrorKind::WouldBlock => None,
            other => Some(other.unwrap().0),
        };
        accepted.is_some()
    });
    let mut stream = accepted.unwrap();
    // macOS hands the listener's mode on.
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    frame::read_ts_to_rust_frame(&mut stream).unwrap();
    let facts = frame::ChildFacts {
        id,
        kind: frame::ChildKind::None,
        key: None,
    };
    let hello = frame::encode_hello_payload(frame::HelloStatus::Ok, &facts, &[], "");
    frame::write_rust_to_ts_frame(&mut stream, frame::RustToTsMessageType::Hello, &hello).unwrap();
    // The grant, then the request for the list of prefixes: none.
    let mut read = || frame::read_ts_to_rust_frame(&mut stream).unwrap();
    read();
    let mut list = read().payload;
    list.extend([1, 0, 0, 0, 0, 0]);
    let result = frame::RustToTsMessageType::ListPrefixesResult;
    frame::write_rust_to_ts_frame(&mut stream, result, &list).unwrap();
    stream
}

#[test]
fn the_first_crash_is_replaced_at_once_and_the_next_ones_wait_longer_without_a_request() {
    let dir = TempDir::new();
    start(Path::new(PROGRAM), &dir.0, &script("sleeps.sh"));
    let mut host = join(&dir.0);
    let mut before_crash = Instant::now();
    for (n, waited, retry) in [(1, 0, 0), (2, 0, 250), (3, 250, 500), (4, 500, 1000)] {
        let child = dir.0.join(format!("1.{n}"));
        wait_until("no next child", || child.join("process").exists());
        let least = Duration::from_millis(waited);
        assert!(before_crash.elapsed() >= least, "child {n} came too early");
        let _supervisor = be_ready(&child, (1 << 32) | n);
        assert!(matches!(next(&mut host), Some(Message::Ready { .. })));
        before_crash = Instant::now();
        std::fs::write(child.join("exit"), "").unwrap();
        let gone = next(&mut host);
        let Some(Message::Gone {
            was_ready,
            exit,
            retry_ms,
            ..
        }) = gone
        else {
            panic!("{gone:?}");
        };
        assert_eq!((was_ready, exit, retry_ms), (true, (1, 4), retry));
    }
    host.shutdown(Shutdown::Write).unwrap();
    read_to_end(host);
}

/// The program's own loop, with a wait no slow machine can outlast.
#[test]
fn a_repeated_crash_holds_back_the_start_that_comes_without_a_request() {
    let hour = Duration::from_secs(60 * 60);
    let times = PoolTimes {
        first_wait: hour,
        ..PoolTimes::default()
    };
    let dir = TempDir::new();
    let layout = Layout::new(&dir.0);
    let limits = PoolLimits { max_children: 1 };
    let (events, incoming) = channel();
    let memory = ContainerMemory::of_this_process;
    let program = script("sleeps.sh");
    let settings = Settings {
        warm_budget_bytes: 0,
        host_reserve_bytes: 0,
        os_sandbox: true,
        binary: program.clone(),
    };
    let pool = Pool::start_with(layout.clone(), program, limits, events, times, memory).unwrap();
    let common = join::Common {
        settings,
        app: None,
    };
    let main = HostProcess::parent().unwrap().unwrap();
    let serving = control::Serving::new(pool, incoming, layout, common, main, None, false).unwrap();
    let serving = std::thread::spawn(move || serving.run());
    let mut host = join(&dir.0);
    let mut last = None;
    for (n, retry) in [(1, Duration::ZERO), (2, hour)] {
        let child = dir.0.join(format!("1.{n}"));
        wait_until("no next child", || child.join("process").exists());
        let _supervisor = be_ready(&child, (1 << 32) | n);
        assert!(matches!(next(&mut host), Some(Message::Ready { .. })));
        std::fs::write(child.join("exit"), "").unwrap();
        last = next(&mut host);
        let Some(Message::Gone { retry_ms, .. }) = last else {
            panic!("{last:?}");
        };
        assert_eq!(u128::from(retry_ms), retry.as_millis());
    }
    // Told only after the loop has asked for the third.
    let mut other = join(&dir.0);
    assert_eq!(next(&mut other), last);
    std::thread::sleep(Duration::from_secs(1));
    assert!(!dir.0.join("1.3").exists(), "child 3 came during the wait");
    other.shutdown(Shutdown::Write).unwrap();
    read_to_end(other);
    host.shutdown(Shutdown::Write).unwrap();
    read_to_end(host);
    serving.join().unwrap();
}

#[test]
fn a_directory_that_others_can_open_is_refused_and_left() {
    let dir = TempDir::new();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o701);
    std::fs::set_permissions(&dir.0, mode).unwrap();
    let lines = start(Path::new(PROGRAM), &dir.0, &script("sleeps.sh"));
    assert!(
        lines[1].contains("other users have rights on it"),
        "{lines:?}"
    );
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
}

#[test]
fn a_program_that_is_missing_is_named() {
    let dir = TempDir::new();
    start(Path::new(PROGRAM), &dir.0, Path::new("/nowhere/iso4-v8"));
    let mut host = join(&dir.0);
    let Some(Message::Gone { text, exit, .. }) = next(&mut host) else {
        panic!("not gone");
    };
    assert_eq!(exit, (0, 0));
    assert!(text.contains("No such file"), "{text}");
}

#[test]
fn without_a_host_that_connects_nothing_stays() {
    let dir = TempDir::new();
    start(Path::new(PROGRAM), &dir.0, &script("sleeps.sh"));
    wait_until("the directory is still there", || !dir.0.exists());
}
