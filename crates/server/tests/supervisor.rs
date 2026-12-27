//! The supervisor program over the real sandbox program.
#![cfg(target_os = "linux")]
#![expect(clippy::unwrap_used, reason = "test helpers")]

#[path = "../../pool/tests/common/mod.rs"]
mod common;
#[path = "common/limited.rs"]
mod limited;

use common::{
    frame, join, join_frame, next, read_to_end, start, start_logging, wait_until, Message, TempDir,
};
use iso4_types::activity::{Load, Snapshot, BYTES};
use iso4_wire::frame::{
    self as wire, RustToTsMessageType as FromChild, TsToRustMessageType as ToChild, VERSION,
};
use std::fs::File;
use std::io::Write as _;
use std::net::{Shutdown, TcpListener};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{FileExt as _, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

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
    assert_eq!(lines, [VERSION, "ready"]);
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
    assert_eq!(socket, Path::new("1.1/sock"));
    UnixStream::connect(dir.0.join(&socket)).unwrap();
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
    assert_eq!((exit, retry_ms), ((2, libc::SIGKILL), 0));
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

/// The end of a `Welcome`: `--main-pid`, `--main-start` and the secret.
fn main_and_secret(welcome: &[u8]) -> (u32, u64, Vec<u8>) {
    let (rest, secret) = welcome.split_at(welcome.len() - 16);
    let (rest, start) = rest[..rest.len() - 4].split_at(rest.len() - 12);
    let pid = &rest[rest.len() - 4..];
    (
        u32::from_be_bytes(pid.try_into().unwrap()),
        u64::from_be_bytes(start.try_into().unwrap()),
        secret.to_vec(),
    )
}

/// A connection of a sandbox object to its process.
fn connected(socket: &Path, secret: &[u8]) -> UnixStream {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream.set_read_timeout(Some(common::TIMEOUT)).unwrap();
    let mut auth = (VERSION.len() as u32).to_be_bytes().to_vec();
    auth.extend(VERSION.as_bytes());
    auth.extend([0, 0, 0, 0, 0, 3, 0xFF, 0x0F, 0x30, 0, 0, 0, 16]);
    auth.extend(secret);
    auth.push(1);
    auth.extend([0xCD; 16]);
    auth.push(0);
    wire::write_frame(&mut stream, 1, &auth).unwrap();
    assert_eq!(frame(&mut stream).unwrap().0, 0x05, "no Hello");
    stream
}

fn run_for(stream: &mut UnixStream, ms: u32) {
    let code = format!("await new Promise((done) => setTimeout(done, {ms}))");
    let mut run = 1u32.to_be_bytes().to_vec();
    run.push(0);
    run.extend((code.len() as u32).to_be_bytes());
    run.extend(code.as_bytes());
    // Without a name or limits of its own, and nothing brought along.
    run.extend([0; 11]);
    run.extend([0; 9]);
    wire::write_frame(stream, 2, &run).unwrap();
}

/// A supervisor dies while a run of one member is in flight for `ms`. Another
/// member joins the next one and leaves, before the first is back. Returns how
/// long that took from the start of the next one, and whether the run got its
/// result.
fn leaves_first(ms: u32) -> (Duration, bool) {
    let dir = TempDir::new();
    let lines = start(&program(), &dir.0, Path::new(BINARY));
    assert_eq!(lines, [VERSION, "ready"]);
    let mut host = UnixStream::connect(dir.0.join("ctl.sock")).unwrap();
    host.write_all(&join_frame(VERSION, &[0; 6])).unwrap();
    let (kind, welcome) = frame(&mut host).unwrap();
    assert_eq!(kind, 4, "not welcome");
    let (main, begun, secret) = main_and_secret(&welcome);
    let (_, pid, socket) = ready(&mut host);
    let mut runs = connected(&dir.0.join(socket), &secret);
    run_for(&mut runs, ms);
    std::thread::sleep(Duration::from_millis(100));
    signal(pid_of(&host), libc::SIGKILL);
    read_to_end(host);

    let since = Instant::now();
    let next = Command::new(program())
        .args(["--dir".as_ref(), dir.0.as_os_str()])
        .args(["--binary", BINARY, "--node-pid", &main.to_string()])
        .args(["--warm-budget-bytes", "1000000000"])
        .args(["--host-reserve-bytes", "0"])
        .args(["--main-pid", &main.to_string()])
        .args(["--main-start", &begun.to_string()])
        .stderr(std::process::Stdio::inherit())
        .output()
        .unwrap();
    assert!(String::from_utf8(next.stdout)
        .unwrap()
        .contains("\nready\n"));
    let visitor = join(&dir.0);
    visitor.shutdown(Shutdown::Write).unwrap();
    // What comes before its result says nothing. After two numbers it says whether the run succeeded.
    let result = std::iter::from_fn(|| frame(&mut runs)).find(|(kind, _)| *kind == 0x02);
    let whole = result.is_some_and(|(_, payload)| payload[8] == 1);
    read_to_end(visitor);
    let took = since.elapsed();
    assert!(is_gone(pid));
    assert!(!dir.0.exists());
    (took, whole)
}

#[test]
fn a_new_supervisor_waits_for_the_runs_of_who_is_not_back_yet() {
    let (took, whole) = leaves_first(2_000);
    assert!(whole, "the run was lost");
    // It ends soon after them.
    assert!(took < Duration::from_secs(8), "{took:?}");
}

#[test]
fn a_new_supervisor_waits_for_nobody_forever() {
    let (took, whole) = leaves_first(25_000);
    assert!(!whole);
    assert!(took >= Duration::from_secs(9), "{took:?}");
    assert!(took < Duration::from_secs(18), "{took:?}");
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

/// A supervisor whose error log is a file, and the host's connection to it.
struct Logged {
    host: UnixStream,
    log: PathBuf,
    dir: TempDir,
}

impl Drop for Logged {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.log);
    }
}

