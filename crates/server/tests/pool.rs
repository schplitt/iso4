//! `iso4-pool` over the real binary.
#![expect(clippy::unwrap_used, reason = "test helpers")]

use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use iso4_pool::{
    ChildEvent, ChildGone, ChildId, ChildSlot, CrashFile, Culprit, GoneCause, Hang, Layout,
};
use iso4_wire::frame;

const TIMEOUT: Duration = Duration::from_secs(60);
const KEY: &str = "a key";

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

/// A slot of the next incarnation, with a ceiling no test reaches.
fn start_slot(layout: &Layout) -> (ChildSlot, Receiver<ChildEvent>) {
    start_slot_under(layout, u64::MAX)
}

fn start_slot_under(layout: &Layout, ceiling_bytes: u64) -> (ChildSlot, Receiver<ChildEvent>) {
    start_slot_of(layout, KEY, ceiling_bytes)
}

fn start_slot_of(
    layout: &Layout,
    key: &str,
    ceiling_bytes: u64,
) -> (ChildSlot, Receiver<ChildEvent>) {
    let (tx, events) = channel();
    let slot = ChildSlot::start(
        layout.clone(),
        layout.next_incarnation().unwrap(),
        PathBuf::from(env!("CARGO_BIN_EXE_iso4-v8")),
        key.to_string(),
        ceiling_bytes,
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

/// A Node connection to a ready child.
fn connect_node(socket: &Path) -> UnixStream {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let auth = frame::encode_authenticate_payload(&frame::AuthenticatePayload {
        version: frame::VERSION.to_string(),
        role: frame::PeerRole::Node,
        incarnation: None,
        // A V8 null, format 15.
        probe: vec![0xFF, 0x0F, 0x30],
        descriptor_token: vec![2; 16],
    });
    let authenticate = frame::TsToRustMessageType::Authenticate;
    frame::write_ts_to_rust_frame(&mut stream, authenticate, &auth).unwrap();
    let hello = frame::read_rust_to_ts_frame(&mut stream).unwrap();
    let hello = frame::parse_hello_payload(&hello.payload).unwrap();
    assert_eq!(hello.status, frame::HelloStatus::Ok, "{}", hello.message);
    stream
}

/// The next frame that is not the `Started` of a run.
fn after_started(node: &mut UnixStream) -> frame::RustToTsFrame {
    loop {
        let frame = frame::read_rust_to_ts_frame(node).unwrap();
        if frame.message_type != frame::RustToTsMessageType::Started {
            return frame;
        }
    }
}

/// Starts a one-off run with [`KEY`], these limits and defaults for the rest.
fn run(stream: &mut UnixStream, code: &str, cpu_time_ms: u32, wall_time_ms: u32) {
    let mut p = 1u32.to_be_bytes().to_vec();
    p.push(1);
    p.extend((KEY.len() as u32).to_be_bytes());
    p.extend(KEY.as_bytes());
    p.extend((code.len() as u32).to_be_bytes());
    p.extend(code.as_bytes());
    // No filename, the default heap lines.
    p.extend([0, 0, 0]);
    for limit in [cpu_time_ms, wall_time_ms] {
        p.push(1);
        p.extend(limit.to_be_bytes());
    }
    // The other six limits, then no globals, imports or call.
    p.extend([0; 6]);
    p.extend([0; 9]);
    frame::write_ts_to_rust_frame(stream, frame::TsToRustMessageType::Run, &p).unwrap();
}

#[test]
fn a_child_that_stops_pushing_is_ended_and_replaced() {
    let Pool {
        slot, events, dir, ..
    } = pool();
    let (first, pid) = next_ready(&events);
    // Stopped, it cannot act on SIGABRT: only SIGKILL ends it.
    let since = Instant::now();
    signal(pid, libc::SIGSTOP);
    let gone = next_gone(&events);
    let took = since.elapsed();
    assert_eq!(
        (gone.id, gone.cause),
        (first, GoneCause::Hung(Hang::Silent))
    );
    assert_eq!(gone.retry_in, Some(Duration::from_millis(250)));
    // 5 s to SIGABRT, less one push before the stop, and 2 s to SIGKILL.
    assert!(took > Duration::from_millis(6_500), "{took:?}");
    assert!(took < Duration::from_secs(12), "{took:?}");
    assert_eq!(next_ready(&events).0.to_string(), "1.2");
    drop(slot);
    assert_eq!(entries(&dir.0), ["incarnation", "incarnation.lock"]);
}

/// One native call V8 cannot interrupt: a string search that compares nearly
/// all pairs.
const FREEZE: &str = "const n = 2 ** 20;
export default 'a'.repeat(n).indexOf('a'.repeat(200) + 'b' + 'a'.repeat(n / 2));";

#[test]
fn a_frozen_loop_thread_is_caught_though_the_child_pushes() {
    let Pool {
        slot,
        events,
        layout,
        dir: _dir,
    } = pool();
    let (first, _) = next_ready(&events);
    let mut node = connect_node(&layout.socket(first));
    run(&mut node, FREEZE, 60_000, 500);
    let since = Instant::now();
    let gone = next_gone(&events);
    let took = since.elapsed();
    let GoneCause::Hung(Hang::Turn(turn)) = gone.cause else {
        panic!("{gone:?}");
    };
    assert!(turn.wall_cap_ms <= 1_000, "{turn:?}");
    assert!(turn.age_ms > turn.wall_cap_ms + 2_000, "{turn:?}");
    assert!(took < Duration::from_secs(6), "{took:?}");
    let CrashFile::Untrusted(crash) = gone.crash else {
        panic!("no crash line");
    };
    assert!(crash.starts_with(b"[iso4-v8] fatal cause=SIGABRT"));
    assert_eq!(next_ready(&events).0.to_string(), "1.2");
    drop(slot);
}

#[test]
fn an_idle_child_is_never_ended() {
    let pool = pool();
    next_ready(&pool.events);
    let quiet = pool.events.recv_timeout(Duration::from_secs(15));
    assert_eq!(quiet, Err(RecvTimeoutError::Timeout));
}

#[test]
fn a_draining_child_is_not_taken_for_stuck() {
    let pool = pool();
    let (id, _) = next_ready(&pool.events);
    let node = connect_node(&pool.layout.socket(id));
    let mut supervisor = connect(&pool.layout.socket(id), 1);
    let drain = frame::TsToRustMessageType::Drain;
    frame::write_ts_to_rust_frame(&mut supervisor, drain, &1u32.to_be_bytes()).unwrap();
    // The open Node connection keeps it from exiting.
    let quiet = pool.events.recv_timeout(Duration::from_secs(7));
    assert_eq!(quiet, Err(RecvTimeoutError::Timeout));
    drop(node);
    let gone = next_gone(&pool.events);
    assert_eq!(gone.cause, GoneCause::Exited(ExitStatus::from_raw(0)));
}

#[test]
fn a_stuck_adopted_child_is_ended_and_replaced() {
    let old = pool();
    let (id, pid) = next_ready(&old.events);
    let (slot, events) = start_slot(&old.layout);
    assert_eq!(next_adopted(&events), (id, pid));
    drop(old.slot);
    signal(pid, libc::SIGSTOP);
    let gone = next_gone(&events);
    assert_eq!((gone.id, gone.cause), (id, GoneCause::Hung(Hang::Silent)));
    assert_eq!(next_ready(&events).0.to_string(), "2.1");
    drop(slot);
}

/// Runs a one-off and returns its result payload as text.
fn run_text(node: &mut UnixStream) -> String {
    run(node, "export default 'served'", 5_000, 5_000);
    let result = after_started(node);
    assert_eq!(result.message_type, frame::RustToTsMessageType::Result);
    String::from_utf8_lossy(&result.payload).into_owned()
}

#[test]
fn the_ceiling_holds_from_the_first_run_and_comes_anew_with_a_new_supervisor() {
    let old = pool();
    let (id, pid) = next_ready(&old.events);
    let mut node = connect_node(&old.layout.socket(id));
    assert!(run_text(&mut node).contains("served"));

    let (slot, events) = start_slot_under(&old.layout, 1024 * 1024);
    assert_eq!(next_adopted(&events), (id, pid));
    drop(old.slot);
    let refusal = run_text(&mut node);
    assert!(refusal.contains("ERR_CAPACITY_MEMORY"), "{refusal}");
    assert!(refusal.contains("memory ceiling"), "{refusal}");

    signal(pid, libc::SIGKILL);
    next_gone(&events);
    let (id, _) = next_ready(&events);
    let mut node = connect_node(&old.layout.socket(id));
    let refusal = run_text(&mut node);
    assert!(refusal.contains("memory ceiling"), "{refusal}");
    drop(slot);
}

#[test]
fn a_slot_keeps_the_lease_of_its_child_alive() {
    let pool = pool();
    let (id, _) = next_ready(&pool.events);
    let mut node = connect_node(&pool.layout.socket(id));
    std::thread::sleep(Duration::from_secs(12));
    assert!(run_text(&mut node).contains("served"));
}

const PAUSED_POOL: &str = "ISO4_TEST_PAUSED_POOL";

/// Not a test: the supervisor process of the next one, in this binary.
#[test]
fn paused_supervisor() {
    let Some(dir) = std::env::var_os(PAUSED_POOL).map(PathBuf::from) else {
        return;
    };
    let (_slot, events) = start_slot(&Layout::new(&dir));
    let (_, pid) = next_ready(&events);
    std::fs::write(dir.join("pid.tmp"), pid.to_string()).unwrap();
    std::fs::rename(dir.join("pid.tmp"), dir.join("pid")).unwrap();
    // Killed by the test; else ends by itself, and its child with it.
    if let Ok(event) = events.recv_timeout(TIMEOUT) {
        std::fs::write(dir.join("event"), format!("{event:?}")).unwrap();
    }
}

/// Kills these processes however the test ends.
struct Killed(Vec<u32>);

impl Drop for Killed {
    fn drop(&mut self) {
        for pid in &self.0 {
            // SAFETY: plain syscall; the pids are processes the test holds or stopped.
            unsafe { libc::kill(*pid as i32, libc::SIGKILL) };
        }
    }
}

#[test]
fn a_pause_longer_than_the_lease_ends_with_the_next_grant() {
    let Pool {
        slot, layout, dir, ..
    } = pool();
    drop(slot);
    let mut supervisor = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "paused_supervisor"])
        .env(PAUSED_POOL, &dir.0)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut killed = Killed(vec![supervisor.id()]);
    let deadline = Instant::now() + TIMEOUT;
    while !dir.0.join("pid").exists() {
        assert!(Instant::now() < deadline, "no child");
        std::thread::sleep(Duration::from_millis(10));
    }
    let child: u32 = std::fs::read_to_string(dir.0.join("pid"))
        .unwrap()
        .parse()
        .unwrap();
    killed.0.push(child);
    let first = ChildId {
        incarnation: 2,
        n: 1,
    };
    let mut node = connect_node(&layout.socket(first));
    assert!(run_text(&mut node).contains("served"));

    signal(supervisor.id(), libc::SIGSTOP);
    // The child reads the last grant before it stops, also on a busy machine.
    std::thread::sleep(Duration::from_secs(1));
    signal(child, libc::SIGSTOP);
    std::thread::sleep(Duration::from_secs(11));
    signal(child, libc::SIGCONT);
    let refusal = run_text(&mut node);
    assert!(refusal.contains("memory lease"), "{refusal}");
    signal(supervisor.id(), libc::SIGCONT);
    let since = Instant::now();
    while !run_text(&mut node).contains("served") {
        assert!(since.elapsed() < TIMEOUT, "still refused");
        std::thread::sleep(Duration::from_millis(20));
    }
    // Neither took the other for dead or stuck.
    std::thread::sleep(Duration::from_secs(3));
    assert!(run_text(&mut node).contains("served"));
    assert!(!dir.0.join("event").exists());

    drop(killed);
    supervisor.wait().unwrap();
}

