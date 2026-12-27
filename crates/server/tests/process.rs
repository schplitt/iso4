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

/// The handshake from `closed_stderr.rs`: the version, role node, no
/// incarnation, a format-15 null probe, a 16-byte token, a
/// member number, not pinned. Returns the `Hello` frame body.
fn authenticate(stream: &mut UnixStream) -> Vec<u8> {
    authenticate_member(stream, [0xCD; 16])
}

fn authenticate_member(stream: &mut UnixStream, member: [u8; 16]) -> Vec<u8> {
    authenticate_pinned(stream, member, false)
}

fn authenticate_pinned(stream: &mut UnixStream, member: [u8; 16], pinned: bool) -> Vec<u8> {
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let mut auth = (VERSION.len() as u32).to_be_bytes().to_vec();
    auth.extend_from_slice(VERSION.as_bytes());
    auth.push(0);
    auth.push(0);
    auth.extend_from_slice(&3u32.to_be_bytes());
    auth.extend_from_slice(&[0xFF, 0x0F, 0x30]);
    auth.extend_from_slice(&16u32.to_be_bytes());
    auth.extend_from_slice(&[0xAB; 16]);
    auth.push(1);
    auth.extend_from_slice(&member);
    auth.push(u8::from(pinned));
    stream.write_all(&frame(0x01, &auth)).unwrap();
    let hello = read_frame(stream);
    assert_eq!(hello[..2], [0x05, 0], "Hello, status ok");
    hello
}

/// [`authenticate`] as a supervisor; returns after the first `StatsPush`.
fn authenticate_supervisor(stream: &mut UnixStream) {
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let mut auth = (VERSION.len() as u32).to_be_bytes().to_vec();
    auth.extend_from_slice(VERSION.as_bytes());
    auth.push(1);
    auth.push(0);
    auth.extend_from_slice(&3u32.to_be_bytes());
    auth.extend_from_slice(&[0xFF, 0x0F, 0x30]);
    auth.extend_from_slice(&16u32.to_be_bytes());
    auth.extend_from_slice(&[0xAB; 16]);
    auth.push(0); // no member number
    stream.write_all(&frame(0x01, &auth)).unwrap();
    assert_eq!(read_frame(stream)[..2], [0x05, 0], "Hello, status ok");
    assert_eq!(read_frame(stream)[0], 0x0E, "the first StatsPush");
}

/// The pusher thread works under the child's OS sandbox too.
#[test]
fn a_real_child_keeps_pushing_its_stats() {
    let (spawned, node) = spawn(&["--tick-ms", "20"]);
    drop(node);
    let mut sup = UnixStream::connect(&spawned.socket).unwrap();
    authenticate_supervisor(&mut sup);
    for _ in 0..3 {
        assert_eq!(read_frame(&mut sup)[0], 0x0E, "a StatsPush every tick");
    }
}

#[test]
fn a_drained_child_serves_no_new_connection_and_exits_with_the_last_node_one() {
    let (mut spawned, mut node) = spawn(&[]);
    authenticate(&mut node);
    let mut sup = UnixStream::connect(&spawned.socket).unwrap();
    authenticate_supervisor(&mut sup);

    sup.write_all(&frame(0x0F, &7u32.to_be_bytes())).unwrap();
    let answer = loop {
        let body = read_frame(&mut sup);
        if body[0] != 0x0E {
            break body;
        }
    };
    assert_eq!(answer, [0x0F, 0, 0, 0, 7, 0], "DrainResult, drained");

    let mut late = UnixStream::connect(&spawned.socket).unwrap();
    late.set_read_timeout(Some(TIMEOUT)).unwrap();
    let mut byte = [0u8; 1];
    assert_eq!(late.read(&mut byte).unwrap(), 0, "closed before any Hello");

    assert!(
        exit_within(&mut spawned.child, Duration::from_millis(300)).is_none(),
        "a Node connection is still open"
    );
    drop(node);
    let status = exit_within(&mut spawned.child, TIMEOUT).expect("the child exits");
    assert_eq!(status.code(), Some(0));
}