const RECORD: &str = "[iso4-pool] crash-record ";

impl Logged {
    fn new() -> Self {
        Self::with(Path::new(BINARY))
    }

    fn with(binary: &Path) -> Self {
        let dir = TempDir::new();
        let log = dir.0.with_extension("log");
        let host = Self::start(&dir.0, &log, binary);
        Self { host, log, dir }
    }

    fn start(dir: &Path, log: &Path, binary: &Path) -> UnixStream {
        let file = File::options().create(true).append(true).open(log).unwrap();
        let lines = start_logging(&program(), dir, binary, file.into());
        assert_eq!(lines, [VERSION, "ready"]);
        join(dir)
    }

    /// The process that serves now, and a Node connection to it.
    fn serving(&mut self) -> (u32, Node) {
        let (_, pid, socket) = ready(&mut self.host);
        (pid, Node::new(&self.dir.0.join(socket)))
    }

    /// Calls `wait` of this program and returns its version once the turn is over
    /// and the run waits for the host, which never answers.
    fn park(&self, node: &mut Node, id: &str) -> [u8; 16] {
        let hash = node.call(id, "wait");
        let parked = Load {
            running: 1,
            on_cpu: 0,
        };
        wait_until("its turn goes on", || {
            let now = self.activity();
            let mut programs = now.programs.iter();
            let own = programs.find(|p| p.id.as_deref() == Some(id) && p.hash == hash);
            now.unavailable == 0 && now.more.is_none() && own.is_some_and(|p| p.load == parked)
        });
        hash
    }

    /// The table of the process that serves now, as the supervisor has it open.
    fn activity(&self) -> Snapshot {
        let open = std::fs::read_dir(format!("/proc/{}/fd", pid_of(&self.host))).unwrap();
        let mut open = open.map(|entry| entry.unwrap().path());
        let is_table = |path: &PathBuf| {
            std::fs::read_link(path)
                .is_ok_and(|to| to.to_string_lossy().starts_with("/memfd:iso4-activity"))
        };
        let table = File::open(open.find(is_table).unwrap()).unwrap();
        let mut bytes = vec![0; BYTES];
        table.read_exact_at(&mut bytes, 0).unwrap();
        Snapshot::read(&bytes).unwrap()
    }

    fn records(&self) -> Vec<String> {
        let log = std::fs::read_to_string(&self.log).unwrap();
        let records = log.lines().filter_map(|line| line.strip_prefix(RECORD));
        records.map(str::to_string).collect()
    }

    /// The record of the process that ends now: the only one, also once the next
    /// process is there.
    fn record(&mut self) -> String {
        let gone = next(&mut self.host).unwrap();
        assert!(matches!(gone, Message::Gone { .. }), "{gone:?}");
        loop {
            match next(&mut self.host).unwrap() {
                Message::Ready { .. } => break,
                // The memory of the one that is gone can take a moment to be free.
                Message::Gone { no_memory, .. } | Message::Unavailable { no_memory, .. } => {
                    assert!(no_memory);
                }
            }
        }
        wait_until("no record came", || !self.records().is_empty());
        let mut records = self.records();
        assert_eq!(records.len(), 1, "{records:?}");
        records.remove(0)
    }
}

