//! `iso4-pool` over the real binary.
#![expect(clippy::unwrap_used, reason = "test helpers")]

use std::fs::{File, TryLockError};
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvError, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use iso4_pool::{
    ChildEvent, ChildGone, ChildId, ContainerMemory, CrashFile, Culprit, GoneCause, Hang, Layout,
    PoolEvent, PoolLimits, PoolTimes, WakeError,
};
use iso4_wire::frame;

const TIMEOUT: Duration = Duration::from_secs(60);
const KEY: &str = "a key";

/// The events of [`KEY`]; no other key has any.
struct Events(Receiver<PoolEvent>);

fn of_key(event: PoolEvent) -> ChildEvent {
    assert_eq!(event.key, KEY);
    event.event
}

impl Events {
    fn recv(&self) -> Result<ChildEvent, RecvError> {
        self.0.recv().map(of_key)
    }

    fn recv_timeout(&self, wait: Duration) -> Result<ChildEvent, RecvTimeoutError> {
        self.0.recv_timeout(wait).map(of_key)
    }

    fn try_recv(&self) -> Result<ChildEvent, TryRecvError> {
        self.0.try_recv().map(of_key)
    }
}

/// The pool over the real binary with [`KEY`], in a pool directory of its own.
struct Pool {
    real: iso4_pool::Pool,
    events: Events,
    layout: Layout,
    dir: TempDir,
}

fn temp_dir() -> TempDir {
    // Two tests can read the same time, on macOS it counts microseconds only.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let name = format!("iso4-pool-{}-{n}-{}", std::process::id(), nanos.as_nanos());
    let path = std::env::temp_dir().join(name);
    std::fs::create_dir(&path).unwrap();
    TempDir(path)
}

fn pool() -> Pool {
    let dir = temp_dir();
    let layout = Layout::new(&dir.0);
    let (real, events) = start_pool(&layout);
    Pool {
        real,
        events,
        layout,
        dir,
    }
}

/// A machine without a container limit and with more memory than any test uses.
const LARGE: u64 = 1 << 49;

/// A pool of the next incarnation with [`KEY`].
fn start_pool(layout: &Layout) -> (iso4_pool::Pool, Events) {
    start_pool_on(layout, LARGE)
}

fn start_pool_on(layout: &Layout, machine_bytes: u64) -> (iso4_pool::Pool, Events) {
    let (limits, times) = (PoolLimits { max_children: 1 }, PoolTimes::default());
    let binary = env!("CARGO_BIN_EXE_iso4-v8");
    let (pool, events) = start_binary(layout, binary, limits, times, machine_bytes);
    pool.wake(KEY).unwrap();
    (pool, Events(events))
}

fn start(
    layout: &Layout,
    limits: PoolLimits,
    times: PoolTimes,
) -> (iso4_pool::Pool, Receiver<PoolEvent>) {
    start_binary(layout, env!("CARGO_BIN_EXE_iso4-v8"), limits, times, LARGE)
}

