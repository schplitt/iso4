//! `iso4-pool` over the real binary.
#![expect(clippy::unwrap_used, reason = "test helpers")]

use std::io::Read as _;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use iso4_pool::{ChildEvent, ChildGone, ChildId, ChildSlot, CrashFile, Culprit, GoneCause, Layout};
use iso4_wire::frame;

const TIMEOUT: Duration = Duration::from_secs(60);

/// A slot over the real binary, in a pool directory of its own.
struct Pool {
    slot: ChildSlot,
    events: Receiver<ChildEvent>,
    layout: Layout,
    dir: TempDir,
}

fn pool() -> Pool {
    // Two tests can read the same time, on macOS it counts microseconds only.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let name = format!("iso4-slot-{}-{n}-{}", std::process::id(), nanos.as_nanos());
    let path = std::env::temp_dir().join(name);
    std::fs::create_dir(&path).unwrap();
    let dir = TempDir(path);
    let layout = Layout::new(&dir.0);
    let (slot, events) = start_slot(&layout);
    Pool {
        slot,
        events,
        layout,
        dir,
    }
}

/// A slot of the next incarnation.
fn start_slot(layout: &Layout) -> (ChildSlot, Receiver<ChildEvent>) {
    let (tx, events) = channel();
    let slot = ChildSlot::start(
        layout.clone(),
        layout.next_incarnation().unwrap(),
        PathBuf::from(env!("CARGO_BIN_EXE_iso4-v8")),
        tx,
    )
    .unwrap();
    (slot, events)
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A second supervisor connection to a ready child, of the slot's incarnation.
fn connect(socket: &Path, incarnation: u64) -> UnixStream {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let auth = frame::encode_authenticate_payload(&frame::AuthenticatePayload {
        version: frame::VERSION.to_string(),
        role: frame::PeerRole::Supervisor,
        incarnation: Some(incarnation),
        probe: Vec::new(),
        descriptor_token: vec![1; 16],
    });
    let authenticate = frame::TsToRustMessageType::Authenticate;
    frame::write_ts_to_rust_frame(&mut stream, authenticate, &auth).unwrap();
    let hello = frame::read_rust_to_ts_frame(&mut stream).unwrap();
    assert_eq!(hello.message_type, frame::RustToTsMessageType::Hello);
    stream
}

/// Only its death ends a child's side of a connection from [`connect`], which
/// the test holds open; a pid could be reused.
fn assert_dead(mut child: UnixStream) {
    // A living child pushes stats without end, so a read timeout is not enough.
    let deadline = Instant::now() + TIMEOUT;
    let mut pushes = [0u8; 4096];
    loop {
        match child.read(&mut pushes) {
            Ok(0) => return,
            Ok(_) => assert!(Instant::now() < deadline, "the child is still there"),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => return,
            Err(e) => panic!("{e}"),
        }
    }
}

fn next_ready(events: &Receiver<ChildEvent>) -> (ChildId, u32) {
    match events.recv_timeout(TIMEOUT).unwrap() {
        ChildEvent::Ready { id, pid } => (id, pid),
        gone => panic!("expected Ready, got {gone:?}"),
    }
}

fn next_adopted(events: &Receiver<ChildEvent>) -> (ChildId, u32) {
    match events.recv_timeout(TIMEOUT).unwrap() {
        ChildEvent::Adopted { id, pid, prefixes } => {
            assert_eq!(prefixes, []);
            (id, pid)
        }
        other => panic!("expected Adopted, got {other:?}"),
    }
}

fn next_gone(events: &Receiver<ChildEvent>) -> ChildGone {
    match events.recv_timeout(TIMEOUT).unwrap() {
        ChildEvent::Gone(gone) => gone,
        ready => panic!("expected Gone, got {ready:?}"),
    }
}

fn signal(pid: u32, signal: i32) {
    // SAFETY: plain syscall; the pid is a running child's.
    let sent = unsafe { libc::kill(i32::try_from(pid).unwrap(), signal) };
    assert_eq!(sent, 0);
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn a_killed_child_is_replaced_and_a_stop_leaves_nothing_behind() {
    let Pool {
        slot,
        events,
        layout,
        dir,
    } = pool();

    let (first, first_pid) = next_ready(&events);
    assert_eq!(first.to_string(), "1.1");
    assert!(layout.socket(first).exists());
    // Several pushes long: reading them keeps the connection up.
    assert_eq!(
        events.recv_timeout(Duration::from_secs(1)),
        Err(RecvTimeoutError::Timeout)
    );

    // SIGKILL leaves no crash line, SIGABRT does.
    let connection = connect(&layout.socket(first), 1);
    signal(first_pid, libc::SIGKILL);
    let gone = next_gone(&events);
    assert_eq!(
        gone,
        ChildGone {
            id: first,
            cause: GoneCause::Exited(ExitStatus::from_raw(libc::SIGKILL)),
            culprit: Culprit::Unknown,
            crash: CrashFile::Empty,
            retry_in: Some(Duration::from_millis(250)),
        }
    );
    assert!(!layout.child_dir(first).exists());
    assert_dead(connection);

    let (second, second_pid) = next_ready(&events);
    assert_eq!(second.to_string(), "1.2");
    signal(second_pid, libc::SIGABRT);
    let gone = next_gone(&events);
    assert_eq!(gone.retry_in, Some(Duration::from_millis(500)));
    let CrashFile::Untrusted(crash) = gone.crash else {
        panic!("no crash line");
    };
    assert!(
        crash.starts_with(b"[iso4-v8] fatal cause=SIGABRT"),
        "{crash:?}"
    );

    let (third, _) = next_ready(&events);
    let connection = connect(&layout.socket(third), 1);
    drop(slot);
    let gone = next_gone(&events);
    assert_eq!((gone.id, gone.cause), (third, GoneCause::Stopped));
    assert_eq!(gone.retry_in, None);
    assert_eq!(events.recv(), Err(std::sync::mpsc::RecvError));
    assert_dead(connection);
    assert_eq!(entries(&dir.0), ["incarnation", "incarnation.lock"]);
}

#[test]
fn a_drained_child_is_reported_with_its_own_exit() {
    let pool = pool();
    let (id, _) = next_ready(&pool.events);
    let mut supervisor = connect(&pool.layout.socket(id), 1);
    let drain = frame::TsToRustMessageType::Drain;
    frame::write_ts_to_rust_frame(&mut supervisor, drain, &1u32.to_be_bytes()).unwrap();
    let gone = next_gone(&pool.events);
    assert_eq!(gone.cause, GoneCause::Exited(ExitStatus::from_raw(0)));
    drop(pool.slot);
    assert_eq!(entries(&pool.dir.0), ["incarnation", "incarnation.lock"]);
}

const FIRST_SUPERVISOR: &str = "ISO4_TEST_FIRST_SUPERVISOR";

/// Not a test: the supervisor process that the next test kills.
#[test]
fn first_supervisor() {
    let Some(dir) = std::env::var_os(FIRST_SUPERVISOR) else {
        return;
    };
    let (_slot, events) = start_slot(&Layout::new(&dir));
    next_ready(&events);
    std::fs::write(Path::new(&dir).join("ready"), "").unwrap();
    std::thread::sleep(TIMEOUT * 2);
}

#[test]
fn a_restarted_supervisor_adopts_the_live_child() {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let name = format!("iso4-adopt-{}-{}", std::process::id(), nanos.as_nanos());
    let dir = TempDir(std::env::temp_dir().join(name));
    std::fs::create_dir(&dir.0).unwrap();
    let layout = Layout::new(&dir.0);
    let mut supervisor = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "first_supervisor"])
        .env(FIRST_SUPERVISOR, &dir.0)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + TIMEOUT;
    let ready = dir.0.join("ready");
    while !ready.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    supervisor.kill().unwrap();
    supervisor.wait().unwrap();
    std::fs::remove_file(ready).unwrap();

    let (slot, events) = start_slot(&layout);
    let (id, pid) = next_adopted(&events);
    assert_eq!(id.to_string(), "1.1");
    let connection = connect(&layout.socket(id), 2);
    signal(pid, libc::SIGABRT);
    let gone = next_gone(&events);
    assert_eq!((gone.id, gone.cause), (id, GoneCause::ReapedElsewhere));
    assert_eq!(gone.culprit, Culprit::Unknown);
    assert_eq!(gone.retry_in, Some(Duration::from_millis(250)));
    assert!(matches!(gone.crash, CrashFile::Untrusted(_)));
    assert_dead(connection);

    assert_eq!(next_ready(&events).0.to_string(), "2.1");
    drop(slot);
    assert_eq!(entries(&dir.0), ["incarnation", "incarnation.lock"]);
}

#[test]
fn a_supervisor_that_wakes_up_after_a_takeover_leaves_the_child_alone() {
    // Told by the lost connection, or stopped before it looks at that.
    for stopped_at_once in [false, true] {
        let old = pool();
        let (id, pid) = next_ready(&old.events);
        let (slot, events) = start_slot(&old.layout);
        assert_eq!(next_adopted(&events), (id, pid));
        let connection = connect(&old.layout.socket(id), 2);
        if !stopped_at_once {
            let event = old.events.recv_timeout(TIMEOUT).unwrap();
            assert_eq!(event, ChildEvent::TakenOver);
        }
        drop(old.slot);
        let told: Vec<ChildEvent> = old.events.iter().collect();
        let expected = [ChildEvent::TakenOver];
        assert_eq!(told, expected[..usize::from(stopped_at_once)]);

        // Alive, with its socket, and nothing new to say about it.
        drop(connect(&old.layout.socket(id), 2));
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        drop(slot);
        let gone = next_gone(&events);
        assert_eq!((gone.id, gone.cause), (id, GoneCause::Stopped));
        assert_dead(connection);
        assert_eq!(entries(&old.dir.0), ["incarnation", "incarnation.lock"]);
    }
}