/// A Node connection to a sandbox process.
struct Node {
    stream: UnixStream,
    next_run: u32,
}

fn text(out: &mut Vec<u8>, value: &str) {
    out.extend((value.len() as u32).to_be_bytes());
    out.extend(value.as_bytes());
}

fn entry(program: &str, version: [u8; 16], on_cpu: u32) -> String {
    let version: String = version.iter().map(|b| format!("{b:02x}")).collect();
    format!("{{\"program\":{program},\"version\":\"{version}\",\"running\":1,\"onCpu\":{on_cpu}}}")
}

/// Both call the host first, which shows that their code runs. Then `spin` never
/// gives its core thread back, and `wait` does until an answer comes.
const PROGRAM: &str = "export function spin() { hold(); for (;;); }
export const wait = () => hold()";

/// The one host function of [`PROGRAM`] in a list of globals.
fn hold() -> Vec<u8> {
    let mut globals = 1u32.to_be_bytes().to_vec();
    // A bridge.
    globals.push(0);
    text(&mut globals, "hold");
    // Enumerable.
    globals.push(1);
    globals
}

/// Limits of a minute, without a heap cap.
fn long_limits() -> Vec<u8> {
    let mut limits = vec![0, 0];
    for limit_ms in [60_000u32, 120_000] {
        limits.push(1);
        limits.extend(limit_ms.to_be_bytes());
    }
    limits.extend([0; 6]);
    limits
}

impl Node {
    fn new(socket: &Path) -> Self {
        let mut stream = UnixStream::connect(socket).unwrap();
        stream.set_read_timeout(Some(common::TIMEOUT)).unwrap();
        let auth = wire::encode_authenticate_payload(&wire::AuthenticatePayload {
            version: VERSION.to_string(),
            role: wire::PeerRole::Node,
            incarnation: None,
            // A null in V8's format 15.
            probe: vec![0xFF, 0x0F, 0x30],
            descriptor_token: vec![1; 16],
            member: Some(iso4_types::MemberId([1; 16])),
            pinned: false,
        });
        wire::write_ts_to_rust_frame(&mut stream, ToChild::Authenticate, &auth).unwrap();
        let hello = wire::read_rust_to_ts_frame(&mut stream).unwrap();
        let hello = wire::parse_hello_payload(&hello.payload).unwrap();
        assert_eq!(hello.status, wire::HelloStatus::Ok, "{}", hello.message);
        Self {
            stream,
            next_run: 0,
        }
    }

    /// Prepares this code as `id` and returns its version.
    fn prepare(&mut self, id: &str, source: &str) -> [u8; 16] {
        let mut code = Vec::new();
        text(&mut code, source);
        code.push(0);
        // No imports.
        let shape = [hold(), vec![0; 4]].concat();
        let hash = wire::prefix_hash(&code, &shape);
        let mut p = 1u32.to_be_bytes().to_vec();
        p.extend(hash);
        text(&mut p, id);
        // No key, then the code, the default heap lines and the shape.
        p.push(0);
        p.extend(code);
        p.extend([0; 2]);
        p.extend(shape);
        wire::write_ts_to_rust_frame(&mut self.stream, ToChild::Precompile, &p).unwrap();
        let answer = wire::read_rust_to_ts_frame(&mut self.stream).unwrap();
        assert_eq!(answer.message_type, FromChild::PrecompileResult);
        hash
    }

    /// Prepares [`PROGRAM`] as `id`, calls this export and returns the version once
    /// its code has called the host.
    fn call(&mut self, id: &str, export: &str) -> [u8; 16] {
        let hash = self.prepare(id, PROGRAM);
        let mut p = self.new_run();
        text(&mut p, id);
        p.extend(hash);
        p.extend(&long_limits()[2..]);
        // No imports.
        p.extend([hold(), vec![0; 4]].concat());
        text(&mut p, export);
        // An empty array in V8's format 15.
        let args = [0xFF, 0x0F, b'A', 0, b'$', 0, 0];
        p.extend((args.len() as u32).to_be_bytes());
        p.extend(args);
        wire::write_ts_to_rust_frame(&mut self.stream, ToChild::PrefixRun, &p).unwrap();
        self.expect(FromChild::Started);
        let called = self.expect(FromChild::BridgeCall);
        // The run, a call id, a global, and its name.
        let mut name = vec![0; 2];
        text(&mut name, "hold");
        assert_eq!(called[..4], self.next_run.to_be_bytes());
        assert_eq!(called[8..][..name.len()], name);
        hash
    }