fn start_binary(
    layout: &Layout,
    binary: &str,
    limits: PoolLimits,
    times: PoolTimes,
    machine_bytes: u64,
) -> (iso4_pool::Pool, Receiver<PoolEvent>) {
    let memory = move || {
        let root = Path::new("/no such root");
        Ok(ContainerMemory::at(root, b"", Some(machine_bytes)))
    };
    let (tx, events) = channel();
    let binary = PathBuf::from(binary);
    let pool = iso4_pool::Pool::start_with(layout.clone(), binary, limits, tx, times, memory);
    (pool.unwrap(), events)
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A second supervisor connection to a ready child, of the pool's incarnation.
fn connect(socket: &Path, incarnation: u64) -> UnixStream {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let auth = frame::encode_authenticate_payload(&frame::AuthenticatePayload {
        version: frame::VERSION.to_string(),
        role: frame::PeerRole::Supervisor,
        incarnation: Some(incarnation),
        probe: Vec::new(),
        descriptor_token: vec![1; 16],
        member: None,
        pinned: false,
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

fn next_ready(events: &Events) -> (ChildId, u32) {
    match events.recv_timeout(TIMEOUT).unwrap() {
        ChildEvent::Ready { id, pid } => (id, pid),
        gone => panic!("expected Ready, got {gone:?}"),
    }
}

fn next_adopted(events: &Events) -> (ChildId, u32) {
    match events.recv_timeout(TIMEOUT).unwrap() {
        ChildEvent::Adopted { id, pid, prefixes } => {
            assert_eq!(prefixes, []);
            (id, pid)
        }
        other => panic!("expected Adopted, got {other:?}"),
    }
}

fn next_gone(events: &Events) -> ChildGone {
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
        real,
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
            retry_in: Some(Duration::ZERO),
        }
    );
    assert!(!layout.child_dir(first).exists());
    assert_dead(connection);
    real.wake(KEY).unwrap();

    let (second, second_pid) = next_ready(&events);
    assert_eq!(second.to_string(), "1.2");
    let before_crash = Instant::now();
    signal(second_pid, libc::SIGABRT);
    let gone = next_gone(&events);
    assert_eq!(gone.retry_in, Some(Duration::from_millis(250)));
    let CrashFile::Untrusted(crash) = gone.crash else {
        panic!("no crash line");
    };
    assert!(
        crash.starts_with(b"[iso4-v8] fatal cause=SIGABRT"),
        "{crash:?}"
    );
    real.wake(KEY).unwrap();

    let (third, _) = next_ready(&events);
    assert!(before_crash.elapsed() >= Duration::from_millis(250));
    let connection = connect(&layout.socket(third), 1);
    drop(real);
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
    drop(pool.real);
    assert_eq!(entries(&pool.dir.0), ["incarnation", "incarnation.lock"]);
}

const FIRST_SUPERVISOR: &str = "ISO4_TEST_FIRST_SUPERVISOR";

/// Not a test: the supervisor process that the next test kills.
#[test]
fn first_supervisor() {
    let Some(dir) = std::env::var_os(FIRST_SUPERVISOR) else {
        return;
    };
    let layout = Layout::new(&dir);
    let (_real, events) = start_pool(&layout);
    let (id, _) = next_ready(&events);
    // It is killed soon, and then no further grant comes.
    connect_serving(KEY, &layout.socket(id));
    std::fs::write(Path::new(&dir).join("ready"), "").unwrap();
    std::thread::sleep(TIMEOUT * 2);
}

#[test]
fn a_restarted_supervisor_adopts_the_live_child() {
    let dir = temp_dir();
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
    let first = ChildId {
        incarnation: 1,
        n: 1,
    };
    let lock = assert_lock_file(&layout, first);

    let (real, events) = start_pool(&layout);
    let (id, pid) = next_adopted(&events);
    assert_eq!(id.to_string(), "1.1");
    let connection = connect(&layout.socket(id), 2);
    signal(pid, libc::SIGABRT);
    let gone = next_gone(&events);
    assert_eq!((gone.id, gone.cause), (id, GoneCause::ReapedElsewhere));
    assert_eq!(gone.culprit, Culprit::Unknown);
    assert_eq!(gone.retry_in, Some(Duration::ZERO));
    assert!(matches!(gone.crash, CrashFile::Untrusted(_)));
    assert_dead(connection);
    assert!(!is_held(&lock));

    real.wake(KEY).unwrap();
    assert_eq!(next_ready(&events).0.to_string(), "2.1");
    drop(real);
    assert_eq!(entries(&dir.0), ["incarnation", "incarnation.lock"]);
}

#[test]
fn a_supervisor_that_wakes_up_after_a_takeover_leaves_the_child_alone() {
    // Told by the lost connection, or stopped before it looks at that.
    for stopped_at_once in [false, true] {
        let old = pool();
        let (id, pid) = next_ready(&old.events);
        let (real, events) = start_pool(&old.layout);
        assert_eq!(next_adopted(&events), (id, pid));
        let connection = connect(&old.layout.socket(id), 2);
        if !stopped_at_once {
            let event = old.events.recv_timeout(TIMEOUT).unwrap();
            assert_eq!(event, ChildEvent::TakenOver);
        }
        drop(old.real);
        let told: Vec<ChildEvent> = old.events.0.iter().map(of_key).collect();
        let expected = [ChildEvent::TakenOver];
        assert_eq!(told, expected[..usize::from(stopped_at_once)]);

        // Alive, with its socket, and nothing new to say about it.
        drop(connect(&old.layout.socket(id), 2));
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        drop(real);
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
        member: Some(iso4_types::MemberId([2; 16])),
        pinned: false,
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

/// A Node connection to a child that starts isolates by now: its first grant
/// has a lease that is over if a reading of the memory came late.
fn connect_serving(key: &str, socket: &Path) -> UnixStream {
    let mut node = connect_node(socket);
    let since = Instant::now();
    loop {
        run_of(key, &mut node, "export default 'served'", 5_000, 5_000);
        let text = result_text(&mut node);
        if text.contains("served") {
            return node;
        }
        let late = text.contains("memory lease") || text.contains("memory ceiling");
        assert!(late && since.elapsed() < TIMEOUT, "{text}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Starts a one-off run with [`KEY`], these limits and defaults for the rest.
fn run(stream: &mut UnixStream, code: &str, cpu_time_ms: u32, wall_time_ms: u32) {
    run_of(KEY, stream, code, cpu_time_ms, wall_time_ms);
}

fn run_of(key: &str, stream: &mut UnixStream, code: &str, cpu_time_ms: u32, wall_time_ms: u32) {
    run_with(&[0; 4], key, stream, code, cpu_time_ms, wall_time_ms);
}

/// `globals` as they are encoded on the wire; an empty key is none.
fn run_with(
    globals: &[u8],
    key: &str,
    stream: &mut UnixStream,
    code: &str,
    cpu_time_ms: u32,
    wall_time_ms: u32,
) {
    let mut p = 1u32.to_be_bytes().to_vec();
    p.push(u8::from(!key.is_empty()));
    if !key.is_empty() {
        p.extend((key.len() as u32).to_be_bytes());
        p.extend(key.as_bytes());
    }
    p.extend((code.len() as u32).to_be_bytes());
    p.extend(code.as_bytes());
    // No filename, the default heap lines.
    p.extend([0, 0, 0]);
    for limit in [cpu_time_ms, wall_time_ms] {
        p.push(1);
        p.extend(limit.to_be_bytes());
    }
    // The other six limits, then the globals, and no imports or call.
    p.extend([0; 6]);
    p.extend(globals);
    p.extend([0; 5]);
    frame::write_ts_to_rust_frame(stream, frame::TsToRustMessageType::Run, &p).unwrap();
}

#[test]
fn a_child_that_stops_pushing_is_ended_and_replaced() {
    let Pool {
        real, events, dir, ..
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
    assert_eq!(gone.retry_in, Some(Duration::ZERO));
    // 5 s to SIGABRT, less one push before the stop, and 2 s to SIGKILL.
    assert!(took > Duration::from_millis(6_500), "{took:?}");
    assert!(took < Duration::from_secs(12), "{took:?}");
    real.wake(KEY).unwrap();
    assert_eq!(next_ready(&events).0.to_string(), "1.2");
    drop(real);
    assert_eq!(entries(&dir.0), ["incarnation", "incarnation.lock"]);
}

/// One native call V8 cannot interrupt: a string search that compares nearly
/// all pairs.
const FREEZE: &str = "const n = 2 ** 20;
export default 'a'.repeat(n).indexOf('a'.repeat(200) + 'b' + 'a'.repeat(n / 2));";

#[test]
fn a_frozen_loop_thread_is_caught_though_the_child_pushes() {
    let Pool {
        real,
        events,
        layout,
        dir: _dir,
    } = pool();
    let (first, _) = next_ready(&events);
    let mut node = connect_serving(KEY, &layout.socket(first));
    run(&mut node, FREEZE, 60_000, 500);
    let since = Instant::now();
    let event = events.recv_timeout(TIMEOUT).unwrap_or_else(|e| {
        let short = Some(Duration::from_secs(1));
        node.set_read_timeout(short).unwrap();
        let answer = frame::read_rust_to_ts_frame(&mut node);
        let answer = answer.map(|f| String::from_utf8_lossy(&f.payload).into_owned());
        panic!("no event ({e}); the run was answered: {answer:?}");
    });
    let ChildEvent::Gone(gone) = event else {
        panic!("expected Gone, got {event:?}");
    };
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
    real.wake(KEY).unwrap();
    assert_eq!(next_ready(&events).0.to_string(), "1.2");
    drop(real);
}

#[test]
fn an_idle_child_is_not_taken_for_stuck() {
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
    let (real, events) = start_pool(&old.layout);
    assert_eq!(next_adopted(&events), (id, pid));
    drop(old.real);
    signal(pid, libc::SIGSTOP);
    let gone = next_gone(&events);
    assert_eq!((gone.id, gone.cause), (id, GoneCause::Hung(Hang::Silent)));
    real.wake(KEY).unwrap();
    assert_eq!(next_ready(&events).0.to_string(), "2.1");
    drop(real);
}

/// Runs a one-off and returns its result payload as text.
fn run_text(node: &mut UnixStream) -> String {
    run(node, "export default 'served'", 5_000, 5_000);
    result_text(node)
}

#[test]
fn the_ceiling_holds_from_the_first_run_and_comes_anew_with_a_new_supervisor() {
    let old = pool();
    let (id, pid) = next_ready(&old.events);
    let mut node = connect_serving(KEY, &old.layout.socket(id));

    let (real, events) = start_pool_on(&old.layout, 1024 * 1024);
    assert_eq!(next_adopted(&events), (id, pid));
    drop(old.real);
    let refusal = run_text(&mut node);
    assert!(refusal.contains("ERR_CAPACITY_MEMORY"), "{refusal}");
    assert!(refusal.contains("memory ceiling"), "{refusal}");

    signal(pid, libc::SIGKILL);
    next_gone(&events);
    real.wake(KEY).unwrap();
    let (id, _) = next_ready(&events);
    let mut node = connect_node(&old.layout.socket(id));
    let refusal = run_text(&mut node);
    assert!(refusal.contains("memory ceiling"), "{refusal}");
    drop(real);
}

#[test]
fn the_pool_keeps_the_lease_of_its_child_alive() {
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
    let (_real, events) = start_pool(&Layout::new(&dir));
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
        real, layout, dir, ..
    } = pool();
    drop(real);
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
    let mut node = connect_serving(KEY, &layout.socket(first));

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

#[cfg(target_os = "linux")]
const TAKING_POOL: &str = "ISO4_TEST_TAKING_POOL";

/// So long an earlier child may take to answer the next supervisor.
#[cfg(target_os = "linux")]
const ANSWER_TIME: Duration = Duration::from_secs(5);

/// Not a test: the supervisor process of the next ones, in this binary.
#[cfg(target_os = "linux")]
#[test]
fn taking_supervisor() {
    let Some(dir) = std::env::var_os(TAKING_POOL).map(PathBuf::from) else {
        return;
    };
    let times = PoolTimes {
        handshake: ANSWER_TIME,
        ..PoolTimes::default()
    };
    let binary = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/pushes-fast.sh");
    let (pool, events) = start_binary(&Layout::new(&dir), binary, LIMITS, times, LARGE);
    // Starts one, unless there is one to take over.
    pool.wake(KEY).unwrap();
    // Killed by the test; else ends by itself, and its child with it.
    let mut told = String::new();
    while let Ok(event) = events.recv_timeout(TIMEOUT) {
        told += &format!("{:?}\n", event.event);
        std::fs::write(dir.join("told.tmp"), &told).unwrap();
        std::fs::rename(dir.join("told.tmp"), dir.join("told")).unwrap();
    }
}

/// How many connections this socket has at its listener, accepted or not.
#[cfg(target_os = "linux")]
fn connections(socket: &Path) -> usize {
    let sockets = std::fs::read_to_string("/proc/net/unix").unwrap();
    let path = format!(" {}", socket.display());
    let named = sockets.lines().filter(|line| line.ends_with(&path));
    // One is the listener itself.
    named.count().saturating_sub(1)
}

#[cfg(target_os = "linux")]
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A supervisor process over this pool directory: this binary with only the test
/// `name`, which does nothing without `variable`.
#[cfg(target_os = "linux")]
fn supervisor(dir: &TempDir, name: &str, variable: &str) -> std::process::Child {
    std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name])
        .env(variable, &dir.0)
        .env("ISO4_TEST_BINARY", env!("CARGO_BIN_EXE_iso4-v8"))
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

#[cfg(target_os = "linux")]
fn wait_until_stopped(pid: u32) {
    wait_until("not stopped", || {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        stat.rsplit_once(')').unwrap().1.starts_with(" T")
    });
}

/// The pid in the process file of a child.
#[cfg(target_os = "linux")]
fn pid_of(layout: &Layout, id: ChildId) -> u32 {
    let process = std::fs::read(layout.process(id)).unwrap();
    u32::from_be_bytes(process[..4].try_into().unwrap())
}

/// The answer lies ready when the supervisor goes on, but its time is over.
#[cfg(target_os = "linux")]
#[test]
fn a_supervisor_that_stood_still_during_the_takeover_adopts_the_child_and_its_run_goes_on() {
    let dir = temp_dir();
    let layout = Layout::new(&dir.0);
    let mut old = supervisor(&dir, "first_supervisor", FIRST_SUPERVISOR);
    // Its child is left alive by this.
    let old_killed = Killed(vec![old.id()]);
    wait_until("no child", || dir.0.join("ready").exists());
    drop(old_killed);
    old.wait().unwrap();
    let id = ChildId {
        incarnation: 1,
        n: 1,
    };
    let child = pid_of(&layout, id);
    let mut killed = Killed(vec![child]);
    let mut node = connect_node(&layout.socket(id));
    let code = "await new Promise((r) => setTimeout(r, 10000)); export default 'served'";
    run(&mut node, code, 5_000, 60_000);

    signal(child, libc::SIGSTOP);
    wait_until_stopped(child);
    let before = connections(&layout.socket(id));
    let mut taking = supervisor(&dir, "taking_supervisor", TAKING_POOL);
    killed.0.push(taking.id());
    wait_until("it never connected", || {
        connections(&layout.socket(id)) > before
    });
    // It asks at once, and the stopped child cannot answer.
    std::thread::sleep(ANSWER_TIME / 10);
    signal(taking.id(), libc::SIGSTOP);
    let stopped = Instant::now();
    wait_until_stopped(taking.id());
    assert!(!dir.0.join("told").exists());
    signal(child, libc::SIGCONT);
    assert!(run_text(&mut connect_node(&layout.socket(id))).contains("served"));
    std::thread::sleep((ANSWER_TIME + Duration::from_secs(1)).saturating_sub(stopped.elapsed()));
    signal(taking.id(), libc::SIGCONT);

    wait_until("nothing told", || dir.0.join("told").exists());
    assert!(result_text(&mut node).contains("served"));
    let adopted = ChildEvent::Adopted {
        id,
        pid: child,
        prefixes: Vec::new(),
    };
    let told = std::fs::read_to_string(dir.0.join("told")).unwrap();
    assert_eq!(told, format!("{adopted:?}\n"));
    drop(killed);
    taking.wait().unwrap();
}

/// Of a supervisor process that started a child: both pids, and the child's id.
#[cfg(target_os = "linux")]
fn serving(dir: &TempDir) -> (std::process::Child, Killed, ChildId, u32) {
    let layout = Layout::new(&dir.0);
    let serving = supervisor(dir, "taking_supervisor", TAKING_POOL);
    let mut killed = Killed(vec![serving.id()]);
    wait_until("no child", || dir.0.join("told").exists());
    let id = ChildId {
        incarnation: 1,
        n: 1,
    };
    let child = pid_of(&layout, id);
    killed.0.push(child);
    (serving, killed, id, child)
}

#[cfg(target_os = "linux")]
#[test]
fn a_child_that_hung_up_on_a_standing_supervisor_is_connected_again_and_its_run_goes_on() {
    let dir = temp_dir();
    let layout = Layout::new(&dir.0);
    let (mut serving, killed, id, child) = serving(&dir);
    let told = std::fs::read_to_string(dir.0.join("told")).unwrap();
    assert_eq!(
        told,
        format!("{:?}\n", ChildEvent::Ready { id, pid: child })
    );
    let mut node = connect_node(&layout.socket(id));
    let mut other = connect_serving(KEY, &layout.socket(id));
    // It ends once the host function `gate` is answered.
    let gate = [&[0, 0, 0, 1, 0, 0, 0, 0, 4][..], b"gate", &[1]].concat();
    let code = "await gate(); export default 'served'";
    run_with(&gate, KEY, &mut node, code, 5_000, 60_000);
    let call = after_started(&mut node);
    assert_eq!(call.message_type, frame::RustToTsMessageType::BridgeCall);
    let connected = connections(&layout.socket(id));

    signal(serving.id(), libc::SIGSTOP);
    wait_until_stopped(serving.id());
    // Nobody reads its pushes, so it gives the connection up.
    wait_until("it never hung up", || {
        connections(&layout.socket(id)) < connected
    });
    // From here on only a new grant lets it serve a new run.
    wait_until("its lease never ran out", || {
        run_text(&mut other).contains("memory lease")
    });
    signal(serving.id(), libc::SIGCONT);
    wait_until("no new grant", || run_text(&mut other).contains("served"));
    // The run from before goes on: the ids of its call, answered with undefined.
    let answer = [&call.payload[..8], &[1, 0]].concat();
    let response = frame::TsToRustMessageType::BridgeResponse;
    frame::write_ts_to_rust_frame(&mut node, response, &answer).unwrap();
    assert!(result_text(&mut node).contains("served"));
    // Nothing else was told.
    let still = std::fs::read_to_string(dir.0.join("told")).unwrap();
    assert_eq!(still, told);
    drop(killed);
    serving.wait().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn a_supervisor_that_stood_still_during_a_takeover_leaves_the_child_to_the_newer_one() {
    let dir = temp_dir();
    let layout = Layout::new(&dir.0);
    let (mut stood, mut killed, id, child) = serving(&dir);
    let mut node = connect_serving(KEY, &layout.socket(id));
    run(&mut node, SLOW, 5_000, 30_000);
    signal(stood.id(), libc::SIGSTOP);
    wait_until_stopped(stood.id());
    let (pool, events) = start(&layout, LIMITS, PoolTimes::default());
    assert_eq!(next_child(&events), (KEY.to_string(), id, child));
    // Long enough to count as a standstill.
    std::thread::sleep(Duration::from_secs(2));
    std::fs::remove_file(dir.0.join("told")).unwrap();
    signal(stood.id(), libc::SIGCONT);
    wait_until("nothing told", || dir.0.join("told").exists());
    let told = std::fs::read_to_string(dir.0.join("told")).unwrap();
    let ready = ChildEvent::Ready { id, pid: child };
    let taken = ChildEvent::TakenOver;
    assert_eq!(told, format!("{ready:?}\n{taken:?}\n"));
    assert!(result_text(&mut node).contains("served"));
    assert!(run_text(&mut node).contains("served"));
    let quiet = events.recv_timeout(Duration::from_secs(1));
    assert_eq!(quiet, Err(RecvTimeoutError::Timeout));
    assert!(layout.key(id).exists() && layout.lock(id).exists());
    // From here on the pool ends it, and its pid may be another process's.
    killed.0.pop();
    drop(pool);
    drop(killed);
    stood.wait().unwrap();
}

/// The key file of a child of this key, as the pool writes it.
fn assert_key_file(layout: &Layout, id: ChildId, key: &str) {
    let mut written = (key.len() as u32).to_be_bytes().to_vec();
    written.extend(key.as_bytes());
    written.resize(4 + frame::MAX_KEY_BYTES, 0);
    let path = layout.key(id);
    assert_eq!(std::fs::read(&path).unwrap(), written);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o400);
}

/// The process file of a child: its pid, and the same size for all.
fn assert_process_file(layout: &Layout, id: ChildId, pid: u32) {
    let path = layout.process(id);
    let written = std::fs::read(&path).unwrap();
    assert_eq!((written.len(), &written[..4]), (56, &pid.to_be_bytes()[..]));
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o400);
}

/// Whether the lock of a child is held; a process just being started may have a
/// copy for a moment.
fn is_held(lock: &File) -> bool {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match lock.try_lock() {
            Ok(()) => {
                lock.unlock().unwrap();
                return false;
            }
            Err(TryLockError::Error(e)) => panic!("{e}"),
            Err(TryLockError::WouldBlock) if Instant::now() >= deadline => return true,
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

/// The lock file of a child: empty, read-only and held.
fn assert_lock_file(layout: &Layout, id: ChildId) -> File {
    let lock = File::open(layout.lock(id)).unwrap();
    let meta = lock.metadata().unwrap();
    assert_eq!((meta.len(), meta.permissions().mode() & 0o777), (0, 0o400));
    assert!(is_held(&lock));
    lock
}

/// Descriptor 0 of this process is this file, open for reading and unread.
#[cfg(target_os = "linux")]
fn assert_stdin(pid: u32, path: &Path) {
    let stdin = std::fs::read_link(format!("/proc/{pid}/fd/0")).unwrap();
    assert_eq!(stdin, path.canonicalize().unwrap());
    let info = std::fs::read_to_string(format!("/proc/{pid}/fdinfo/0")).unwrap();
    let flags = info.lines().find_map(|l| l.strip_prefix("flags:")).unwrap();
    let flags = i32::from_str_radix(flags.trim(), 8).unwrap();
    assert_eq!(flags & libc::O_ACCMODE, libc::O_RDONLY, "{info}");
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

const OTHER_KEY: &str = "another, longer key";

const LIMITS: PoolLimits = PoolLimits { max_children: 10 };

/// Children that ran nothing for this long are ended.
fn idle_after(idle: Duration) -> PoolTimes {
    PoolTimes {
        idle,
        ..PoolTimes::default()
    }
}

fn next(events: &Receiver<PoolEvent>) -> (String, ChildEvent) {
    let event = events.recv_timeout(TIMEOUT).unwrap();
    (event.key, event.event)
}

/// The next event is `Ready`, or `Adopted` with nothing held, of any key.
fn next_child(events: &Receiver<PoolEvent>) -> (String, ChildId, u32) {
    match next(events) {
        (key, ChildEvent::Ready { id, pid } | ChildEvent::Adopted { id, pid, .. }) => {
            (key, id, pid)
        }
        other => panic!("expected a child, got {other:?}"),
    }
}

/// A run that takes two seconds and answers `served`.
const SLOW: &str = "await new Promise((r) => setTimeout(r, 2000)); export default 'served'";

fn result_text(node: &mut UnixStream) -> String {
    let result = after_started(node);
    assert_eq!(result.message_type, frame::RustToTsMessageType::Result);
    String::from_utf8_lossy(&result.payload).into_owned()
}

/// The two children's keys, ids and pids: [`KEY`] first.
fn two_children(events: &Receiver<PoolEvent>) -> [(String, ChildId, u32); 2] {
    let mut children = [next_child(events), next_child(events)];
    children.sort();
    assert_eq!([&children[0].0, &children[1].0], [KEY, OTHER_KEY]);
    children
}

#[test]
fn two_keys_run_at_once_in_two_processes_and_a_crash_of_one_leaves_the_other_alone() {
    let dir = temp_dir();
    let layout = Layout::new(&dir.0);
    let (pool, events) = start(&layout, LIMITS, PoolTimes::default());
    pool.wake(KEY).unwrap();
    pool.wake(OTHER_KEY).unwrap();
    let children = two_children(&events);
    let [(_, one, one_pid), (_, other, other_pid)] = children;
    assert_ne!(one_pid, other_pid);
    assert_key_file(&layout, one, KEY);
    assert_key_file(&layout, other, OTHER_KEY);
    assert_process_file(&layout, one, one_pid);
    assert_process_file(&layout, other, other_pid);
    let one_lock = assert_lock_file(&layout, one);
    let other_lock = assert_lock_file(&layout, other);
    #[cfg(target_os = "linux")]
    for pid in [one_pid, other_pid] {
        assert_locked(pid);
        let threads = std::thread::available_parallelism().unwrap().get();
        assert_eq!(cores_of(pid), (threads - 1).max(1).to_string());
    }

    let mut node = connect_serving(KEY, &layout.socket(one));
    let mut other_node = connect_serving(OTHER_KEY, &layout.socket(other));
    run_of(KEY, &mut node, SLOW, 5_000, 30_000);
    let since = Instant::now();
    run_of(OTHER_KEY, &mut other_node, SLOW, 5_000, 30_000);
    // Both are in flight.
    std::thread::sleep(Duration::from_millis(500));
    signal(one_pid, libc::SIGKILL);
    let (key, event) = next(&events);
    assert_eq!(key, KEY);
    assert!(matches!(event, ChildEvent::Gone(gone) if gone.id == one));
    let started = frame::read_rust_to_ts_frame(&mut node).unwrap();
    assert_eq!(started.message_type, frame::RustToTsMessageType::Started);
    assert!(frame::read_rust_to_ts_frame(&mut node).is_err());
    assert!(result_text(&mut other_node).contains("served"));
    assert!(since.elapsed() >= Duration::from_secs(2));
    // Started at the same time by the same pool, neither has the other's lock.
    assert!(!is_held(&one_lock));
    assert!(is_held(&other_lock));
    #[cfg(target_os = "linux")]
    assert_stdin(other_pid, &layout.lock(other));
    // The crashed one gets a new process, the other keeps its own.
    pool.wake(KEY).unwrap();
    assert_ne!(next_child(&events).2, one_pid);
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    drop(connect(&layout.socket(other), 1));
    drop(pool);
    assert_eq!(entries(&dir.0), ["incarnation", "incarnation.lock"]);
}

#[test]
fn a_key_that_waits_after_repeated_crashes_does_not_hold_up_the_calls_of_others() {
    let dir = temp_dir();
    let layout = Layout::new(&dir.0);
    // Longer than the test: what follows happens during the wait.
    let hour = Duration::from_secs(60 * 60);
    let times = PoolTimes {
        first_wait: hour,
        ..PoolTimes::default()
    };
    let (pool, events) = start(&layout, LIMITS, times);
    pool.wake(OTHER_KEY).unwrap();
    let (_, other, _) = next_child(&events);
    let mut other_node = connect_serving(OTHER_KEY, &layout.socket(other));
    for wait in [Duration::ZERO, hour] {
        pool.wake(KEY).unwrap();
        let (key, _, pid) = next_child(&events);
        assert_eq!(key, KEY);
        signal(pid, libc::SIGKILL);
        let (key, event) = next(&events);
        assert_eq!(key, KEY);
        assert!(matches!(event, ChildEvent::Gone(gone) if gone.retry_in == Some(wait)));
    }
    pool.wake(KEY).unwrap();
    // One that runs serves on, and one without a process gets it.
    run_of(
        OTHER_KEY,
        &mut other_node,
        "export default 'served'",
        5_000,
        30_000,
    );
    assert!(result_text(&mut other_node).contains("served"));
    pool.wake("a third key").unwrap();
    let (key, third, _) = next_child(&events);
    assert_eq!(key, "a third key");
    connect_serving(&key, &layout.socket(third));
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    drop(pool);
    assert_eq!(entries(&dir.0), ["incarnation", "incarnation.lock"]);
}

/// The `--cores` a child was started with.
#[cfg(target_os = "linux")]
fn cores_of(pid: u32) -> String {
    let line = std::fs::read_to_string(format!("/proc/{pid}/cmdline")).unwrap();
    let mut args = line.split('\0').skip_while(|arg| *arg != "--cores");
    args.nth(1).unwrap().to_string()
}

#[test]
fn a_restart_adopts_the_children_of_all_keys() {
    let dir = temp_dir();
    let layout = Layout::new(&dir.0);
    let (old, old_events) = start(&layout, LIMITS, PoolTimes::default());
    old.wake(KEY).unwrap();
    old.wake(OTHER_KEY).unwrap();
    let children = two_children(&old_events);
    let mut node = connect_serving(KEY, &layout.socket(children[0].1));
    run(&mut node, SLOW, 5_000, 30_000);

    // More than it allows: both stay, a third waits for room.
    let limits = PoolLimits { max_children: 1 };
    let (pool, events) = start(&layout, limits, PoolTimes::default());
    assert_eq!(two_children(&events), children);
    assert_eq!(pool.wake("a third"), Err(WakeError::Full));
    let mut left: Vec<_> = [next(&old_events), next(&old_events)].into();
    left.sort_by(|a, b| a.0.cmp(&b.0));
    let taken = |key: &str| (key.to_string(), ChildEvent::TakenOver);
    assert_eq!(left, [taken(KEY), taken(OTHER_KEY)]);
    assert_eq!(old.wake(KEY), Err(WakeError::TakenOver));
    drop(old);
    assert!(result_text(&mut node).contains("served"));
    drop(pool);
    assert_eq!(entries(&dir.0), ["incarnation", "incarnation.lock"]);
}

/// A stopped child of [`KEY`] whose queue takes no further connection, left by
/// the supervisor before, which then must find it already taken over.
fn deaf_child(layout: &Layout) -> (iso4_pool::Pool, ChildId, Killed) {
    let (old, events) = start(layout, LIMITS, PoolTimes::default());
    old.wake(KEY).unwrap();
    let (_, id, pid) = next_child(&events);
    signal(pid, libc::SIGSTOP);
    // On another thread: the connect that finds no room waits.
    let (tx, room) = channel();
    let socket = layout.socket(id);
    std::thread::spawn(
        move || while UnixStream::connect(&socket).is_ok() && tx.send(()).is_ok() {},
    );
    while room.recv_timeout(Duration::from_millis(300)).is_ok() {}
    (old, id, Killed(vec![pid]))
}

#[test]
fn a_stuck_old_process_that_takes_no_connection_is_ended_and_its_key_runs_again() {
    let dir = temp_dir();
    let layout = Layout::new(&dir.0);
    let (old, id, mut killed) = deaf_child(&layout);
    let times = PoolTimes {
        handshake: Duration::from_secs(3),
        ..PoolTimes::default()
    };
    let (pool, events) = start(&layout, LIMITS, times);
    drop(old);
    pool.wake(KEY).unwrap();
    let ChildEvent::Gone(gone) = next(&events).1 else {
        panic!("not gone");
    };
    // Its pid may be another process's from now on.
    killed.0.clear();
    assert_eq!(gone.id, id);
    assert!(matches!(gone.cause, GoneCause::Handshake(_)), "{gone:?}");
    let (_, second, _) = next_child(&events);
    connect_serving(KEY, &layout.socket(second));
}

#[test]
fn without_its_process_file_a_stuck_old_process_blocks_only_its_key() {
    let dir = temp_dir();
    let layout = Layout::new(&dir.0);
    let (old, id, killed) = deaf_child(&layout);
    std::fs::remove_file(layout.process(id)).unwrap();
    let times = PoolTimes {
        handshake: Duration::from_secs(3),
        look_again: Duration::from_secs(1),
        ..PoolTimes::default()
    };
    let (pool, events) = start(&layout, LIMITS, times);
    drop(old);
    pool.wake(KEY).unwrap();
    pool.wake(OTHER_KEY).unwrap();
    let (key, other, _) = next_child(&events);
    assert_eq!(key, OTHER_KEY);
    let blocked = (KEY.to_string(), ChildEvent::Blocked { id });
    assert_eq!(next(&events), blocked);
    assert_eq!(pool.wake(KEY), Err(WakeError::Blocked));
    connect_serving(OTHER_KEY, &layout.socket(other));
    // Gone at last: the next look shows it.
    drop(killed);
    std::thread::sleep(Duration::from_secs(1));
    pool.wake(KEY).unwrap();
    let (key, event) = next(&events);
    assert!(matches!(event, ChildEvent::Gone(gone) if gone.id == id && key == KEY));
    assert_eq!(next_child(&events).0, KEY);
}

const SYSTEM_ERRORS: &str = "ISO4_TEST_SYSTEM_ERRORS";

/// This process gets no further descriptor while the value lives; those that are
/// open stay.
struct NoDescriptors(libc::rlimit);

impl NoDescriptors {
    fn begin() -> Self {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is valid for the call.
        let got = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) };
        let none = libc::rlimit {
            rlim_cur: 0,
            ..limit
        };
        // SAFETY: `none` is valid for the call.
        let set = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const none) };
        assert_eq!([got, set], [0; 2]);
        Self(limit)
    }
}

impl Drop for NoDescriptors {
    fn drop(&mut self) {
        // SAFETY: the limit is valid for the call.
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const self.0) };
    }
}

/// In a process of its own, whose descriptors the test limits.
#[test]
fn an_error_of_the_system_during_the_adoption_leaves_the_child_and_its_run_alone() {
    if std::env::var_os(SYSTEM_ERRORS).is_none() {
        let name = "an_error_of_the_system_during_the_adoption_leaves_the_child_and_its_run_alone";
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(SYSTEM_ERRORS, "")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        return;
    }
    for lasts in [false, true] {
        let dir = temp_dir();
        let layout = Layout::new(&dir.0);
        let (old, old_events) = start(&layout, LIMITS, PoolTimes::default());
        old.wake(KEY).unwrap();
        let (_, id, pid) = next_child(&old_events);
        // Also if the test fails while the pool cannot end it.
        let mut killed = Killed(vec![pid]);
        let mut node = connect_serving(KEY, &layout.socket(id));
        // A link to itself: an error, for root too, until the limit is in force.
        let (socket, away) = (layout.socket(id), dir.0.join("away"));
        std::fs::rename(&socket, &away).unwrap();
        std::os::unix::fs::symlink(&socket, &socket).unwrap();
        let times = PoolTimes {
            handshake: Duration::from_secs(if lasts { 3 } else { 3600 }),
            look_again: Duration::ZERO,
            ..PoolTimes::default()
        };
        let (pool, events) = start(&layout, LIMITS, times);
        drop(old);
        let blocked = (KEY.to_string(), ChildEvent::Blocked { id });
        if lasts {
            assert_eq!(next(&events), blocked);
        }
        let code = "await new Promise((r) => setTimeout(r, 5000)); export default 'served'";
        run(&mut node, code, 5_000, 60_000);

        let limited = NoDescriptors::begin();
        let refused = File::open("/dev/null").unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(libc::EMFILE));
        std::fs::remove_file(&socket).unwrap();
        std::fs::rename(&away, &socket).unwrap();
        if lasts {
            pool.wake(KEY).unwrap();
            assert_eq!(next(&events), blocked);
        } else {
            let quiet = events.recv_timeout(Duration::from_secs(1));
            assert_eq!(quiet, Err(RecvTimeoutError::Timeout));
        }
        drop(limited);
        if lasts {
            pool.wake(KEY).unwrap();
        }
        assert_eq!(next_child(&events), (KEY.to_string(), id, pid));
        assert!(result_text(&mut node).contains("served"));

        // From here on the pool ends it, and its pid may be another process's.
        killed.0.clear();
        drop(pool);
        let (_, event) = next(&events);
        assert!(matches!(event, ChildEvent::Gone(gone) if gone.cause == GoneCause::Stopped));
        assert_eq!(entries(&dir.0), ["incarnation", "incarnation.lock"]);
    }
}

#[test]
fn an_idle_child_ends_and_the_next_wake_starts_one() {
    let dir = temp_dir();
    let layout = Layout::new(&dir.0);
    let limits = PoolLimits { max_children: 1 };
    let (pool, events) = start(&layout, limits, idle_after(Duration::from_secs(1)));
    for n in 1..=2 {
        pool.wake(KEY).unwrap();
        let (_, id, _) = next_child(&events);
        assert_eq!(id.n, n);
        let ready = Instant::now();
        let connection = connect(&layout.socket(id), 1);
        assert_eq!(pool.wake(OTHER_KEY), Err(WakeError::Full));
        assert_eq!(next(&events).1, ChildEvent::Drained { id });
        assert!(ready.elapsed() >= Duration::from_millis(900));
        let ChildEvent::Gone(gone) = next(&events).1 else {
            panic!("not gone");
        };
        assert_eq!((gone.id, gone.cause), (id, GoneCause::Idle));
        assert_eq!((gone.culprit, gone.retry_in), (Culprit::False, None));
        assert_dead(connection);
        // Nothing starts by itself.
        let quiet = events.recv_timeout(Duration::from_millis(500));
        assert_eq!(quiet, Err(RecvTimeoutError::Timeout));
        assert_eq!(entries(&dir.0), ["incarnation", "incarnation.lock"]);
    }
    // There is room again.
    pool.wake(OTHER_KEY).unwrap();
    assert_eq!(next_child(&events).0, OTHER_KEY);
    assert_eq!(pool.wake(KEY), Err(WakeError::Full));
}

#[test]
fn an_idle_end_leaves_no_crash_record() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["an_idle_child_ends_and_the_next_wake_starts_one", "--exact"])
        .arg("--nocapture")
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{log}");
    let ends = log
        .lines()
        .filter(|line| line.contains(" is gone: ended after its idle time"));
    assert!(ends.count() > 0, "{log}");
    assert!(!log.contains("crash-record"), "{log}");
}