#[test]
fn a_drained_child_with_only_a_supervisor_answers_then_exits() {
    let (mut spawned, first) = spawn(&[]);
    drop(first);
    let mut sup = UnixStream::connect(&spawned.socket).unwrap();
    authenticate_supervisor(&mut sup);
    sup.write_all(&frame(0x0F, &7u32.to_be_bytes())).unwrap();
    let answer = loop {
        let body = read_frame(&mut sup);
        if body[0] != 0x0E {
            break body;
        }
    };
    assert_eq!(answer, [0x0F, 0, 0, 0, 7, 0], "DrainResult, drained");
    let status = exit_within(&mut spawned.child, TIMEOUT).expect("the child exits");
    assert_eq!(status.code(), Some(0));
}

#[test]
fn a_drained_child_answers_a_half_closed_node_peer_before_it_exits() {
    const RUNS: u32 = 5_000;
    let (mut spawned, mut node) = spawn(&[]);
    authenticate(&mut node);
    let mut sup = UnixStream::connect(&spawned.socket).unwrap();
    authenticate_supervisor(&mut sup);
    sup.write_all(&frame(0x0F, &7u32.to_be_bytes())).unwrap();
    while read_frame(&mut sup)[0] != 0x0F {}

    // More refusals than the socket buffer holds, so some are still queued at the EOF.
    for run_id in 0..RUNS {
        send_run_id(&mut node, run_id, "export default 1", None);
    }
    node.shutdown(std::net::Shutdown::Write).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    for run_id in 0..RUNS {
        let body = read_frame(&mut node);
        assert_eq!(body[1..5], run_id.to_be_bytes(), "every run is answered");
    }
    let status = exit_within(&mut spawned.child, TIMEOUT).expect("the child exits");
    assert_eq!(status.code(), Some(0));
}

/// A `Run` frame (run id 1) with no key or filename, default limits but
/// `memory_mb`, no globals, imports or call.
fn send_run(stream: &mut UnixStream, code: &str, memory_mb: Option<u32>) {
    send_run_id(stream, 1, code, memory_mb);
}

fn send_run_id(stream: &mut UnixStream, run_id: u32, code: &str, memory_mb: Option<u32>) {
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
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.push(0);
    stream.write_all(&frame(0x02, &p)).unwrap();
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
        ("--node-pid", "x"),
        ("--activity-fd", "2"),
        ("--activity-fd", "x"),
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
    let (_spawned, mut stream) = spawn(&["--cores", "1", "--max-waiting", "1"]);
    authenticate(&mut stream);
    // The spinner holds the only core for its 5 s CPU limit; the others wait.
    send_run_id(&mut stream, 1, "for (;;) {}", None);
    send_run_id(&mut stream, 2, "export default 1", None);
    send_run_id(&mut stream, 3, "export default 1", None);
    for _ in 0..3 {
        let body = loop {
            let body = read_frame(&mut stream);
            if body[0] == 0x02 {
                break body;
            }
        };
        let text = String::from_utf8_lossy(&body);
        if text.contains("ERR_CAPACITY_CPU") {
            assert!(text.contains("1 runs already wait for a CPU"), "{text}");
            return;
        }
    }
    panic!("expected a run to be refused at the configured cap");
}

/// Fills the four places of `stream`'s child and returns the first refusal.
fn first_refusal(stream: &mut UnixStream) -> String {
    // The spinner holds the only core for its 5 s CPU limit; the others wait.
    send_run_id(stream, 1, "for (;;) {}", None);
    for run_id in 2..=7 {
        send_run_id(stream, run_id, "export default 1", None);
    }
    loop {
        let body = read_frame(stream);
        if body[0] == 0x02 {
            return String::from_utf8_lossy(&body).into_owned();
        }
    }
}

