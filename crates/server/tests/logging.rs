//! `ISO4_LOG` and the run and connection lines, observed on the real binary.
#![expect(clippy::unwrap_used, reason = "test helpers")]

mod common;
use common::VERSION;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TIMEOUT: Duration = Duration::from_secs(10);

/// The child, its stderr lines as they arrive, and its directory, cleaned up
/// however the test ends.
struct Spawned {
    child: Child,
    dir: PathBuf,
    lines: Receiver<String>,
    seen: Vec<String>,
}

impl Drop for Spawned {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Spawned {
    /// The first line starting with `prefix`; every line read meanwhile is kept.
    fn wait_for(&mut self, prefix: &str) -> String {
        if let Some(line) = self.seen.iter().find(|l| l.starts_with(prefix)) {
            return line.clone();
        }
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    self.seen.push(line.clone());
                    if line.starts_with(prefix) {
                        return line;
                    }
                }
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                    panic!("no line starting {prefix:?}; saw {:#?}", self.seen)
                }
            }
        }
    }
}

/// Starts the binary on one core thread with only `env` from the `ISO4_LOG`
/// family set, and returns once its socket accepts.
fn spawn(env: &[(&str, &str)]) -> (Spawned, UnixStream) {
    spawn_with(env, |_| {})
}

/// [`spawn`], after `prepare` has seen the child's directory.
fn spawn_with(env: &[(&str, &str)], prepare: impl FnOnce(&Path)) -> (Spawned, UnixStream) {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let dir = std::env::temp_dir().join(format!("iso4-log-{}-{n}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    prepare(&dir);
    let socket = dir.join("sock");
    let mut command = Command::new(env!("CARGO_BIN_EXE_iso4-v8"));
    command
        .arg("--socket")
        .arg(&socket)
        .args(["--id", "1", "--cores", "1"])
        .env_remove("ISO4_LOG")
        .env_remove("ISO4_V8_TRACE")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for (name, value) in env {
        command.env(name, value);
    }
    let mut child = command.spawn().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (tx, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                return;
            }
        }
    });
    let spawned = Spawned {
        child,
        dir,
        lines,
        seen: Vec::new(),
    };
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Ok(stream) = UnixStream::connect(&socket) {
            stream.set_read_timeout(Some(TIMEOUT)).unwrap();
            return (spawned, stream);
        }
        assert!(Instant::now() < deadline, "socket never accepted");
        std::thread::sleep(Duration::from_millis(20));
    }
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

/// The handshake from `process.rs`, under `version`. Returns the `Hello` body.
fn authenticate_as(stream: &mut UnixStream, version: &str) -> Vec<u8> {
    let mut auth = (version.len() as u32).to_be_bytes().to_vec();
    auth.extend_from_slice(version.as_bytes());
    auth.push(0);
    auth.push(0);
    auth.extend_from_slice(&3u32.to_be_bytes());
    auth.extend_from_slice(&[0xFF, 0x0F, 0x30]);
    auth.extend_from_slice(&16u32.to_be_bytes());
    auth.extend_from_slice(&[0xAB; 16]);
    stream.write_all(&frame(0x01, &auth)).unwrap();
    read_frame(stream)
}

/// Authenticates, runs `code` as runs 1 and 2 in turn, sends Close and
/// waits for the socket to close.
///
/// On one core thread, run 2's Result means run 1's line is written. The
/// connection line is written before the socket closes. stderr is one pipe,
/// so a line read after those has every earlier one before it.
fn two_runs_then_close(stream: &mut UnixStream, code: &str) {
    assert_eq!(authenticate_as(stream, VERSION)[..2], [0x05, 0], "Hello ok");
    for run_id in 1u32..=2 {
        let mut p = run_id.to_be_bytes().to_vec();
        p.push(0);
        p.extend_from_slice(&(code.len() as u32).to_be_bytes());
        p.extend_from_slice(code.as_bytes());
        p.push(0);
        p.push(0);
        p.extend_from_slice(&[0u8; 9]);
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&0u32.to_be_bytes());
        p.push(0);
        stream.write_all(&frame(0x02, &p)).unwrap();
        assert_eq!(read_frame(stream)[0], 0x02, "Result");
    }
    stream.write_all(&frame(0x0D, &[])).unwrap();
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty(), "nothing after Close");
}

const CODE: &str = "export default 1";

/// No line in `seen` starts with `[iso4-v8] <prefix>`.
fn assert_hidden(seen: &[String], prefixes: &[&str]) {
    for prefix in prefixes {
        assert!(
            !seen
                .iter()
                .any(|l| l.starts_with(&format!("[iso4-v8] {prefix}"))),
            "{prefix}: {seen:#?}"
        );
    }
}