#[test]
fn a_child_without_a_key_has_no_idle_end_and_is_adopted_after_a_restart() {
    let dir = temp_dir();
    let layout = Layout::new(&dir.0);
    let limits = PoolLimits { max_children: 1 };
    let times = idle_after(Duration::from_millis(300));
    let (old, old_events) = start(&layout, limits, times);
    old.wake_without_key().unwrap();
    let (key, id, pid) = next_child(&old_events);
    assert_eq!(key, "");
    assert_key_file(&layout, id, "");
    #[cfg(target_os = "linux")]
    {
        let line = std::fs::read_to_string(format!("/proc/{pid}/cmdline")).unwrap();
        assert!(!line.contains("--key"), "{line}");
    }
    // It takes the only place.
    assert_eq!(old.wake(KEY), Err(WakeError::Full));
    let quiet = old_events.recv_timeout(Duration::from_secs(2));
    assert_eq!(quiet, Err(RecvTimeoutError::Timeout));

    let mut node = connect_node(&layout.socket(id));
    run_of("", &mut node, SLOW, 5_000, 30_000);
    let (pool, events) = start(&layout, limits, times);
    assert_eq!(next_child(&events), (String::new(), id, pid));
    assert!(result_text(&mut node).contains("served"));
    let quiet = events.recv_timeout(Duration::from_secs(2));
    assert_eq!(quiet, Err(RecvTimeoutError::Timeout));

    signal(pid, libc::SIGKILL);
    assert!(matches!(next(&events).1, ChildEvent::Gone(gone) if gone.id == id));
    pool.wake_without_key().unwrap();
    assert_eq!(next_child(&events).0, "");
    drop(old);
    drop(pool);
    assert_eq!(entries(&dir.0), ["incarnation", "incarnation.lock"]);
}