#[test]
fn places_are_kept_for_the_other_members_while_they_are_connected() {
    let start = || {
        let (spawned, mut a) = spawn(&["--cores", "1", "--max-waiting", "4"]);
        authenticate(&mut a);
        (spawned, a)
    };
    // A supervisor is no member, and neither is a second connection of one.
    let (spawned, mut a) = start();
    let mut sup = UnixStream::connect(&spawned.socket).unwrap();
    authenticate_supervisor(&mut sup);
    let mut again = UnixStream::connect(&spawned.socket).unwrap();
    authenticate(&mut again);
    let text = first_refusal(&mut a);
    assert!(text.contains("4 runs already wait for a CPU"), "{text}");

    let (spawned, mut a) = start();
    let mut b = UnixStream::connect(&spawned.socket).unwrap();
    authenticate_member(&mut b, [0xEF; 16]);
    let text = first_refusal(&mut a);
    assert!(text.contains("kept for other sandboxes"), "{text}");

    let (spawned, mut a) = start();
    let mut b = UnixStream::connect(&spawned.socket).unwrap();
    authenticate_member(&mut b, [0xEF; 16]);
    b.shutdown(std::net::Shutdown::Write).unwrap();
    let mut end = Vec::new();
    b.read_to_end(&mut end).unwrap();
    let text = first_refusal(&mut a);
    assert!(text.contains("4 runs already wait for a CPU"), "{text}");
}

fn join(spawned: &Spawned, member: u8, pinned: bool) -> UnixStream {
    let mut stream = UnixStream::connect(&spawned.socket).unwrap();
    authenticate_pinned(&mut stream, [member; 16], pinned);
    stream
}

/// Starts runs that wait for longer than the test lasts.
fn start_waiting(stream: &mut UnixStream, run_ids: std::ops::RangeInclusive<u32>) {
    for run_id in run_ids {
        let code = "await new Promise((r) => setTimeout(r, 25000)); export default 1";
        send_run_id(stream, run_id, code, None);
    }
}

/// The next frame but `Started`.
fn next_answer(stream: &mut UnixStream) -> Vec<u8> {
    loop {
        let body = read_frame(stream);
        if body[0] != 0x10 {
            return body;
        }
    }
}

/// `activeRuns`; nothing but `Started` may come before the answer.
fn active_runs(stream: &mut UnixStream) -> u32 {
    stream.write_all(&frame(0x08, &[])).unwrap();
    let body = next_answer(stream);
    assert_eq!(body[0], 0x06, "StatsResult");
    u32::from_be_bytes(body[1..5].try_into().unwrap())
}

/// The next `SlotLimit`: the number, and whether several members share.
fn slot_limit(stream: &mut UnixStream) -> (u32, bool) {
    let body = next_answer(stream);
    assert_eq!((body[0], body.len()), (0x12, 6), "SlotLimit");
    let limit = u32::from_be_bytes(body[1..5].try_into().unwrap());
    (limit, body[5] == 1)
}

/// Reads `SlotLimit`s, each lower than the one before, down to `limit`.
fn comes_down_to(stream: &mut UnixStream, mut from: u32, limit: u32) {
    while from != limit {
        let (now, shared) = slot_limit(stream);
        assert!(shared && now < from && now >= limit, "{from}, then {now}");
        from = now;
    }
}

/// The number on the `Result` of a run that ends at once.
fn result_allowance(stream: &mut UnixStream, run_id: u32) -> u32 {
    send_run_id(stream, run_id, "export default 1", None);
    let body = next_answer(stream);
    assert_eq!(body[0], 0x02, "Result");
    u32::from_be_bytes(body[5..9].try_into().unwrap())
}

#[test]
fn a_member_alone_gets_the_number_with_its_results_and_no_other_frame() {
    let (spawned, mut a) = spawn(&["--cores", "4"]);
    authenticate(&mut a);
    let mut again = UnixStream::connect(&spawned.socket).unwrap();
    authenticate(&mut again);
    let mut sup = UnixStream::connect(&spawned.socket).unwrap();
    authenticate_supervisor(&mut sup);
    assert!(result_allowance(&mut a, 1) >= 4);
    start_waiting(&mut a, 2..=5);
    assert_eq!(active_runs(&mut a), 4);
    assert_eq!(active_runs(&mut again), 4, "on every connection of it");
}

