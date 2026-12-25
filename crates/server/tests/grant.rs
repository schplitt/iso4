//! The memory grant over the real binary: what a child refuses past its
//! ceiling or its lease, and what goes on.
#![expect(clippy::unwrap_used, reason = "test helpers")]

use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use iso4_wire::frame::{self, RustToTsMessageType as FromChild, TsToRustMessageType as ToChild};

const TIMEOUT: Duration = Duration::from_secs(20);
const MB: u64 = 1024 * 1024;
const LONG: u32 = 60_000;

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

fn runtime() -> Runtime {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("iso4-grant-{}-{n}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_iso4-v8"))
        .arg("--socket")
        .arg(dir.join("sock"))
        .args(["--id", "1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    Runtime { child, dir }
}

impl Runtime {
    fn connect(&self, role: frame::PeerRole, incarnation: Option<u64>) -> UnixStream {
        let deadline = Instant::now() + TIMEOUT;
        let mut stream = loop {
            match UnixStream::connect(self.dir.join("sock")) {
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
        });
        frame::write_ts_to_rust_frame(&mut stream, ToChild::Authenticate, &auth).unwrap();
        let hello = frame::read_rust_to_ts_frame(&mut stream).unwrap();
        let hello = frame::parse_hello_payload(&hello.payload).unwrap();
        assert_eq!(hello.status, frame::HelloStatus::Ok, "{}", hello.message);
        stream
    }

    fn node(&self) -> UnixStream {
        self.connect(frame::PeerRole::Node, None)
    }

    fn supervisor(&self) -> UnixStream {
        self.connect(frame::PeerRole::Supervisor, Some(1))
    }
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
    p.push(0);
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
    p.push(0);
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