impl Spawned {
    /// Ends the child and returns every line it wrote.
    fn finish(mut self) -> Vec<String> {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        while let Ok(line) = self.lines.recv_timeout(TIMEOUT) {
            self.seen.push(line);
        }
        std::mem::take(&mut self.seen)
    }
}

/// One line of each level the binary writes, in one scenario.
const ERROR: &str = "cannot open the crash file at ";
const WARN: &str = "iso4 version mismatch";
const INFO: &str = "capacity: ";
const DEBUG: &str = "run run_id=1 ";

/// The levels of the lines written under `env`; a complaint about
/// `ISO4_LOG` counts as `complaint`.
fn levels_shown(env: &[(&str, &str)]) -> Vec<&'static str> {
    let (spawned, mut stream) = spawn_with(env, |dir| {
        std::fs::create_dir(dir.join("crash")).unwrap();
    });
    two_runs_then_close(&mut stream, CODE);
    let mut refused = UnixStream::connect(spawned.dir.join("sock")).unwrap();
    refused.set_read_timeout(Some(TIMEOUT)).unwrap();
    authenticate_as(&mut refused, "0.0.0-other");
    // The warn line is written before the refusing Hello.
    let lines = spawned.finish();
    [
        ("complaint", "ISO4_LOG="),
        ("error", ERROR),
        ("warn", WARN),
        ("info", INFO),
        ("debug", DEBUG),
    ]
    .into_iter()
    .filter(|(_, text)| {
        lines
            .iter()
            .any(|l| l.starts_with(&format!("[iso4-v8] {text}")))
    })
    .map(|(level, _)| level)
    .collect()
}

#[test]
fn each_level_shows_its_own_lines_and_the_more_severe_ones() {
    for (level, want) in [
        ("error", &["error"][..]),
        ("warn", &["error", "warn"]),
        ("info", &["error", "warn", "info"]),
        ("debug", &["error", "warn", "info", "debug"]),
        ("trace", &["error", "warn", "info", "debug"]),
    ] {
        assert_eq!(levels_shown(&[("ISO4_LOG", level)]), want, "{level}");
    }
}

#[test]
fn a_missing_or_empty_level_means_info() {
    let info = ["error", "warn", "info"];
    assert_eq!(levels_shown(&[]), info);
    assert_eq!(levels_shown(&[("ISO4_LOG", "")]), info);
}

#[test]
fn an_invalid_level_means_info_with_a_complaint() {
    let info = ["complaint", "error", "warn", "info"];
    for raw in ["loud", "off", "5"] {
        assert_eq!(levels_shown(&[("ISO4_LOG", raw)]), info, "{raw}");
    }
}

/// A peer's bytes stay out of the lines about its broken frames.
#[test]
fn a_malformed_frame_line_carries_no_payload_text() {
    const MARK: &[u8] = b"MARKER_7f3a";
    let (spawned, _first) = spawn(&[("ISO4_LOG", "trace")]);
    let connect = || {
        let stream = UnixStream::connect(spawned.dir.join("sock")).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream
    };
    let drain = |mut stream: UnixStream| {
        // Bytes the child never read turn its close into a reset.
        let _ = stream.read_to_end(&mut Vec::new());
    };
    // An Authenticate that is only text, and one naming a marked version.
    let mut stream = connect();
    stream.write_all(&frame(0x01, MARK)).unwrap();
    drain(stream);
    let mut stream = connect();
    authenticate_as(&mut stream, "MARKER_7f3a");
    drain(stream);
    // Run, Precompile, PrefixRun, DisposePrefix and a late BridgeResponse
    // whose bytes are only text.
    for message_type in [0x02, 0x03, 0x04, 0x05, 0x06, 0x7F] {
        let mut stream = connect();
        authenticate_as(&mut stream, VERSION);
        stream.write_all(&frame(message_type, MARK)).unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        drain(stream);
    }
    let lines = spawned.finish();
    for want in [
        "bad Authenticate payload: ",
        "iso4 version mismatch",
        "malformed Run payload: ",
        "malformed Precompile payload: ",
        "malformed PrefixRun payload: ",
        "malformed DisposePrefix payload: ",
    ] {
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with(&format!("[iso4-v8] {want}"))),
            "{want}: {lines:#?}"
        );
    }
    for line in lines.iter().filter(|l| l.contains(" payload: ")) {
        assert!(line.contains(" conn="), "{line}");
    }
    assert!(
        !lines.iter().any(|l| l.contains("MARKER")),
        "marked text in {lines:#?}"
    );
}

