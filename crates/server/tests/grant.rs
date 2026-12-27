//! The memory grant and the request to give memory back over the real binary:
//! what a child refuses past its ceiling or its lease, what it drops, and what
//! goes on, also under a pool that reads a container's memory.
#![expect(clippy::unwrap_used, reason = "test helpers")]

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use iso4_pool::{
    ChildEvent, ChildId, ContainerMemory, Layout, Pool, PoolEvent, PoolLimits, PoolTimes, WakeError,
};
use iso4_wire::frame::{self, RustToTsMessageType as FromChild, TsToRustMessageType as ToChild};

const TIMEOUT: Duration = Duration::from_secs(20);
const MB: u64 = 1024 * 1024;
const LONG: u32 = 60_000;
/// Of every child here.
const KEY: &str = "a key";

/// Killed, and its directory removed, however the test ends.
struct Runtime {
    child: Child,
    dir: PathBuf,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn new_dir() -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("iso4-grant-{}-{n}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    dir
}

fn runtime() -> Runtime {
    let dir = new_dir();
    let child = Command::new(env!("CARGO_BIN_EXE_iso4-v8"))
        .arg("--socket")
        .arg(dir.join("sock"))
        .args(["--id", "1", "--key", KEY])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    Runtime { child, dir }
}

impl Runtime {
    fn node(&self) -> UnixStream {
        connect(&self.dir.join("sock"), frame::PeerRole::Node, None)
    }