/// Four places, and no run ends, so the number for the whole process stays.
#[test]
fn a_flooding_member_comes_down_for_a_second_one_and_goes_up_again() {
    let (spawned, _first) = spawn(&["--cores", "4"]);
    let mut a = join(&spawned, 1, false);
    start_waiting(&mut a, 1..=4);
    assert_eq!(active_runs(&mut a), 4);

    let mut b = join(&spawned, 2, false);
    assert_eq!(slot_limit(&mut b), (2, true));
    assert_eq!(slot_limit(&mut a), (4, true), "the second one runs nothing");
    start_waiting(&mut b, 1..=2);
    comes_down_to(&mut a, 4, 2);
    assert_eq!((active_runs(&mut a), active_runs(&mut b)), (4, 2));

    drop(b);
    assert_eq!(slot_limit(&mut a), (4, false), "alone again");
    assert_eq!(active_runs(&mut a), 4);
}

#[test]
fn an_idle_member_is_told_too() {
    let (spawned, _first) = spawn(&["--cores", "4"]);
    let mut idle = join(&spawned, 1, false);
    assert_eq!(active_runs(&mut idle), 0);
    let _b = join(&spawned, 2, false);
    assert_eq!(slot_limit(&mut idle), (2, true));
    let c = join(&spawned, 3, false);
    assert_eq!(slot_limit(&mut idle), (1, true));
    drop(c);
    assert_eq!(slot_limit(&mut idle), (2, true));
}

#[test]
fn what_a_pinned_member_runs_is_taken_from_the_others() {
    let (spawned, _first) = spawn(&["--cores", "4"]);
    let mut a = join(&spawned, 1, false);
    let mut pinned = join(&spawned, 2, true);
    assert_eq!(slot_limit(&mut a), (4, true), "it runs nothing yet");
    start_waiting(&mut pinned, 1..=6);
    comes_down_to(&mut a, 4, 1);
    assert_eq!(active_runs(&mut pinned), 6, "and it is told nothing");
    drop(pinned);
    assert_eq!(slot_limit(&mut a), (4, false));
}

#[test]
fn a_result_carries_no_number_while_several_members_share() {
    let (spawned, _first) = spawn(&["--cores", "4"]);
    let mut a = join(&spawned, 1, false);
    let b = join(&spawned, 2, false);
    assert_eq!(slot_limit(&mut a), (2, true));
    // Its first run moves its own number, which can come before the Result.
    send_run_id(&mut a, 1, "export default 1", None);
    let result = loop {
        let body = next_answer(&mut a);
        if body[0] == 0x02 {
            break body;
        }
    };
    assert_eq!(result[5..9], [0; 4]);
    drop(b);
    while slot_limit(&mut a).1 {}
    assert!(result_allowance(&mut a, 2) >= 4);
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
fn a_process_that_only_has_the_pid_of_node_ends_the_child() {
    let node = fake_node();
    let pid = node.0.id().to_string();
    let dir = fresh_dir();
    let socket = dir.join("sock");
    let mut args = vec!["--socket", socket.to_str().unwrap(), "--id", "1"];
    args.extend(["--node-pid", &pid, "--node-start", "1"]);
    let output = run_to_exit(&args);
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(output.status.code(), Some(0));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains(&format!("node host pid {pid} is gone")),
        "{stderr}"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn the_child_stays_up_while_node_lives_with_its_start_time() {
    let node = fake_node();
    let pid = node.0.id().to_string();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let (_, fields) = stat.rsplit_once(')').unwrap();
    let start = fields.split_whitespace().nth(19).unwrap();
    let (mut spawned, _stream) = spawn(&["--node-pid", &pid, "--node-start", start]);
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