#[test]
fn debug_adds_one_run_line_and_the_connection_line_sums_up() {
    let (mut spawned, mut stream) = spawn(&[("ISO4_LOG", "debug")]);
    two_runs_then_close(&mut stream, CODE);
    let run = spawned.wait_for("[iso4-v8] run ");
    assert!(
        run.starts_with(&format!(
            "[iso4-v8] run run_id=1 conn=1 kind=oneoff outcome=ok send=ok code_bytes={} \
             globals=0 imports=0 duration_ms=",
            CODE.len()
        )),
        "{run}"
    );
    let conn = spawned.wait_for("[iso4-v8] connection ");
    assert!(
        conn.starts_with(
            "[iso4-v8] connection conn=1 role=node handshake=ok runs=2 refused=0 \
             late_frames=0 stray_terminates=0 close=frame duration_ms="
        ),
        "{conn}"
    );
    let firsts = spawned
        .seen
        .iter()
        .filter(|l| l.starts_with("[iso4-v8] run run_id=1 "))
        .count();
    assert_eq!(firsts, 1, "{:#?}", spawned.seen);
}

#[test]
fn info_is_the_default_and_hides_run_lines() {
    let (mut spawned, mut stream) = spawn(&[]);
    spawned.wait_for("[iso4-v8] capacity: ");
    spawned.wait_for("[iso4-v8] sandbox ");
    two_runs_then_close(&mut stream, CODE);
    spawned.wait_for("[iso4-v8] connection conn=1 ");
    assert_hidden(&spawned.seen, &["run run_id=1 "]);
}

#[test]
fn v8_trace_still_turns_run_lines_on() {
    let (mut spawned, mut stream) = spawn(&[("ISO4_V8_TRACE", "1")]);
    two_runs_then_close(&mut stream, CODE);
    spawned.wait_for("[iso4-v8] run run_id=1 conn=1 kind=oneoff outcome=ok ");
}

#[test]
fn warn_hides_info_lines() {
    let (mut spawned, mut stream) = spawn(&[("ISO4_LOG", "warn")]);
    two_runs_then_close(&mut stream, CODE);
    // A refused handshake after that is a warn line, so it reads after them.
    let mut refused = UnixStream::connect(spawned.dir.join("sock")).unwrap();
    refused.set_read_timeout(Some(TIMEOUT)).unwrap();
    authenticate_as(&mut refused, "0.0.0-other");
    spawned.wait_for("[iso4-v8] connection conn=2 ");
    assert_hidden(
        &spawned.seen,
        &[
            "capacity: ",
            "sandbox ",
            "listening on",
            "connection conn=1 ",
            "run run_id=1 ",
        ],
    );
}

#[test]
fn an_unknown_level_falls_back_to_info_and_says_so() {
    let (mut spawned, _stream) = spawn(&[("ISO4_LOG", "loud")]);
    let complaint = spawned.wait_for("[iso4-v8] ISO4_LOG=");
    assert_eq!(
        complaint,
        "[iso4-v8] ISO4_LOG=\"loud\" is not one of error, warn, info, debug, trace; using info"
    );
    spawned.wait_for("[iso4-v8] capacity: ");
}

#[test]
fn a_failed_write_shows_on_the_connection_line() {
    let mut dispose = 7u32.to_be_bytes().to_vec();
    dispose.extend_from_slice(&1u32.to_be_bytes());
    dispose.push(b'p');
    // DisposePrefix goes on reading after the failed answer, Stats does not.
    failed_write(&frame(0x05, &dispose));
    failed_write(&frame(0x08, &[]));
}

/// Sends `request` when the child's answer to it cannot be written.
fn failed_write(request: &[u8]) {
    let (mut spawned, mut stream) = spawn(&[]);
    assert_eq!(
        authenticate_as(&mut stream, VERSION)[..2],
        [0x05, 0],
        "Hello ok"
    );
    // The child's next write fails, its reads still work.
    stream.shutdown(std::net::Shutdown::Read).unwrap();
    stream.write_all(request).unwrap();
    let closed = spawned.wait_for("[iso4-v8] outbox closed: ");
    assert!(closed.ends_with(" conn=1"), "{closed}");
    let conn = spawned.wait_for("[iso4-v8] connection conn=1 ");
    assert!(conn.contains(" close=write_failed "), "{conn}");
}

#[test]
fn a_refused_handshake_is_one_warn_connection_line() {
    let (mut spawned, mut stream) = spawn(&[]);
    let hello = authenticate_as(&mut stream, "0.0.0-other");
    assert_eq!(hello[0], 0x05, "Hello");
    assert_ne!(hello[1], 0, "not ok");
    let conn = spawned.wait_for("[iso4-v8] connection ");
    assert!(
        conn.starts_with(
            "[iso4-v8] connection conn=1 role=- handshake=version_mismatch runs=0 refused=0 \
             late_frames=0 stray_terminates=0 close=handshake duration_ms="
        ),
        "{conn}"
    );
}