/// The key file of a child of this key, as the slot writes it.
fn assert_key_file(layout: &Layout, id: ChildId, key: &str) {
    let mut written = (key.len() as u32).to_be_bytes().to_vec();
    written.extend(key.as_bytes());
    written.resize(4 + frame::MAX_KEY_BYTES, 0);
    let path = layout.key(id);
    assert_eq!(std::fs::read(&path).unwrap(), written);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o400);
}

/// The system call filter is on in every thread of this process.
#[cfg(target_os = "linux")]
fn assert_locked(pid: u32) {
    let mut threads = 0;
    for task in std::fs::read_dir(format!("/proc/{pid}/task")).unwrap() {
        let status = match std::fs::read_to_string(task.unwrap().path().join("status")) {
            Ok(status) => status,
            // The thread ended meanwhile.
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => continue,
            Err(e) => panic!("{e}"),
        };
        assert!(status.lines().any(|l| l == "Seccomp:\t2"), "{status}");
        threads += 1;
    }
    assert!(threads > 1, "{threads} threads");
}

#[test]
fn two_keys_run_in_two_processes_and_a_restart_adopts_only_its_own() {
    let Pool {
        slot: old_slot,
        events: old_events,
        layout,
        dir: _dir,
    } = pool();
    let (one, one_pid) = next_ready(&old_events);
    let (other_slot, other_events) = start_slot_of(&layout, "another, longer key", u64::MAX);
    let (other, other_pid) = next_ready(&other_events);
    // No slot is the newest for both children, so some are left at the end.
    let mut killed = Killed(vec![one_pid, other_pid]);
    assert_eq!(
        (one.to_string(), other.to_string()),
        ("1.1".into(), "2.1".into())
    );
    assert_ne!(one_pid, other_pid);

    let mut node = connect_node(&layout.socket(one));
    assert!(run_text(&mut node).contains("served"));
    #[cfg(target_os = "linux")]
    for pid in [one_pid, other_pid] {
        assert_locked(pid);
    }

    let (slot, events) = start_slot(&layout);
    assert_eq!(next_adopted(&events), (one, one_pid));
    assert!(run_text(&mut node).contains("served"));
    // Its own slot still has it: no other supervisor connected.
    assert_eq!(other_events.try_recv(), Err(TryRecvError::Empty));
    assert_key_file(&layout, one, KEY);
    assert_key_file(&layout, other, "another, longer key");

    drop(old_slot);
    drop(slot);
    let gone = next_gone(&events);
    // Its pid may be another process's from now on.
    killed.0.retain(|pid| *pid != one_pid);
    assert_eq!((gone.id, gone.cause), (one, GoneCause::Stopped));
    assert!(!layout.child_dir(one).exists());
    // The end of the one child did not reach the other.
    drop(connect(&layout.socket(other), 2));
    assert_eq!(other_events.try_recv(), Err(TryRecvError::Empty));
    drop(other_slot);
}