#[test]
fn a_child_without_a_key_runs_nothing_of_a_key() {
    let dir = temp_dir();
    let layout = Layout::new(&dir.0);
    let (pool, events) = start(&layout, LIMITS, PoolTimes::default());
    pool.wake_without_key().unwrap();
    let (_, id, _) = next_child(&events);
    let mut node = connect_node(&layout.socket(id));
    run(&mut node, SLOW, 5_000, 30_000);
    assert!(!result_text(&mut node).contains("served"));
}

#[test]
fn an_adopted_child_ends_when_idle_too() {
    let old = pool();
    let (id, _) = next_ready(&old.events);
    let (_pool, events) = start(&old.layout, LIMITS, idle_after(Duration::from_secs(1)));
    assert_eq!(next_child(&events).1, id);
    assert_eq!(next(&events).1, ChildEvent::Drained { id });
    let ChildEvent::Gone(gone) = next(&events).1 else {
        panic!("not gone");
    };
    assert_eq!((gone.cause, gone.retry_in), (GoneCause::Idle, None));
}

#[test]
fn background_work_after_a_result_keeps_a_child_from_its_idle_end() {
    let dir = temp_dir();
    let layout = Layout::new(&dir.0);
    let (pool, events) = start(&layout, LIMITS, idle_after(Duration::from_secs(1)));
    pool.wake(KEY).unwrap();
    let (_, id, _) = next_child(&events);
    let mut node = connect_serving(KEY, &layout.socket(id));
    let code = "import { waitUntil } from 'iso4:runtime';
        waitUntil(new Promise((r) => setTimeout(r, 4000)));
        export default 'served'";
    let since = Instant::now();
    run(&mut node, code, 5_000, 30_000);
    assert!(result_text(&mut node).contains("served"));
    let answered = since.elapsed();
    assert!(answered < Duration::from_secs(3), "{answered:?}");
    let complete = frame::read_rust_to_ts_frame(&mut node).unwrap();
    assert_eq!(
        complete.message_type,
        frame::RustToTsMessageType::RunComplete
    );
    assert!(since.elapsed() >= Duration::from_secs(4));
    // The idle time counts from its end.
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(next(&events).1, ChildEvent::Drained { id });
    assert!(since.elapsed() >= Duration::from_secs(5));
}