    /// Sends a one-off that ends the process, and returns its version. `limits` as
    /// they are on the wire.
    fn run(&mut self, code: &str, limits: &[u8]) -> [u8; 16] {
        let mut p = self.new_run();
        p.push(0);
        text(&mut p, code);
        p.push(0);
        p.extend(limits);
        // No globals, imports or call.
        p.extend([0; 9]);
        wire::write_ts_to_rust_frame(&mut self.stream, ToChild::Run, &p).unwrap();
        wire::prefix_hash(code.as_bytes(), &[])
    }

    fn new_run(&mut self) -> Vec<u8> {
        self.next_run += 1;
        self.next_run.to_be_bytes().to_vec()
    }

    /// The payload of the next frame, which is of this type.
    fn expect(&mut self, kind: FromChild) -> Vec<u8> {
        let frame = wire::read_rust_to_ts_frame(&mut self.stream).unwrap();
        let text = String::from_utf8_lossy(&frame.payload);
        assert_eq!(frame.message_type, kind, "{text}");
        frame.payload
    }
}

/// Kills a process by this signal while one program has a core and another waits.
fn assert_killed(sent: i32, reported: i32, claimed: &str) {
    assert_killed_in(&mut Logged::new(), sent, reported, claimed);
}

fn assert_killed_in(logged: &mut Logged, sent: i32, reported: i32, claimed: &str) {
    let (pid, mut node) = logged.serving();
    let waiting = logged.park(&mut node, "waiting");
    let spinning = node.call("spinning", "spin");
    signal(pid, sent);
    let record = logged.record();
    let end = format!(
        "\"child\":\"1.1\",\"reason\":\"signal\",\"exitCode\":null,\"signal\":{reported},\
         \"claimedCause\":{claimed},\"culprit\":\"unknown\",\"activity\":{{\"programs\":[{},{}],\
         \"more\":{{\"programs\":0,\"running\":0,\"onCpu\":0}},\"unavailable\":0}}}}",
        entry("\"spinning\"", spinning, 1),
        entry("\"waiting\"", waiting, 0),
    );
    assert!(record.ends_with(&end), "{record}\n{end}");
}

/// Makes one harmless system call that the process may not make, on SIGUSR1.
const DENIED_CALL: &str = r#"
#include <signal.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>
static void on_usr1(int signal) { syscall(SYS_getppid); }
__attribute__((constructor)) static void install(void) {
  struct sigaction action;
  memset(&action, 0, sizeof action);
  action.sa_handler = on_usr1;
  sigaction(SIGUSR1, &action, 0);
}
"#;

/// The real program with [`DENIED_CALL`] loaded: a script, since the supervisor
/// passes no `LD_PRELOAD` on.
fn with_denied_call(dir: &Path) -> PathBuf {
    let (source, library) = (dir.join("denied.c"), dir.join("denied.so"));
    std::fs::write(&source, DENIED_CALL).unwrap();
    // Rust links with it too. Bound at load, so the handler resolves nothing.
    let built = Command::new("cc")
        .args(["-shared", "-fPIC", "-Wl,-z,now", "-o"])
        .args([&library, &source])
        .output()
        .unwrap();
    assert!(built.status.success(), "{built:?}");
    let script = dir.join("iso4-v8");
    let lines = format!(
        "#!/bin/sh\nexport LD_PRELOAD='{}'\nexec '{BINARY}' \"$@\"\n",
        library.display()
    );
    std::fs::write(&script, lines).unwrap();
    std::fs::set_permissions(&script, PermissionsExt::from_mode(0o700)).unwrap();
    script
}

#[test]
fn a_crash_leaves_one_record_that_names_what_ran() {
    assert_killed(libc::SIGSEGV, libc::SIGSEGV, "\"SIGSEGV\"");
}

/// Trapped by the process's own filter, unlike a SIGSYS from outside.
#[test]
fn a_blocked_system_call_leaves_one_record() {
    let files = TempDir::new();
    let mut logged = Logged::with(&with_denied_call(&files.0));
    assert_killed_in(&mut logged, libc::SIGUSR1, libc::SIGABRT, "\"seccomp\"");
    let log = std::fs::read_to_string(&logged.log).unwrap();
    let call = format!("fatal cause=seccomp syscall={} ", libc::SYS_getppid);
    assert!(log.contains(&call), "{log}");
}