    fn supervisor(&self) -> UnixStream {
        let role = frame::PeerRole::Supervisor;
        connect(&self.dir.join("sock"), role, Some(1))
    }
}

fn connect(socket: &Path, role: frame::PeerRole, incarnation: Option<u64>) -> UnixStream {
    let deadline = Instant::now() + TIMEOUT;
    let mut stream = loop {
        match UnixStream::connect(socket) {
            Ok(stream) => break stream,
            Err(e) => assert!(Instant::now() < deadline, "{e}"),
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let auth = frame::encode_authenticate_payload(&frame::AuthenticatePayload {
        version: frame::VERSION.to_string(),
        role,
        incarnation,
        // A null in V8's format 15.
        probe: vec![0xFF, 0x0F, 0x30],
        descriptor_token: vec![1; 16],
        member: (role == frame::PeerRole::Node).then_some(iso4_types::MemberId([1; 16])),
        pinned: false,
    });
    frame::write_ts_to_rust_frame(&mut stream, ToChild::Authenticate, &auth).unwrap();
    let hello = frame::read_rust_to_ts_frame(&mut stream).unwrap();
    let hello = frame::parse_hello_payload(&hello.payload).unwrap();
    assert_eq!(hello.status, frame::HelloStatus::Ok, "{}", hello.message);
    stream
}

fn send_grant(stream: &mut UnixStream, max_bytes: u64, lease_ms: u32) {
    let grant = frame::encode_grant_payload(frame::Grant {
        max_bytes,
        lease_ms,
    });
    frame::write_ts_to_rust_frame(stream, ToChild::Grant, &grant).unwrap();
}

/// Sends a grant and returns once the child has it.
fn grant(supervisor: &mut UnixStream, max_bytes: u64, lease_ms: u32) {
    send_grant(supervisor, max_bytes, lease_ms);
    frame::write_ts_to_rust_frame(supervisor, ToChild::ListPrefixes, &[0, 0, 0, 1]).unwrap();
    while next(supervisor).0 != FromChild::ListPrefixesResult {}
}

fn next(stream: &mut UnixStream) -> (FromChild, Vec<u8>) {
    let frame = frame::read_rust_to_ts_frame(stream).unwrap();
    (frame.message_type, frame.payload)
}

fn text(out: &mut Vec<u8>, value: &str) {
    out.extend((value.len() as u32).to_be_bytes());
    out.extend(value.as_bytes());
}

const LOG_AND_EXPORT: &str = "console.log('it ran'); export default 1";

/// Starts a one-off with default limits.
fn send_oneoff(stream: &mut UnixStream, run_id: u32) {
    let mut p = run_id.to_be_bytes().to_vec();
    p.push(1);
    text(&mut p, KEY);
    text(&mut p, LOG_AND_EXPORT);
    // No filename, all limits at their defaults, no globals, imports or call.
    p.extend([0; 20]);
    frame::write_ts_to_rust_frame(stream, ToChild::Run, &p).unwrap();
}

/// Stores a prefix and returns its hash. Its export `f` returns at once; `pair`
/// waits until an even number of calls came to the same instance.
fn prepare(stream: &mut UnixStream, id: &str) -> [u8; 16] {
    let mut code = Vec::new();
    text(
        &mut code,
        "console.log('it ran'); let calls = 0; export function f() { return 1 } \
         export async function pair() { calls++; \
         while (calls % 2) await new Promise((done) => setTimeout(done, 5)); return 1 }",
    );
    code.push(0);
    let shape = [0; 8];
    let hash = frame::prefix_hash(&code, &shape);
    let mut p = 1u32.to_be_bytes().to_vec();
    p.extend(hash);
    text(&mut p, id);
    p.push(1);
    text(&mut p, KEY);
    p.extend(code);
    p.extend([0; 2]);
    p.extend(shape);
    frame::write_ts_to_rust_frame(stream, ToChild::Precompile, &p).unwrap();
    let (kind, answer) = next(stream);
    assert_eq!(kind, FromChild::PrecompileResult);
    assert_eq!(answer, [0, 0, 0, 1, 1, 0]);
    hash
}

/// Calls `export` with no arguments.
fn send_call(stream: &mut UnixStream, run_id: u32, id: &str, hash: [u8; 16], export: &str) {
    let mut p = run_id.to_be_bytes().to_vec();
    text(&mut p, id);
    p.extend(hash);
    // Default limits, no globals or imports bound anew.
    p.extend([0; 16]);
    text(&mut p, export);
    // An empty array in V8's format 15.
    let args = [0xFF, 0x0F, b'A', 0, b'$', 0, 0];
    p.extend((args.len() as u32).to_be_bytes());
    p.extend(args);
    frame::write_ts_to_rust_frame(stream, ToChild::PrefixRun, &p).unwrap();
}

/// The next result: whether the run succeeded, and the payload as text. The
/// news that a run started is skipped.
fn result(stream: &mut UnixStream) -> (bool, String) {
    loop {
        let message = next(stream);
        if message.0 != FromChild::Started {
            return outcome(&message);
        }
    }
}

fn outcome((kind, payload): &(FromChild, Vec<u8>)) -> (bool, String) {
    assert_eq!(*kind, FromChild::Result);
    (
        payload[8] == 1,
        String::from_utf8_lossy(payload).into_owned(),
    )
}

fn assert_served(stream: &mut UnixStream) {
    let (ok, text) = result(stream);
    assert!(ok, "{text}");
}

/// Refused for memory, with `why` in the message, and never reported as started.
fn assert_refused(stream: &mut UnixStream, why: &str) {
    let (ok, text) = outcome(&next(stream));
    assert!(!ok && text.contains("ERR_CAPACITY_MEMORY"), "{text}");
    assert!(text.contains(why), "{text}");
    assert!(!text.contains("it ran"), "{text}");
}

/// With one warm instance of `warm`: new isolates are refused, a call on the
/// idle instance and one that joins it are served.
fn assert_only_warm_calls(node: &mut UnixStream, warm: [u8; 16], cold: [u8; 16], why: &str) {
    send_oneoff(node, 1);
    assert_refused(node, why);
    send_call(node, 2, "cold", cold, "f");
    assert_refused(node, why);
    // The first one ends only once the second one joined it.
    send_call(node, 3, "warm", warm, "pair");
    send_call(node, 4, "warm", warm, "pair");
    assert_served(node);
    assert_served(node);
}

#[test]
fn past_the_ceiling_or_the_lease_only_warm_instances_serve() {
    let runtime = runtime();
    let (mut node, mut supervisor) = (runtime.node(), runtime.supervisor());
    let (warm, cold) = (prepare(&mut node, "warm"), prepare(&mut node, "cold"));
    // Without a grant everything runs.
    send_oneoff(&mut node, 1);
    let (ok, text) = result(&mut node);
    assert!(ok && text.contains("it ran"), "{text}");
    grant(&mut supervisor, 64 * 1024 * MB, LONG);
    send_call(&mut node, 2, "warm", warm, "f");
    assert_served(&mut node);

    grant(&mut supervisor, MB, LONG);
    assert_only_warm_calls(&mut node, warm, cold, "memory ceiling");

    // A lease that is over at once.
    grant(&mut supervisor, 64 * 1024 * MB, 0);
    assert_only_warm_calls(&mut node, warm, cold, "memory lease");

    grant(&mut supervisor, 64 * 1024 * MB, LONG);
    send_oneoff(&mut node, 5);
    assert_served(&mut node);
    send_call(&mut node, 6, "cold", cold, "f");
    assert_served(&mut node);

    // It also ends by itself, with the supervisor gone.
    grant(&mut supervisor, 64 * 1024 * MB, 100);
    drop(supervisor);
    std::thread::sleep(Duration::from_millis(200));
    send_oneoff(&mut node, 8);
    assert_refused(&mut node, "memory lease");
}

#[test]
fn a_node_peer_cannot_grant() {
    let runtime = runtime();
    let mut node = runtime.node();
    // Handled in order: the run comes after the grant.
    send_grant(&mut node, 0, 0);
    send_oneoff(&mut node, 1);
    assert_served(&mut node);
    let mut supervisor = runtime.supervisor();
    grant(&mut supervisor, 0, LONG);
    send_grant(&mut node, 64 * 1024 * MB, LONG);
    send_oneoff(&mut node, 2);
    assert_refused(&mut node, "memory ceiling");
}

fn send_shed(stream: &mut UnixStream, target_bytes: u64) {
    let shed = frame::encode_shed_payload(target_bytes);
    frame::write_ts_to_rust_frame(stream, ToChild::Shed, &shed).unwrap();
}

/// Reads pushes until one is like this.
fn wait_for_push(supervisor: &mut UnixStream, done: impl Fn(&frame::StatsPush) -> bool) {
    let since = Instant::now();
    loop {
        let (kind, payload) = next(supervisor);
        if kind == FromChild::StatsPush {
            let push = frame::parse_stats_push_payload(&payload).unwrap();
            if done(&push) {
                return;
            }
            assert!(since.elapsed() < TIMEOUT, "{push:?}");
        }
    }
}

/// Calls these prefixes once each, so that every one has an idle instance.
fn warm_up(node: &mut UnixStream, prefixes: &[(&str, [u8; 16])]) {
    for (id, hash) in prefixes {
        send_call(node, 1, id, *hash, "f");
        assert_served(node);
    }
}

#[test]
fn a_child_gives_back_idle_instances_and_serves_on() {
    let runtime = runtime();
    let (mut node, mut supervisor) = (runtime.node(), runtime.supervisor());
    let ids = ["a", "b", "c"];
    let prefixes = ids.map(|id| (id, prepare(&mut node, id)));
    let busy = prepare(&mut node, "busy");
    warm_up(&mut node, &prefixes);
    // It waits for a second call to the same instance.
    send_call(&mut node, 2, "busy", busy, "pair");
    wait_for_push(&mut supervisor, |p| (p.instances, p.running) == (4, 1));

    // Neither nothing nor a request of a Node connection drops any.
    send_shed(&mut supervisor, 0);
    send_shed(&mut node, u64::MAX);
    warm_up(&mut node, &prefixes[..1]);
    for _ in 0..3 {
        wait_for_push(&mut supervisor, |p| {
            assert_eq!(p.instances, 4);
            true
        });
    }
    send_shed(&mut supervisor, 1);
    wait_for_push(&mut supervisor, |p| (p.instances, p.running) == (3, 1));
    send_shed(&mut supervisor, u64::MAX);
    wait_for_push(&mut supervisor, |p| {
        (p.instances, p.running, p.idle_bytes) == (1, 1, 0)
    });

    // The instance with a run is the same one, and the others start anew. Without
    // room the second call can only join it.
    grant(&mut supervisor, 0, LONG);
    send_call(&mut node, 3, "busy", busy, "pair");
    assert_served(&mut node);
    assert_served(&mut node);
    grant(&mut supervisor, 64 * 1024 * MB, LONG);
    warm_up(&mut node, &prefixes);
    wait_for_push(&mut supervisor, |p| (p.instances, p.running) == (4, 0));
}

/// The cgroup files of a container of 1 TiB, and a pool directory beside them.
struct Container(PathBuf);

const TB: u64 = 1024 * 1024 * MB;

impl Drop for Container {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Container {
    fn new() -> Self {
        let container = Self(new_dir());
        container.set("memory.max", &TB.to_string());
        container.set(
            "memory.stat",
            "file_dirty 0\nfile_writeback 0\ninactive_file 0",
        );
        container.uses(0);
        container
    }

    /// In one write and never shorter, so that no reading sees a part.
    fn set(&self, name: &str, text: &str) {
        let mut options = File::options();
        let file = options.create(true).truncate(false).write(true);
        let file = file.open(self.0.join(name)).unwrap();
        file.write_all_at(format!("{text:<60}\n").as_bytes(), 0)
            .unwrap();
    }

    fn uses(&self, bytes: u64) {
        self.set("memory.current", &bytes.to_string());
    }

    fn layout(&self) -> Layout {
        Layout::new(self.0.join("pool"))
    }

    /// Reads its files, once `ready` is there.
    fn start(&self, ready: &str) -> (Pool, Receiver<PoolEvent>) {
        let _ = std::fs::create_dir(self.0.join("pool"));
        let (tx, events) = channel();
        let (root, ready) = (self.0.clone(), self.0.join(ready));
        let memory = move || match ready.exists() {
            true => Ok(ContainerMemory::at(&root, b"0::/\n", None)),
            false => Err(io::Error::other("a test")),
        };
        let binary = PathBuf::from(env!("CARGO_BIN_EXE_iso4-v8"));
        let (limits, times) = (PoolLimits { max_children: 10 }, PoolTimes::default());
        let pool = Pool::start_with(self.layout(), binary, limits, tx, times, memory);
        (pool.unwrap(), events)
    }
}

/// The next event, which is of a child that serves, and a connection to it.
fn node_of(container: &Container, events: &Receiver<PoolEvent>) -> UnixStream {
    let event = events.recv_timeout(TIMEOUT).unwrap().event;
    let (ChildEvent::Ready { id, .. } | ChildEvent::Adopted { id, .. }) = event else {
        panic!("{event:?}");
    };
    let socket = container.layout().socket(id);
    connect(&socket, frame::PeerRole::Node, None)
}

/// Starts one-offs until one ends like this: with `why` in its refusal, or
/// served if there is none. Returns how long that took.
fn wait_for_oneoff(node: &mut UnixStream, why: Option<&str>) -> Duration {
    let since = Instant::now();
    loop {
        send_oneoff(node, 9);
        let (ok, text) = result(node);
        if why.map_or(ok, |why| !ok && text.contains(why)) {
            return since.elapsed();
        }
        assert!(since.elapsed() < TIMEOUT, "{text}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn without_free_memory_a_child_serves_what_is_warm_and_no_other_child_starts() {
    let container = Container::new();
    let (pool, events) = container.start("memory.max");
    pool.wake(KEY).unwrap();
    let mut node = node_of(&container, &events);
    // Its first lease is over if a reading came late.
    wait_for_oneoff(&mut node, None);
    let (warm, cold) = (prepare(&mut node, "warm"), prepare(&mut node, "cold"));
    send_call(&mut node, 1, "warm", warm, "f");
    assert_served(&mut node);

    // At the line there is no room, and nobody is asked for what is idle.
    container.uses(TB / 10 * 9);
    wait_for_oneoff(&mut node, Some("memory ceiling"));
    assert_only_warm_calls(&mut node, warm, cold, "memory ceiling");
    assert_eq!(pool.wake("another key"), Err(WakeError::NoMemory));
    pool.wake(KEY).unwrap();

    container.uses(TB / 2);
    wait_for_oneoff(&mut node, None);
    pool.wake("another key").unwrap();
    node_of(&container, &events);
}

#[test]
fn a_pool_over_its_line_makes_a_child_give_back_what_is_idle() {
    let container = Container::new();
    let (pool, events) = container.start("memory.max");
    pool.wake(KEY).unwrap();
    let mut node = node_of(&container, &events);
    // Its first lease is over if a reading came late.
    wait_for_oneoff(&mut node, None);
    let ids = ["a", "b", "c"];
    let prefixes = ids.map(|id| (id, prepare(&mut node, id)));
    warm_up(&mut node, &prefixes);
    let first = ChildId {
        incarnation: 1,
        n: 1,
    };
    let socket = container.layout().socket(first);
    let mut watching = connect(&socket, frame::PeerRole::Supervisor, Some(1));
    for _ in 0..4 {
        wait_for_push(&mut watching, |p| {
            assert_eq!(p.instances, 3, "nobody asks under the line");
            true
        });
    }

    // Over the line and not nearly full: some at a time, until none is idle.
    container.uses(TB / 100 * 94);
    wait_for_push(&mut watching, |p| p.instances == 0);
    container.uses(TB / 2);
    wait_for_oneoff(&mut node, None);
    warm_up(&mut node, &prefixes);
    wait_for_push(&mut watching, |p| p.instances == 3);
}

#[test]
fn while_the_container_cannot_be_read_the_lease_runs_out_and_a_reading_ends_that() {
    let container = Container::new();
    let (pool, events) = container.start("memory.max");
    pool.wake(KEY).unwrap();
    let mut node = node_of(&container, &events);
    // Its first lease is over if a reading came late.
    wait_for_oneoff(&mut node, None);
    let (warm, cold) = (prepare(&mut node, "warm"), prepare(&mut node, "cold"));
    send_call(&mut node, 1, "warm", warm, "f");
    assert_served(&mut node);

    container.set("memory.max", "lots");
    let ran_out = wait_for_oneoff(&mut node, Some("memory lease"));
    // The last grant may go out one tick after the last good reading.
    let expected = Duration::from_secs(9)..Duration::from_secs(13);
    assert!(expected.contains(&ran_out), "{ran_out:?}");
    assert_only_warm_calls(&mut node, warm, cold, "memory lease");
    assert_eq!(pool.wake("another key"), Err(WakeError::NoMemory));
    pool.wake(KEY).unwrap();

    container.set("memory.max", &TB.to_string());
    let back = wait_for_oneoff(&mut node, None);
    assert!(back < Duration::from_secs(5), "{back:?}");
    pool.wake("another key").unwrap();
}

#[test]
fn a_pool_that_starts_without_a_reading_adopts_and_gives_room_later() {
    let container = Container::new();
    let (old, events) = container.start("memory.max");
    old.wake(KEY).unwrap();
    let mut node = node_of(&container, &events);
    // Its first lease is over if a reading came late.
    wait_for_oneoff(&mut node, None);
    let (warm, cold) = (prepare(&mut node, "warm"), prepare(&mut node, "cold"));
    send_call(&mut node, 1, "warm", warm, "f");
    assert_served(&mut node);

    let (pool, events) = container.start("readable");
    assert_eq!(pool.wake("another key"), Err(WakeError::NoMemory));
    node_of(&container, &events);
    drop(old);
    assert_only_warm_calls(&mut node, warm, cold, "memory lease");
    container.set("readable", "");
    wait_for_oneoff(&mut node, None);
    pool.wake("another key").unwrap();
}