/// The child, its supervisor and more busy threads than cores share one core.
#[cfg(target_os = "linux")]
#[test]
fn a_healthy_child_on_a_full_core_is_not_ended() {
    // The pool, its child and the busy threads inherit this thread's core.
    // SAFETY: all zeros is an empty set, and it is valid for the calls.
    unsafe {
        let mut one: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(usize::try_from(libc::sched_getcpu()).unwrap(), &mut one);
        let size = std::mem::size_of::<libc::cpu_set_t>();
        assert_eq!(libc::sched_setaffinity(0, size, &raw const one), 0);
    }
    let pool = pool();
    let (id, _) = next_ready(&pool.events);
    let mut node = connect_node(&pool.layout.socket(id));
    let end = Instant::now() + Duration::from_secs(16);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| while Instant::now() < end {});
        }
        for _ in 0..5 {
            // Ended by its wall limit, never by the supervisor.
            let since = Instant::now();
            run(&mut node, "while (true);", 60_000, 3_000);
            let result = after_started(&mut node);
            assert_eq!(result.message_type, frame::RustToTsMessageType::Result);
            let code = b"ERR_WALL_TIMEOUT";
            assert!(result.payload.windows(code.len()).any(|w| w == code));
            assert!(since.elapsed() >= Duration::from_millis(2_900), "it ran");
        }
    });
    assert_eq!(pool.events.try_recv(), Err(TryRecvError::Empty));
}
