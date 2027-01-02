//! The crash file next to the socket, `--node-pid` and `--cores`,
//! observed on the real binary.
#![expect(clippy::unwrap_used, reason = "test helpers")]

mod common;
use common::VERSION;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TIMEOUT: Duration = Duration::from_secs(10);

/// Kills the child and removes its directory however the test ends.
struct Spawned {
    child: Child,
    dir: PathBuf,
    socket: PathBuf,
}

impl Drop for Spawned {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn fresh_dir() -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let dir = std::env::temp_dir().join(format!("iso4-{}-{n}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Starts the binary with `extra` flags and waits until its socket accepts.
fn spawn(extra: &[&str]) -> (Spawned, UnixStream) {
    spawn_in(fresh_dir(), extra)
}

fn spawn_in(dir: PathBuf, extra: &[&str]) -> (Spawned, UnixStream) {
    let socket = dir.join("sock");
    let child = Command::new(env!("CARGO_BIN_EXE_iso4-v8"))
        .arg("--socket")
        .arg(&socket)
        .args(if extra.contains(&"--id") {
            &[][..]
        } else {
            &["--id", "1"][..]
        })
        .args(extra)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let spawned = Spawned { child, dir, socket };
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Ok(stream) = UnixStream::connect(&spawned.socket) {
            return (spawned, stream);
        }
        assert!(Instant::now() < deadline, "socket never accepted");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn run_to_exit(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_iso4-v8"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// Polls until the child exits; `None` if it is still up after `within`.
fn exit_within(child: &mut Child, within: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

fn frame(message_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = (payload.len() as u32 + 1).to_be_bytes().to_vec();
    out.push(message_type);
    out.extend_from_slice(payload);
    out
}

fn read_frame(stream: &mut UnixStream) -> Vec<u8> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).unwrap();
    let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
    stream.read_exact(&mut body).unwrap();
    body
}

/// The handshake from `closed_stderr.rs`: the version, the role, no
/// incarnation, a format-15 null probe, a 16-byte token. Returns the `Hello` frame body.
fn authenticate_as(stream: &mut UnixStream, role: u8) -> Vec<u8> {
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(TIMEOUT)).unwrap();
    let mut auth = (VERSION.len() as u32).to_be_bytes().to_vec();
    auth.extend_from_slice(VERSION.as_bytes());
    auth.push(role);
    auth.push(0);
    auth.extend_from_slice(&3u32.to_be_bytes());
    auth.extend_from_slice(&[0xFF, 0x0F, 0x30]);
    auth.extend_from_slice(&16u32.to_be_bytes());
    auth.extend_from_slice(&[0xAB; 16]);
    stream.write_all(&frame(0x01, &auth)).unwrap();
    let hello = read_frame(stream);
    assert_eq!(hello[..2], [0x05, 0], "Hello, status ok");
    hello
}

fn authenticate(stream: &mut UnixStream) -> Vec<u8> {
    authenticate_as(stream, 0)
}

/// Greets as a supervisor; returns after the first `StatsPush`.
fn authenticate_supervisor(stream: &mut UnixStream) {
    authenticate_as(stream, 1);
    assert_eq!(read_frame(stream)[0], 0x0E, "the first StatsPush");
}

/// The next frame that is no `StatsPush`.
fn after_pushes(sup: &mut UnixStream) -> Vec<u8> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let body = read_frame(sup);
        if body[0] != 0x0E {
            return body;
        }
        assert!(Instant::now() < deadline, "only pushes, no answer");
    }
}

/// The pusher thread works under the child's OS sandbox too.
#[test]
fn a_real_child_keeps_pushing_its_stats() {
    let (spawned, node) = spawn(&["--tick-ms", "1000"]);
    drop(node);
    // Taken before the first push, so a slow reader never shortens the time.
    let start = Instant::now();
    let mut sup = UnixStream::connect(&spawned.socket).unwrap();
    authenticate_supervisor(&mut sup);
    for _ in 0..2 {
        assert_eq!(read_frame(&mut sup)[0], 0x0E, "a StatsPush every tick");
    }
    // Two ticks since the first push; with the option lost, 0.5 s.
    let took = start.elapsed();
    assert!(took >= Duration::from_secs(2), "{took:?}");
}

#[test]
fn a_drained_child_serves_no_new_connection_and_exits_with_the_last_node_one() {
    let (mut spawned, mut node) = spawn(&[]);
    authenticate(&mut node);
    let mut sup = UnixStream::connect(&spawned.socket).unwrap();
    authenticate_supervisor(&mut sup);

    sup.write_all(&frame(0x0F, &7u32.to_be_bytes())).unwrap();
    let answer = after_pushes(&mut sup);
    assert_eq!(answer, [0x0F, 0, 0, 0, 7, 0], "DrainResult, drained");

    let mut late = UnixStream::connect(&spawned.socket).unwrap();
    // No read timeout: macOS refuses socket options once the peer has closed.
    let (read_tx, read) = std::sync::mpsc::channel();
    std::thread::spawn(move || read_tx.send(late.read(&mut [0u8; 1])));
    let got = read
        .recv_timeout(TIMEOUT)
        .expect("a drained child closes a new connection");
    assert_eq!(got.unwrap(), 0, "closed before any Hello");

    assert!(
        exit_within(&mut spawned.child, Duration::from_millis(300)).is_none(),
        "a Node connection is still open"
    );
    send_run_id(&mut node, 9, "export default 1", None, false);
    assert_draining_refusal(&read_frame(&mut node), 9);
    drop(node);
    let status = exit_within(&mut spawned.child, TIMEOUT).expect("the child exits");
    assert_eq!(status.code(), Some(0));
    // Closed at the accept: a session would have waited for its first frame.
    let stderr = read_stderr(&mut spawned.child);
    assert!(!stderr.contains("failed to read first frame"), "{stderr}");
}

/// `body` is the `Result` that refuses `run_id` because the child is drained.
fn assert_draining_refusal(body: &[u8], run_id: u32) {
    let text = String::from_utf8_lossy(body);
    assert_eq!(body[0], 0x02, "a Result: {text}");
    assert_eq!(body[1..5], run_id.to_be_bytes(), "{text}");
    // Past the u32 slotAllowance: failed, no success, a failure and its code.
    let code = b"ERR_CAPACITY_CPU";
    let mut failure = vec![0, 0, 1, 0, 0, 0, code.len() as u8];
    failure.extend_from_slice(code);
    assert!(body[9..].starts_with(&failure), "{text}");
    assert!(text.contains("this child is draining"), "{text}");
}

#[test]
fn a_drained_child_with_only_a_supervisor_answers_then_exits() {
    let (mut spawned, first) = spawn(&[]);
    drop(first);
    let mut sup = UnixStream::connect(&spawned.socket).unwrap();
    authenticate_supervisor(&mut sup);
    sup.write_all(&frame(0x0F, &7u32.to_be_bytes())).unwrap();
    let answer = after_pushes(&mut sup);
    assert_eq!(answer, [0x0F, 0, 0, 0, 7, 0], "DrainResult, drained");
    let status = exit_within(&mut spawned.child, TIMEOUT).expect("the child exits");
    assert_eq!(status.code(), Some(0));
}

#[test]
fn a_drained_child_answers_a_half_closed_node_peer_before_it_exits() {
    // Few enough for a default socket buffer; a write that blocks times out.
    const RUNS: u32 = 100;
    let (mut spawned, mut node) = spawn(&[]);
    authenticate(&mut node);
    let mut sup = UnixStream::connect(&spawned.socket).unwrap();
    authenticate_supervisor(&mut sup);
    sup.write_all(&frame(0x0F, &7u32.to_be_bytes())).unwrap();
    let answer = after_pushes(&mut sup);
    assert_eq!(answer, [0x0F, 0, 0, 0, 7, 0], "DrainResult, drained");

    for run_id in 0..RUNS {
        send_run_id(&mut node, run_id, "export default 1", None, false);
    }
    node.shutdown(std::net::Shutdown::Write).unwrap();
    for run_id in 0..RUNS {
        assert_draining_refusal(&read_frame(&mut node), run_id);
    }
    let status = exit_within(&mut spawned.child, TIMEOUT).expect("the child exits");
    assert_eq!(status.code(), Some(0));
}

/// A `Run` frame (run id 1) with no key or filename, default limits but
/// `memory_mb`, no globals, imports or call.
fn send_run(stream: &mut UnixStream, code: &str, memory_mb: Option<u32>) {
    send_run_id(stream, 1, code, memory_mb, false);
}

fn send_run_id(sock: &mut UnixStream, run_id: u32, code: &str, memory_mb: Option<u32>, tool: bool) {
    let mut p = run_id.to_be_bytes().to_vec();
    p.push(0);
    p.extend_from_slice(&(code.len() as u32).to_be_bytes());
    p.extend_from_slice(code.as_bytes());
    p.push(0);
    match memory_mb {
        Some(mb) => {
            p.push(1);
            p.extend_from_slice(&mb.to_be_bytes());
        }
        None => p.push(0),
    }
    p.extend_from_slice(&[0u8; 9]);
    p.extend_from_slice(&u32::from(tool).to_be_bytes());
    if tool {
        p.push(0); // bridge
        p.extend_from_slice(&4u32.to_be_bytes());
        p.extend_from_slice(b"tool");
        p.push(1); // enumerable
    }
    p.extend_from_slice(&0u32.to_be_bytes());
    p.push(0);
    sock.write_all(&frame(0x02, &p)).unwrap();
}

fn read_stderr(child: &mut Child) -> String {
    let mut text = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    text
}

#[test]
fn a_missing_socket_directory_is_fatal() {
    let dir = fresh_dir().join("missing");
    let socket = dir.join("sock");
    let out = run_to_exit(&["--socket", socket.to_str().unwrap(), "--id", "1"]);
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    // On Linux the file rules open the socket directory first.
    let sandbox_on = cfg!(target_os = "linux")
        && std::env::var_os("ISO4_NO_OS_SANDBOX").is_none_or(|v| v != "1");
    let expected = if sandbox_on {
        "fatal: socket directory"
    } else {
        "failed to bind socket"
    };
    assert!(stderr.contains(expected), "{stderr}");
}

#[test]
fn bad_flag_values_are_fatal() {
    let long_key = "k".repeat(201);
    for (flag, value) in [
        ("--cores", "0"),
        ("--cores", "x"),
        ("--max-waiting", "0"),
        ("--max-waiting", "x"),
        ("--tick-ms", "0"),
        ("--tick-ms", "x"),
        ("--node-pid", "x"),
        ("--key", ""),
        ("--key", long_key.as_str()),
        ("--id", "x"),
        ("--id", "-1"),
        ("--kind", "warm"),
        ("--warm-budget-bytes", "0"),
        ("--warm-budget-bytes", "x"),
    ] {
        let out = run_to_exit(&["--socket", "/unused/sock", "--id", "1", flag, value]);
        assert_eq!(out.status.code(), Some(1), "{flag} {value}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(&format!("{flag} must be")), "{stderr}");
    }
}

#[test]
fn tick_ms_takes_exactly_one_value() {
    for (args, unknown) in [
        (&["--socket", "/unused/sock", "--tick-ms"][..], "--tick-ms"),
        (&["--tick-ms", "400", "--nope"][..], "--nope"),
    ] {
        let out = run_to_exit(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        let expected = format!("unknown argument: {unknown}\n");
        assert!(stderr.contains(&expected), "{stderr}");
    }
}

#[test]
fn a_missing_id_is_fatal() {
    let out = run_to_exit(&["--socket", "/unused/sock"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--id <u64> is required"), "{stderr}");
}

#[test]
fn hello_reports_the_id_kind_and_key_flags() {
    for (kind, byte) in [("prefix", 1u8), ("oneoff", 2), ("quarantine", 3)] {
        let (_spawned, mut stream) = spawn(&["--id", "7", "--kind", kind, "--key", "k"]);
        let hello = authenticate(&mut stream);
        // Type, status, version, then u64 childId, u8 kind, key present, u32 len, key.
        assert_eq!(hello[2..6], (VERSION.len() as u32).to_be_bytes(), "{kind}");
        let hello = &hello[4 + VERSION.len()..];
        assert_eq!(hello[2..10], 7u64.to_be_bytes(), "{kind}");
        assert_eq!(hello[10], byte, "{kind}");
        assert_eq!(hello[11], 1, "{kind}: key present");
        assert_eq!(hello[12..16], 1u32.to_be_bytes(), "{kind}");
        assert_eq!(hello[16], b'k', "{kind}");
    }
}

#[test]
fn cores_floors_and_caps_the_first_allowance() {
    let (_spawned, mut stream) = spawn(&["--cores", "37"]);
    authenticate(&mut stream);
    send_run(&mut stream, "export default 1", None);
    let body = loop {
        let body = read_frame(&mut stream);
        if body[0] == 0x02 {
            break body;
        }
    };
    // Result: type, u32 runId, u32 slotAllowance. Completion 1 recomputes:
    // cores is the floor, and early growth is capped at 50x cores.
    let slots = u32::from_be_bytes(body[5..9].try_into().unwrap());
    assert!((37..=37 * 50).contains(&slots), "{slots}");
}

#[test]
fn max_waiting_caps_the_runs_waiting_for_a_core() {
    for attempt in 1..=3 {
        let (_spawned, mut stream) = spawn(&["--cores", "1", "--max-waiting", "1"]);
        authenticate(&mut stream);
        send_run_id(&mut stream, 1, "tool(); for (;;) {}", None, true);
        let call = read_frame(&mut stream);
        assert_eq!(call[..5], [0x01, 0, 0, 0, 1], "run 1 holds the core");

        let sent = Instant::now();
        send_run_id(&mut stream, 2, "export default 1", None, false);
        send_run_id(&mut stream, 3, "export default 1", None, false);
        let body = read_frame(&mut stream);
        let elapsed = sent.elapsed();
        assert_eq!(body[..5], [0x02, 0, 0, 0, 3], "expected run 3's result");
        assert_eq!(body[9..12], [0, 0, 1], "run 3 must fail");
        let mut fields = &body[12..];
        let mut string = || {
            let len = u32::from_be_bytes(fields.split_off(..4).unwrap().try_into().unwrap());
            std::str::from_utf8(fields.split_off(..len as usize).unwrap()).unwrap()
        };
        assert_eq!(string(), "ERR_CAPACITY_CPU");
        let _name = string();
        let text = string();
        // Age takes precedence over count only once the queue is old enough.
        if text == "the oldest waiting turn has waited over 20ms for a CPU; nothing ran, retry when load falls" {
            assert!(elapsed >= Duration::from_millis(20), "{elapsed:?}: {text}");
            assert!(attempt < 3, "age masked the count cap in all three attempts");
            continue;
        }
        let expected = "1 runs already wait for a CPU; nothing ran, retry when load falls";
        assert_eq!(text, expected);
        return;
    }
}

/// A throwaway process standing in for Node; killed and reaped on drop.
struct FakeNode(Child);

impl Drop for FakeNode {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn fake_node() -> FakeNode {
    FakeNode(Command::new("sleep").arg("60").spawn().unwrap())
}

#[test]
fn the_child_exits_when_node_is_a_zombie() {
    let mut node = fake_node();
    let pid = node.0.id().to_string();
    let (mut spawned, _stream) = spawn(&["--node-pid", &pid]);
    // Killed but not reaped until `node` drops: a zombie while we assert.
    node.0.kill().unwrap();
    let status = exit_within(&mut spawned.child, Duration::from_secs(3));
    assert_eq!(status.and_then(|s| s.code()), Some(0));
    assert!(read_stderr(&mut spawned.child).contains(&format!("node host pid {pid} is gone")));
}

#[test]
fn the_child_exits_when_node_exited_and_was_collected() {
    let mut node = fake_node();
    let pid = node.0.id().to_string();
    let (mut spawned, _stream) = spawn(&["--node-pid", &pid]);
    node.0.kill().unwrap();
    node.0.wait().unwrap();
    let status = exit_within(&mut spawned.child, Duration::from_secs(3));
    assert_eq!(status.and_then(|s| s.code()), Some(0));
    assert!(read_stderr(&mut spawned.child).contains(&format!("node host pid {pid} is gone")));
}

#[test]
fn the_child_stays_up_while_node_lives() {
    let node = fake_node();
    let (mut spawned, _stream) = spawn(&["--node-pid", &node.0.id().to_string()]);
    assert_eq!(
        exit_within(&mut spawned.child, Duration::from_secs(3)),
        None
    );
}

#[test]
fn the_child_exits_with_a_run_spinning() {
    let mut node = fake_node();
    let (mut spawned, mut stream) = spawn(&["--node-pid", &node.0.id().to_string()]);
    authenticate(&mut stream);
    send_run(&mut stream, "while (true) {}", None);
    std::thread::sleep(Duration::from_millis(300));
    node.0.kill().unwrap();
    let status = exit_within(&mut spawned.child, Duration::from_secs(3));
    assert_eq!(status.and_then(|s| s.code()), Some(0));
}

fn crash_file(spawned: &Spawned) -> String {
    std::fs::read_to_string(spawned.dir.join("crash")).unwrap()
}

#[test]
fn a_signal_death_writes_one_line_and_keeps_the_signal() {
    for (sig, name) in [
        (libc::SIGSEGV, "SIGSEGV"),
        (libc::SIGTRAP, "SIGTRAP"),
        (libc::SIGABRT, "SIGABRT"),
        (libc::SIGBUS, "SIGBUS"),
        (libc::SIGILL, "SIGILL"),
    ] {
        let (mut spawned, _stream) = spawn(&[]);
        assert_eq!(crash_file(&spawned), "", "{name}: empty while alive");
        // SAFETY: kill reads no memory; the pid is our own child, not yet reaped.
        assert_eq!(unsafe { libc::kill(spawned.child.id() as i32, sig) }, 0);
        let status = exit_within(&mut spawned.child, TIMEOUT).expect("child exited");
        assert_eq!(status.signal(), Some(sig), "{name}: {status:?}");
        let line = format!("[iso4-v8] fatal cause={name}\n");
        assert_eq!(crash_file(&spawned), line);
        let stderr = read_stderr(&mut spawned.child);
        assert_eq!(stderr.matches("fatal cause=").count(), 1, "{stderr}");
        assert!(stderr.contains(&line), "{stderr}");
    }
}

#[test]
fn a_signal_line_carries_the_key() {
    let (mut spawned, _stream) = spawn(&["--key", "a b\"c\nd"]);
    assert_eq!(
        // SAFETY: kill reads no memory; the pid is our own child, not yet reaped.
        unsafe { libc::kill(spawned.child.id() as i32, libc::SIGSEGV) },
        0
    );
    let status = exit_within(&mut spawned.child, TIMEOUT).expect("child exited");
    assert_eq!(status.signal(), Some(libc::SIGSEGV));
    assert_eq!(
        crash_file(&spawned),
        "[iso4-v8] fatal cause=SIGSEGV key=\"a b\\\"c\\x0ad\"\n"
    );
}

#[test]
fn an_out_of_memory_names_the_one_off_run() {
    let (mut spawned, mut stream) = spawn(&[]);
    authenticate(&mut stream);
    // DESIGN.md 4.1 measures this one as still aborting the child.
    send_run(
        &mut stream,
        "new Array(50 * 1024 * 1024).fill(0)",
        Some(128),
    );
    let status = exit_within(&mut spawned.child, Duration::from_secs(60)).expect("child exited");
    assert_eq!(status.signal(), Some(libc::SIGTRAP), "{status:?}");
    let file = crash_file(&spawned);
    assert_eq!(file.matches('\n').count(), 1, "{file}");
    assert!(
        file.starts_with("[iso4-v8] fatal cause=oom-heap phase=oneoff run=1 msg=\""),
        "{file}"
    );
    assert!(file.ends_with("\"\n"), "{file}");
    let stderr = read_stderr(&mut spawned.child);
    assert_eq!(stderr.matches("fatal cause=").count(), 1, "{stderr}");
    assert!(stderr.contains(&file), "{stderr}");
}

#[test]
fn a_crash_file_that_cannot_open_leaves_stderr() {
    let dir = fresh_dir();
    std::fs::create_dir(dir.join("crash")).unwrap();
    let (mut spawned, mut stream) = spawn_in(dir, &[]);
    authenticate(&mut stream);
    assert_eq!(
        // SAFETY: kill reads no memory; the pid is our own child, not yet reaped.
        unsafe { libc::kill(spawned.child.id() as i32, libc::SIGSEGV) },
        0
    );
    let status = exit_within(&mut spawned.child, TIMEOUT).expect("child exited");
    assert_eq!(status.signal(), Some(libc::SIGSEGV));
    let stderr = read_stderr(&mut spawned.child);
    assert_eq!(
        stderr.matches("cannot open the crash file").count(),
        1,
        "{stderr}"
    );
    assert!(
        stderr.contains("[iso4-v8] fatal cause=SIGSEGV\n"),
        "{stderr}"
    );
}

#[test]
fn a_child_gives_back_idle_instances_and_serves_on() {
    use iso4_core::testing::testval::{self, TestValue};
    use iso4_wire::frame::{
        self as wire, RustToTsMessageType as FromChild, TsToRustMessageType as ToChild,
    };

    fn text(out: &mut Vec<u8>, value: &str) {
        out.extend((value.len() as u32).to_be_bytes());
        out.extend(value.as_bytes());
    }

    fn result(node: &mut UnixStream) -> (u32, TestValue) {
        let reply = wire::read_rust_to_ts_frame(node).unwrap();
        assert_eq!(reply.message_type, FromChild::Result);
        let p = reply.payload;
        let id = u32::from_be_bytes(p[..4].try_into().unwrap());
        assert_eq!(
            p[8..10],
            [1, 1],
            "run {id}: {}",
            String::from_utf8_lossy(&p)
        );
        let len = u32::from_be_bytes(p[10..14].try_into().unwrap()) as usize;
        (id, testval::from_blob(&p[14..14 + len]))
    }

    fn wait_for_push(sup: &mut UnixStream, done: impl Fn(&wire::StatsPush) -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let reply = wire::read_rust_to_ts_frame(sup).unwrap();
            assert_eq!(
                reply.message_type,
                FromChild::StatsPush,
                "Shed has no reply"
            );
            let push = wire::parse_stats_push_payload(&reply.payload).unwrap();
            if done(&push) {
                return;
            }
            assert!(Instant::now() < deadline, "{push:?}");
        }
    }

    // One core caps each prefix at one instance, even during a timer turn.
    let (spawned, mut node) = spawn(&["--cores", "1", "--tick-ms", "50"]);
    authenticate(&mut node);
    let mut sup = UnixStream::connect(&spawned.socket).unwrap();
    authenticate_supervisor(&mut sup);
    iso4_core::testing::init_platform();
    let mut code = Vec::new();
    text(
        &mut code,
        "let calls = 0;
        export function f() { return ++calls }
        export async function pair() {
            const n = ++calls
            while (calls < 2) await new Promise(done => setTimeout(done, 5))
            return n
        }",
    );
    code.push(0); // no filename
    let shape = [0; 8];
    let hash = wire::prefix_hash(&code, &shape);
    let idle = ["a", "b", "c"];
    for id in ["a", "b", "c", "busy"] {
        let mut p = 1u32.to_be_bytes().to_vec();
        p.extend(hash);
        text(&mut p, id);
        p.push(0); // no key
        p.extend(&code);
        p.extend([0; 2]); // default heap
        p.extend(shape);
        wire::write_ts_to_rust_frame(&mut node, ToChild::Precompile, &p).unwrap();
        let reply = wire::read_rust_to_ts_frame(&mut node).unwrap();
        assert_eq!(reply.message_type, FromChild::PrecompileResult);
        assert_eq!(reply.payload, [0, 0, 0, 1, 1, 0]);
    }

    let args = testval::to_blob(&TestValue::Array(Vec::new()));
    let call = |node: &mut UnixStream, run: u32, id: &str, export: &str| {
        let mut p = run.to_be_bytes().to_vec();
        text(&mut p, id);
        p.extend(hash);
        p.extend([0; 16]); // default limits, no rebindings
        text(&mut p, export);
        p.extend((args.len() as u32).to_be_bytes());
        p.extend(&args);
        wire::write_ts_to_rust_frame(node, ToChild::PrefixRun, &p).unwrap();
    };
    let warm_up = |node: &mut UnixStream| {
        for id in idle {
            call(node, 1, id, "f");
            assert_eq!(result(node), (1, TestValue::Number(1.0)));
        }
    };
    let shed = |stream: &mut UnixStream, bytes| {
        wire::write_ts_to_rust_frame(stream, ToChild::Shed, &wire::encode_shed_payload(bytes))
            .unwrap();
    };

    warm_up(&mut node);
    call(&mut node, 2, "busy", "pair");
    wait_for_push(&mut sup, |p| (p.instances, p.running) == (4, 1));
    shed(&mut sup, 0);
    // Discard pushes queued before the supervisor processed the zero request.
    wire::write_ts_to_rust_frame(&mut sup, ToChild::Stats, &[]).unwrap();
    let stats = after_pushes(&mut sup);
    assert_eq!(stats[0], FromChild::StatsResult as u8);
    assert_eq!(stats[13..17], 3u32.to_be_bytes(), "three warm idle");
    shed(&mut node, u64::MAX);
    call(&mut node, 1, "a", "f");
    assert_eq!(result(&mut node), (1, TestValue::Number(2.0)));
    for _ in 0..3 {
        wait_for_push(&mut sup, |p| {
            assert_eq!(p.instances, 4);
            true
        });
    }
    shed(&mut sup, 1);
    wait_for_push(&mut sup, |p| (p.instances, p.running) == (3, 1));
    shed(&mut sup, u64::MAX);
    wait_for_push(&mut sup, |p| {
        (p.instances, p.running, p.idle_bytes) == (1, 1, 0)
    });

    call(&mut node, 3, "busy", "pair");
    let mut pair = [result(&mut node), result(&mut node)];
    pair.sort_by_key(|r| r.0);
    assert_eq!(
        pair,
        [(2, TestValue::Number(1.0)), (3, TestValue::Number(2.0))]
    );
    warm_up(&mut node);
    wait_for_push(&mut sup, |p| (p.instances, p.running) == (4, 0));
}