#[test]
fn wakes_at_the_same_moment_start_one_child() {
    let dir = temp_dir();
    let layout = Layout::new(&dir.0);
    let (pool, events) = start(&layout, LIMITS, PoolTimes::default());
    let together = std::sync::Barrier::new(8);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                together.wait();
                pool.wake(KEY).unwrap();
            });
        }
    });
    let (_, id, _) = next_child(&events);
    assert_eq!(id.to_string(), "1.1");
    pool.wake(KEY).unwrap();
    let quiet = events.recv_timeout(Duration::from_secs(1));
    assert_eq!(quiet, Err(RecvTimeoutError::Timeout));
    let names = ["1.1", "incarnation", "incarnation.lock"];
    assert_eq!(entries(&dir.0), names);
}

#[test]
fn a_wake_during_the_idle_end_starts_the_next_child_after_the_old_one_is_gone() {
    let dir = temp_dir();
    let layout = Layout::new(&dir.0);
    let (pool, events) = start(&layout, LIMITS, idle_after(Duration::from_secs(1)));
    // It exits when the host closes its connection, or is killed.
    for closes in [true, false] {
        pool.wake(KEY).unwrap();
        let (_, id, _) = next_child(&events);
        let mut node = Some(connect_node(&layout.socket(id)));
        assert_eq!(next(&events).1, ChildEvent::Drained { id });
        let since = Instant::now();
        pool.wake(KEY).unwrap();
        // Still there, so no other is.
        std::thread::sleep(Duration::from_millis(300));
        let own = id.to_string();
        let names = [own.as_str(), "incarnation", "incarnation.lock"];
        assert_eq!(entries(&dir.0), names);
        if closes {
            node = None;
        }
        let ChildEvent::Gone(gone) = next(&events).1 else {
            panic!("not gone");
        };
        assert_eq!((gone.id, gone.cause), (id, GoneCause::Idle));
        assert!(closes || since.elapsed() > Duration::from_millis(1_500));
        let (_, second, _) = next_child(&events);
        assert_eq!(second.n, id.n + 1);
        drop(node);
        assert_eq!(next(&events).1, ChildEvent::Drained { id: second });
        assert!(matches!(next(&events).1, ChildEvent::Gone(_)));
    }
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
    let (id, pid) = next_ready(&pool.events);
    assert_eq!(cores_of(pid), "1");
    let mut node = connect_serving(KEY, &pool.layout.socket(id));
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