#[test]
fn a_kill_from_outside_leaves_one_record() {
    assert_killed(libc::SIGKILL, libc::SIGKILL, "null");
}

#[test]
fn out_of_memory_leaves_one_record_with_the_version_of_the_one_off() {
    let mut logged = Logged::new();
    let (_, mut node) = logged.serving();
    let waiting = logged.park(&mut node, "waiting");
    // DESIGN.md 4.1 measures this one as still aborting the child.
    let mut limits = vec![0, 1];
    limits.extend(128u32.to_be_bytes());
    limits.extend([0; 8]);
    let version = node.run("new Array(50 * 1024 * 1024).fill(0)", &limits);
    let record = logged.record();
    let death = "\"signal\":5,\"claimedCause\":\"oom-heap\",\"culprit\":\"unknown\"";
    assert!(record.contains(death), "{record}");
    let programs = [entry("null", version, 1), entry("\"waiting\"", waiting, 0)];
    assert!(record.contains(&programs.join(",")), "{record}");
}

#[test]
fn a_hang_kill_has_its_own_reason_and_no_culprit() {
    let mut logged = Logged::new();
    let (_, mut node) = logged.serving();
    // One native call V8 cannot interrupt.
    let code = "const n = 2 ** 20;
        export default 'a'.repeat(n).indexOf('a'.repeat(200) + 'b' + 'a'.repeat(n / 2));";
    let mut limits = vec![0, 0, 0, 1];
    limits.extend(500u32.to_be_bytes());
    limits.extend([0; 6]);
    let version = node.run(code, &limits);
    let record = logged.record();
    let death = "\"reason\":\"hang-turn\",\"exitCode\":null,\"signal\":null,\
        \"claimedCause\":\"SIGABRT\",\"culprit\":\"unknown\"";
    assert!(record.contains(death), "{record}");
    assert!(record.contains(&entry("null", version, 1)), "{record}");
}

#[test]
fn a_process_that_answers_no_more_is_killed_with_a_record() {
    let mut logged = Logged::new();
    let (pid, mut node) = logged.serving();
    let waiting = logged.park(&mut node, "waiting");
    signal(pid, libc::SIGSTOP);
    let record = logged.record();
    let death = "\"reason\":\"hang-silent\",\"exitCode\":null,\"signal\":null,\
        \"claimedCause\":null,\"culprit\":\"unknown\"";
    assert!(record.contains(death), "{record}");
    assert!(
        record.contains(&entry("\"waiting\"", waiting, 0)),
        "{record}"
    );
}

#[test]
fn a_kill_for_the_container_has_its_own_reason_and_no_culprit() {
    let name = "a_kill_for_the_container_has_its_own_reason_and_no_culprit";
    if limited::under_memory_limit(name, 600 << 20).is_none() {
        return;
    }
    let mut logged = Logged::new();
    let (_, mut node) = logged.serving();
    // 4 MB at a time, so that the supervisor sees it coming; no cap of its own.
    let code = "const held = [];
        for (;;) {
          held.push(new Uint8Array(4 << 20).fill(1));
          await new Promise((done) => setTimeout(done, 20));
        }";
    let mut limits = vec![1, 0, 0, 0, 0, 0];
    limits.extend(&long_limits()[2..]);
    let version = node.run(code, &limits);
    let record = logged.record();
    let death = "\"reason\":\"container-full\",\"exitCode\":null,\"signal\":null,\
        \"claimedCause\":null,\"culprit\":\"unknown\"";
    assert!(record.contains(death), "{record}");
    let known = [0, 1].map(|on_cpu| record.contains(&entry("null", version, on_cpu)));
    assert!(known.contains(&true), "{record}");
}

#[test]
fn several_programs_and_forged_text_leave_the_culprit_unknown() {
    let mut logged = Logged::new();
    let (pid, mut node) = logged.serving();
    let fake = "x\"}]}}\n[iso4-pool] crash-record {\"culprit\":true,\"program\":\"other\"}";
    let hostile = logged.park(&mut node, fake);
    let other = logged.park(&mut node, "other");
    // What code that broke out could write.
    let line = format!("[iso4-v8] fatal cause=oom-heap phase=warm prefix=\"other\"\n{fake}\n");
    std::fs::write(logged.dir.0.join("1.1/crash"), line).unwrap();
    signal(pid, libc::SIGKILL);
    let record = logged.record();
    assert!(
        record.contains("\"signal\":9,\"claimedCause\":\"oom-heap\""),
        "{record}"
    );
    assert!(record.contains("\"culprit\":\"unknown\""), "{record}");
    let escaped = "\"x\\\"}]}}\\u000a[iso4-pool] crash-record \
        {\\\"culprit\\\":true,\\\"program\\\":\\\"other\\\"}\"";
    let programs = [entry("\"other\"", other, 0), entry(escaped, hostile, 0)];
    assert!(record.contains(&programs.join(",")), "{record}");
}

#[test]
fn a_process_taken_over_dies_with_its_programs_unavailable() {
    let mut logged = Logged::new();
    let (pid, mut node) = logged.serving();
    logged.park(&mut node, "waiting");
    signal(pid_of(&logged.host), libc::SIGKILL);
    read_to_end(logged.host.try_clone().unwrap());
    logged.host = Logged::start(&logged.dir.0, &logged.log, Path::new(BINARY));
    assert_eq!(ready(&mut logged.host).1, pid);
    signal(pid, libc::SIGKILL);
    let record = logged.record();
    let death = "\"reason\":\"unknown\",\"exitCode\":null,\"signal\":null,\
        \"claimedCause\":null,\"culprit\":\"unknown\",\"activity\":null}";
    assert!(record.ends_with(death), "{record}");
}

#[test]
fn an_end_the_host_wants_leaves_no_record() {
    let mut logged = Logged::new();
    let (pid, mut node) = logged.serving();
    node.call("spinning", "spin");
    logged.host.shutdown(Shutdown::Write).unwrap();
    read_to_end(logged.host.try_clone().unwrap());
    wait_until("the process goes on", || is_gone(pid));
    let log = std::fs::read_to_string(&logged.log).unwrap();
    assert!(!log.contains("crash-record"), "{log}");
}

/// Without `settings` nobody knows whether the process is locked, so the next
/// supervisor ends it. That is no crash, and the next crash is the first one.
#[test]
fn a_process_replaced_for_its_lost_settings_is_no_crash() {
    let mut logged = Logged::new();
    let (old, _node) = logged.serving();
    signal(pid_of(&logged.host), libc::SIGKILL);
    read_to_end(logged.host.try_clone().unwrap());
    std::fs::remove_file(logged.dir.0.join("settings")).unwrap();
    logged.host = Logged::start(&logged.dir.0, &logged.log, Path::new(BINARY));
    assert!(is_gone(old));
    let (id, pid, _) = ready(&mut logged.host);
    assert_eq!(id, 3 << 32 | 1);
    let log = || std::fs::read_to_string(&logged.log).unwrap();
    wait_until("its end is not logged", || {
        log().contains("child 1.1 is gone: stopped;")
    });
    assert!(!log().contains("crash-record"), "{}", log());

    signal(pid, libc::SIGKILL);
    let gone = next(&mut logged.host).unwrap();
    assert!(
        matches!(gone, Message::Gone { id: gone, retry_ms: 0, .. } if gone == id),
        "{gone:?}"
    );
    wait_until("no record came", || !logged.records().is_empty());
    let records = logged.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(records[0].contains("\"child\":\"3.1\""), "{records:?}");
}

/// Written without a disk or a system call, also while memory is short.
#[test]
fn both_processes_hold_the_table_in_memory_and_the_child_has_no_descriptor_of_it() {
    let dir = TempDir::new();
    let mut host = started(&dir.0);
    let (_, pid, _) = ready(&mut host);
    for pid in [pid, pid_of(&host)] {
        let maps = std::fs::read_to_string(format!("/proc/{pid}/smaps")).unwrap();
        let (_, table) = maps.split_once("/memfd:iso4-activity").unwrap();
        let flags = table.lines().find(|line| line.starts_with("VmFlags:"));
        let is_locked = flags.unwrap().split(' ').any(|flag| flag == "lo");
        assert!(is_locked, "{flags:?}");
        for (field, size) in [("Size:", " 64 kB"), ("Rss:", " 64 kB"), ("Swap:", " 0 kB")] {
            let line = table.lines().find(|line| line.starts_with(field));
            assert!(line.unwrap().ends_with(size), "{line:?}");
        }
    }
    for entry in std::fs::read_dir(format!("/proc/{pid}/fd")).unwrap() {
        if let Ok(to) = std::fs::read_link(entry.unwrap().path()) {
            assert!(
                !to.to_string_lossy().contains("memfd:iso4-activity"),
                "{to:?}"
            );
        }
    }
}
