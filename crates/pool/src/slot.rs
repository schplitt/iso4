//! One child, kept running: spawn, supervisor handshake, exit, respawn.

use std::convert::Infallible;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use iso4_types::DESCRIPTOR_TOKEN_LEN;
use iso4_wire::frame;

use crate::layout::{ChildId, Incarnation, Layout};

const BACKOFF_FIRST: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// A child ready for this long starts the backoff over.
const QUIET_PERIOD: Duration = Duration::from_secs(10 * 60);
/// From the spawn to the child's `Hello`.
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(10);
/// A dying child closes its connection shortly before it can be reaped.
const EXIT_GRACE: Duration = Duration::from_secs(2);
/// The bound of the child's own crash line (`crates/server/src/crash.rs`).
const CRASH_MAX_BYTES: u64 = 1024;
const CONNECT_POLL: Duration = Duration::from_millis(5);
/// The longest a read goes on before stop and exit are looked at.
const READ_POLL: Duration = Duration::from_millis(50);

/// The host variables a child gets, `CHILD_ENV` in `iso4-sandbox/src/index.ts`:
/// change both.
fn is_child_env(name: &str) -> bool {
    matches!(name, "TZ" | "LANG" | "RUST_BACKTRACE")
        || name.starts_with("LC_")
        || name.starts_with("ISO4_")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildEvent {
    /// The handshake is done; the child serves on [`Layout::socket`]. `pid` is
    /// for logs: once the child is reaped it may name another process.
    Ready { id: ChildId, pid: u32 },
    /// The process is reaped and its directory removed (a failed removal is
    /// logged). Also sent for a child that never was ready.
    Gone(ChildGone),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildGone {
    pub id: ChildId,
    pub cause: GoneCause,
    pub culprit: Culprit,
    pub crash: CrashFile,
    /// The wait before the next child starts; `None` after a stop.
    pub retry_in: Option<Duration>,
}

/// What a dead child left in its crash file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrashFile {
    /// Its first bytes, unparsed. Code that escaped the sandbox can write
    /// anything here: never decide from it, escape it before showing it.
    Untrusted(Vec<u8>),
    Empty,
    /// Never created, or not readable.
    Missing,
}

/// Whether a run is to blame for a child's end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Culprit {
    /// Nothing produces this yet: no code decides which run caused a death.
    True,
    False,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoneCause {
    /// The process never started.
    Spawn(String),
    /// The process ended by itself or by a signal from elsewhere.
    Exited(ExitStatus),
    /// Something else in this process reaped it, so its status is unknown.
    ReapedElsewhere,
    /// No valid `Hello` in time; killed. The text may be the child's own:
    /// escape it before showing it.
    Handshake(String),
    /// The connection closed after `Ready` but the process stayed; killed.
    ConnectionLost,
    /// The slot was dropped; killed.
    Stopped,
}

impl fmt::Display for GoneCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "cannot start: {e}"),
            Self::Exited(status) => write!(f, "{status}"),
            Self::ReapedElsewhere => f.write_str("reaped elsewhere, exit status unknown"),
            // Quoted: the text may come from the child.
            Self::Handshake(e) => write!(f, "handshake failed: {e:?}"),
            Self::ConnectionLost => f.write_str(
                "it closed its supervisor connection but kept running, \
                 so it was killed and its runs are lost",
            ),
            Self::Stopped => f.write_str("stopped"),
        }
    }
}

/// Keeps one child running until dropped. This process must not ignore SIGCHLD
/// or wait for children it did not start. The drop kills the child, reaps it
/// and removes its directory before it returns; dropping only the receiver of
/// the events stops nothing.
#[derive(Debug)]
pub struct ChildSlot {
    /// Dropped to stop the thread.
    stop: Option<Sender<Infallible>>,
    thread: Option<JoinHandle<()>>,
}

impl ChildSlot {
    /// `binary` is the path of `iso4-v8`. Every child gets the next id of
    /// `incarnation`.
    pub fn start(
        layout: Layout,
        incarnation: Incarnation,
        binary: PathBuf,
        events: Sender<ChildEvent>,
    ) -> io::Result<Self> {
        // An incarnation too high for the wire would fail every spawn.
        let first = ChildId {
            incarnation: incarnation.number(),
            n: 1,
        };
        first.to_wire()?;
        let backoff = Backoff {
            next: BACKOFF_FIRST,
        };
        Self::start_with(
            layout,
            incarnation,
            binary,
            events,
            HANDSHAKE_DEADLINE,
            backoff,
        )
    }

    fn start_with(
        layout: Layout,
        incarnation: Incarnation,
        binary: PathBuf,
        events: Sender<ChildEvent>,
        handshake_deadline: Duration,
        backoff: Backoff,
    ) -> io::Result<Self> {
        let (stop, stopped) = std::sync::mpsc::channel();
        let keeper = Keeper {
            layout,
            incarnation,
            binary,
            events,
            handshake_deadline,
            backoff,
            stop: stopped,
        };
        let thread = std::thread::Builder::new()
            .name("iso4-child-slot".to_string())
            .spawn(move || keeper.run())?;
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

impl Drop for ChildSlot {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Debug)]
struct Backoff {
    next: Duration,
}

impl Backoff {
    /// The wait after a child that was ready for `ready_for`, if it ever was.
    fn wait_after(&mut self, ready_for: Option<Duration>) -> Duration {
        if ready_for.is_some_and(|d| d >= QUIET_PERIOD) {
            self.next = BACKOFF_FIRST;
        }
        let wait = self.next;
        self.next = (wait * 2).min(BACKOFF_MAX);
        wait
    }
}

/// A spawned child and its directory; the drop ends both.
struct Running {
    child: Child,
    /// Opened before the spawn: the child could put anything at the path.
    crash: File,
    /// Dropped after the child is reaped.
    _dir: ChildDir,
}

struct ChildDir(PathBuf);

impl Drop for ChildDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Running {
    /// Why the process is gone; `None` while it runs.
    fn over(&mut self) -> Option<GoneCause> {
        match self.child.try_wait() {
            Ok(status) => status.map(GoneCause::Exited),
            Err(_) => Some(GoneCause::ReapedElsewhere),
        }
    }

    fn kill(&mut self) {
        // Never after the child is reaped: the pid may be another process's.
        if self.over().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// Ends the child and removes its directory; returns its crash file.
    fn end(mut self) -> CrashFile {
        self.kill();
        let mut bytes = Vec::new();
        match (&self.crash).take(CRASH_MAX_BYTES).read_to_end(&mut bytes) {
            Ok(0) => CrashFile::Empty,
            Ok(_) => CrashFile::Untrusted(bytes),
            Err(_) => CrashFile::Missing,
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.kill();
    }
}

/// The slot's thread.
struct Keeper {
    layout: Layout,
    incarnation: Incarnation,
    binary: PathBuf,
    events: Sender<ChildEvent>,
    handshake_deadline: Duration,
    backoff: Backoff,
    stop: Receiver<Infallible>,
}

impl Keeper {
    fn run(mut self) {
        loop {
            let id = match self.incarnation.next_child() {
                Ok(id) => id,
                Err(e) => return log(format_args!("no further child: {e}")),
            };
            let (cause, ready_for, crash) = match self.spawn(id) {
                Ok(mut running) => {
                    let (cause, ready_for) = self.supervise(id, &mut running);
                    (cause, ready_for, running.end())
                }
                Err(e) => (GoneCause::Spawn(e.to_string()), None, CrashFile::Missing),
            };
            let retry_in = match cause {
                GoneCause::Stopped => None,
                _ => Some(self.backoff.wait_after(ready_for)),
            };
            // No call reaches a child before it is ready.
            let culprit = if ready_for.is_none() || cause == GoneCause::Stopped {
                Culprit::False
            } else {
                Culprit::Unknown
            };
            let left = match crash {
                CrashFile::Untrusted(_) => "it left a crash line",
                CrashFile::Empty => "its crash file is empty",
                CrashFile::Missing => "it has no crash file",
            };
            let line = match retry_in {
                Some(wait) => {
                    format!("child {id} is gone: {cause}; {left}; next start in {wait:?}")
                }
                None => format!("child {id} is gone: {cause}"),
            };
            let _ = self.events.send(ChildEvent::Gone(ChildGone {
                id,
                cause,
                culprit,
                crash,
                retry_in,
            }));
            // After the event: a stderr nobody reads can block.
            log(format_args!("{line}"));
            let dir = self.layout.child_dir(id);
            if dir.exists() {
                log(format_args!("cannot remove {}", dir.display()));
            }
            match retry_in {
                Some(wait) if !self.stopped_within(wait) => {}
                _ => return,
            }
        }
    }

    /// Returns why the child is over, and how long it was ready.
    fn supervise(&self, id: ChildId, running: &mut Running) -> (GoneCause, Option<Duration>) {
        let stream = match self.handshake(id, running) {
            Ok(stream) => stream,
            Err(cause) => return (cause, None),
        };
        let ready = Instant::now();
        let pid = running.child.id();
        let _ = self.events.send(ChildEvent::Ready { id, pid });
        // Read and dropped: a full socket would make the child close the connection.
        let mut frames = [0u8; 4096];
        loop {
            if let Err(cause) = self.read(&stream, running, &mut frames, None) {
                return (cause, Some(ready.elapsed()));
            }
        }
    }

    fn spawn(&self, id: ChildId) -> io::Result<Running> {
        let wire_id = id.to_wire()?;
        let dir = ChildDir(self.layout.create_child_dir(id)?);
        let crash = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(self.layout.crash(id))?;
        let child = Command::new(&self.binary)
            .arg("--socket")
            .arg(self.layout.socket(id))
            .arg("--id")
            .arg(wire_id.to_string())
            .env_clear()
            .envs(std::env::vars_os().filter(|(name, _)| name.to_str().is_some_and(is_child_env)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()?;
        Ok(Running {
            child,
            crash,
            _dir: dir,
        })
    }

    /// Connects once the child listens and authenticates as its supervisor.
    fn handshake(&self, id: ChildId, running: &mut Running) -> Result<UnixStream, GoneCause> {
        let failed = |e: io::Error| GoneCause::Handshake(e.to_string());
        let deadline = Instant::now() + self.handshake_deadline;
        let stream = self.connect(&self.layout.socket(id), running, deadline)?;
        stream.set_read_timeout(Some(READ_POLL)).map_err(failed)?;
        let mut descriptor_token = vec![0; DESCRIPTOR_TOKEN_LEN];
        File::open("/dev/urandom")
            .and_then(|mut random| random.read_exact(&mut descriptor_token))
            .map_err(failed)?;
        let auth = frame::encode_authenticate_payload(&frame::AuthenticatePayload {
            version: frame::VERSION.to_string(),
            role: frame::PeerRole::Supervisor,
            incarnation: Some(id.incarnation),
            // Not compared for a supervisor.
            probe: Vec::new(),
            descriptor_token,
        });
        let authenticate = frame::TsToRustMessageType::Authenticate;
        if frame::write_ts_to_rust_frame(&mut &stream, authenticate, &auth).is_err() {
            return Err(self.closed(running, Some(deadline)));
        }
        let mut reader = HandshakeReader {
            keeper: self,
            stream: &stream,
            running,
            deadline,
            cause: None,
        };
        let answer = match frame::read_frame_with_limit(&mut reader, frame::AUTH_MAX_FRAME_LENGTH) {
            Ok(answer) => answer,
            Err(e) => return Err(reader.cause.unwrap_or_else(|| failed(e))),
        };
        if answer.message_type != frame::RustToTsMessageType::Hello as u8 {
            return Err(GoneCause::Handshake(format!(
                "expected Hello, got message type {:#04x}",
                answer.message_type
            )));
        }
        let hello = frame::parse_hello_payload(&answer.payload).map_err(failed)?;
        if hello.status != frame::HelloStatus::Ok {
            return Err(GoneCause::Handshake(format!(
                "{:?}: {}",
                hello.status, hello.message
            )));
        }
        let expected = id.to_wire().map_err(failed)?;
        if hello.child.id != expected {
            return Err(GoneCause::Handshake(format!(
                "child {} answered for child {expected}",
                hello.child.id
            )));
        }
        Ok(stream)
    }

    fn connect(
        &self,
        socket: &Path,
        running: &mut Running,
        deadline: Instant,
    ) -> Result<UnixStream, GoneCause> {
        loop {
            if let Some(cause) = self.ended(running) {
                return Err(cause);
            }
            match UnixStream::connect(socket) {
                Ok(stream) => return Ok(stream),
                // Before the child's bind, and between its bind and listen.
                Err(e) if Instant::now() >= deadline => {
                    return Err(GoneCause::Handshake(format!("cannot connect: {e}")))
                }
                Err(_) => {
                    self.stopped_within(CONNECT_POLL);
                }
            }
        }
    }

    /// Reads at least one byte, or says why the child is over.
    fn read(
        &self,
        mut stream: &UnixStream,
        running: &mut Running,
        buf: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<usize, GoneCause> {
        use io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
        loop {
            if let Some(cause) = self.ended(running) {
                return Err(cause);
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(GoneCause::Handshake("no Hello in time".to_string()));
            }
            match stream.read(buf) {
                Err(e) if matches!(e.kind(), WouldBlock | TimedOut | Interrupted) => {}
                Ok(0) | Err(_) => return Err(self.closed(running, deadline)),
                Ok(n) => return Ok(n),
            }
        }
    }

    /// The cause once the connection is closed; `handshake` is the deadline of
    /// a handshake still running.
    fn closed(&self, running: &mut Running, handshake: Option<Instant>) -> GoneCause {
        let grace = Instant::now() + EXIT_GRACE;
        let deadline = handshake.map_or(grace, |d| d.min(grace));
        loop {
            // Before the deadline check, so the last wait is looked at too.
            if let Some(cause) = self.ended(running) {
                return cause;
            }
            if Instant::now() >= deadline {
                break;
            }
            self.stopped_within(CONNECT_POLL);
        }
        match handshake {
            Some(_) => GoneCause::Handshake("closed before Hello".to_string()),
            None => GoneCause::ConnectionLost,
        }
    }

    /// Set once the slot is stopped or the process gone.
    fn ended(&self, running: &mut Running) -> Option<GoneCause> {
        if let Err(TryRecvError::Disconnected) = self.stop.try_recv() {
            return Some(GoneCause::Stopped);
        }
        running.over()
    }

    /// Waits `wait`, or less if the slot is stopped meanwhile (true).
    fn stopped_within(&self, wait: Duration) -> bool {
        matches!(
            self.stop.recv_timeout(wait),
            Err(RecvTimeoutError::Disconnected)
        )
    }
}

/// [`Keeper::read`] as a `Read` for the frame codec; keeps the cause.
struct HandshakeReader<'a> {
    keeper: &'a Keeper,
    stream: &'a UnixStream,
    running: &'a mut Running,
    deadline: Instant,
    cause: Option<GoneCause>,
}

impl Read for HandshakeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.keeper
            .read(self.stream, self.running, buf, Some(self.deadline))
            .map_err(|cause| {
                let e = io::Error::other(cause.to_string());
                self.cause = Some(cause);
                e
            })
    }
}

/// `eprintln!` panics when the write fails.
fn log(line: fmt::Arguments<'_>) {
    let _ = io::stderr().write_all(format!("[iso4-pool] {line}\n").as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::tests::TempDir;
    use std::os::unix::net::UnixListener;
    use std::os::unix::process::ExitStatusExt as _;
    use std::sync::mpsc::channel;

    const TIMEOUT: Duration = Duration::from_secs(30);
    const HOUR: Duration = Duration::from_secs(3600);

    /// A slot over a script from `testdata/`, in a pool directory of its own.
    /// `slot` comes first: it stops before the directory goes.
    struct Pool {
        slot: ChildSlot,
        events: Receiver<ChildEvent>,
        layout: Layout,
        dir: TempDir,
    }

    fn pool(script: &str, handshake_deadline: Duration, first_wait: Duration) -> Pool {
        let dir = TempDir::new("slot");
        let layout = Layout::new(&dir.0);
        let (tx, events) = channel();
        let slot = ChildSlot::start_with(
            layout.clone(),
            layout.next_incarnation().unwrap(),
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("testdata")
                .join(script),
            tx,
            handshake_deadline,
            Backoff { next: first_wait },
        )
        .unwrap();
        Pool {
            slot,
            events,
            layout,
            dir,
        }
    }

    impl Pool {
        fn gone(&self) -> ChildGone {
            match self.events.recv_timeout(TIMEOUT).unwrap() {
                ChildEvent::Gone(gone) => gone,
                ready => panic!("expected Gone, got {ready:?}"),
            }
        }

        /// Listens in the child's place and takes its supervisor connection.
        fn accept(&self) -> (UnixStream, frame::AuthenticatePayload) {
            let socket = self.layout.socket(FIRST);
            let deadline = Instant::now() + TIMEOUT;
            let listener = loop {
                match UnixListener::bind(&socket) {
                    Ok(listener) => break listener,
                    Err(e) => assert!(Instant::now() < deadline, "bind: {e}"),
                }
                std::thread::sleep(CONNECT_POLL);
            };
            listener.set_nonblocking(true).unwrap();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) => assert!(Instant::now() < deadline, "accept: {e}"),
                }
                std::thread::sleep(CONNECT_POLL);
            };
            stream.set_nonblocking(false).unwrap();
            match stream.set_read_timeout(Some(TIMEOUT)) {
                // On macOS: the other end has closed already, so a read ends at once.
                Err(e) if e.kind() == io::ErrorKind::InvalidInput => {}
                set => set.unwrap(),
            }
            let auth = frame::read_ts_to_rust_frame(&mut stream).unwrap();
            assert_eq!(auth.message_type, frame::TsToRustMessageType::Authenticate);
            let auth = frame::parse_authenticate_payload(&auth.payload).unwrap();
            (stream, auth)
        }

        /// Stops the slot; returns what it still sent.
        fn stop(self) -> Vec<ChildEvent> {
            drop(self.slot);
            let left: Vec<String> = std::fs::read_dir(&self.dir.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|name| !name.starts_with("incarnation"))
                .collect();
            assert!(left.is_empty(), "left in the pool directory: {left:?}");
            self.events.iter().collect()
        }
    }

    const FIRST: ChildId = ChildId {
        incarnation: 1,
        n: 1,
    };

    fn say_hello(stream: &mut UnixStream, status: frame::HelloStatus, id: u64, message: &str) {
        let facts = frame::ChildFacts {
            id,
            kind: frame::ChildKind::None,
            key: None,
        };
        let hello = frame::encode_hello_payload(status, &facts, &[], message);
        frame::write_rust_to_ts_frame(stream, frame::RustToTsMessageType::Hello, &hello).unwrap();
    }

    #[test]
    fn the_wait_doubles_to_its_cap_and_starts_over_after_a_quiet_period() {
        let mut backoff = Backoff {
            next: BACKOFF_FIRST,
        };
        let waits: Vec<u128> = (0..10)
            .map(|_| backoff.wait_after(None).as_millis())
            .collect();
        assert_eq!(
            waits,
            [250, 500, 1000, 2000, 4000, 8000, 16000, 30000, 30000, 30000]
        );
        let short = QUIET_PERIOD - Duration::from_millis(1);
        assert_eq!(backoff.wait_after(Some(short)), BACKOFF_MAX);
        assert_eq!(backoff.wait_after(Some(QUIET_PERIOD)), BACKOFF_FIRST);
        assert_eq!(backoff.wait_after(None), BACKOFF_FIRST * 2);
    }

    #[test]
    fn a_child_gets_only_the_listed_variables() {
        for name in ["TZ", "LANG", "RUST_BACKTRACE", "LC_ALL", "ISO4_V8_TRACE"] {
            assert!(is_child_env(name), "{name}");
        }
        for name in ["PATH", "HOME", "LANGUAGE", "MALLOC_ARENA_MAX", "LD_PRELOAD"] {
            assert!(!is_child_env(name), "{name}");
        }
    }

    #[test]
    fn a_child_that_exits_before_the_handshake_is_started_again_with_backoff() {
        let pool = pool("exits.sh", HOUR, BACKOFF_FIRST);
        for (n, wait) in [(1, 250), (2, 500), (3, 1000)] {
            let gone = pool.gone();
            assert_eq!(
                gone,
                ChildGone {
                    id: ChildId { incarnation: 1, n },
                    cause: GoneCause::Exited(ExitStatus::from_raw(3 << 8)),
                    culprit: Culprit::False,
                    crash: CrashFile::Empty,
                    retry_in: Some(Duration::from_millis(wait)),
                }
            );
            assert!(!pool.layout.child_dir(gone.id).exists());
        }
        pool.stop();
    }

    #[test]
    fn the_start_of_the_crash_file_comes_with_the_event() {
        let pool = pool("crashes.sh", HOUR, HOUR);
        let CrashFile::Untrusted(crash) = pool.gone().crash else {
            panic!("no crash text");
        };
        assert!(crash.starts_with(b"fatal cause=test\n\xffxxx"), "{crash:?}");
        assert_eq!(crash.len() as u64, CRASH_MAX_BYTES);
        pool.stop();
    }

    #[test]
    fn a_child_that_cannot_be_spawned_is_retried() {
        let pool = pool("missing.sh", HOUR, Duration::from_millis(1));
        for n in 1..=2 {
            let gone = pool.gone();
            assert_eq!(gone.id.n, n);
            assert!(matches!(gone.cause, GoneCause::Spawn(_)), "{gone:?}");
        }
        pool.stop();
    }

    #[test]
    fn a_child_that_never_listens_is_killed_at_the_deadline() {
        let pool = pool("sleeps.sh", Duration::from_millis(100), HOUR);
        let gone = pool.gone();
        assert!(matches!(gone.cause, GoneCause::Handshake(_)), "{gone:?}");
        assert_eq!(gone.culprit, Culprit::False);
        assert_eq!(pool.stop(), []);
    }

    #[test]
    fn a_child_that_never_answers_is_killed_at_the_deadline() {
        let pool = pool("sleeps.sh", Duration::from_secs(3), HOUR);
        let (_silent, auth) = pool.accept();
        assert_eq!(auth.role, frame::PeerRole::Supervisor);
        assert_eq!(auth.incarnation, Some(1));
        assert_eq!(
            pool.gone().cause,
            GoneCause::Handshake("no Hello in time".to_string())
        );
        pool.stop();
    }

    #[test]
    fn a_refusal_or_a_hello_for_another_child_ends_the_handshake() {
        let id = FIRST.to_wire().unwrap();
        for (status, id) in [
            (frame::HelloStatus::VersionMismatch, id),
            (frame::HelloStatus::V8FormatMismatch, id),
            (frame::HelloStatus::StaleIncarnation, id),
            (frame::HelloStatus::Ok, id + 1),
        ] {
            let pool = pool("sleeps.sh", HOUR, HOUR);
            let (mut stream, _) = pool.accept();
            say_hello(&mut stream, status, id, "refused");
            let gone = pool.gone();
            assert!(matches!(gone.cause, GoneCause::Handshake(_)), "{gone:?}");
            pool.stop();
        }
    }

    /// A `sleeps.sh` child made ready by the test, and its connection.
    fn ready_pool() -> (Pool, UnixStream) {
        let pool = pool("sleeps.sh", HOUR, HOUR);
        let (mut stream, _) = pool.accept();
        let id = FIRST.to_wire().unwrap();
        say_hello(&mut stream, frame::HelloStatus::Ok, id, "");
        let ready = pool.events.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(ready, ChildEvent::Ready { id: FIRST, .. }));
        (pool, stream)
    }

    #[test]
    fn a_child_that_closes_its_connection_but_stays_is_killed() {
        let (pool, stream) = ready_pool();
        drop(stream);
        let gone = pool.gone();
        assert_eq!(gone.cause, GoneCause::ConnectionLost);
        assert_eq!(gone.culprit, Culprit::Unknown);
        pool.stop();
    }

    #[test]
    fn a_child_that_closes_its_connection_before_hello_failed_the_handshake() {
        let pool = pool("sleeps.sh", HOUR, HOUR);
        drop(pool.accept());
        let gone = pool.gone();
        let closed = GoneCause::Handshake("closed before Hello".to_string());
        assert_eq!((gone.cause, gone.culprit), (closed, Culprit::False));
        pool.stop();
    }

    #[test]
    fn a_ready_child_never_waits_for_its_frames_to_be_read() {
        let (pool, mut stream) = ready_pool();
        stream.set_write_timeout(Some(TIMEOUT)).unwrap();
        // Far more than a socket buffers.
        stream.write_all(&vec![0; 16 << 20]).unwrap();
        pool.stop();
    }

    #[test]
    fn a_child_reaped_elsewhere_is_over() {
        let dir = TempDir::new("reaped");
        let mut running = Running {
            child: Command::new("true").spawn().unwrap(),
            crash: File::create(dir.0.join("crash")).unwrap(),
            _dir: ChildDir(dir.0.join("child")),
        };
        let pid = i32::try_from(running.child.id()).unwrap();
        // SAFETY: a null status pointer is allowed.
        assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);
        assert_eq!(running.over(), Some(GoneCause::ReapedElsewhere));
    }

    #[test]
    fn an_exit_soon_after_the_connection_closed_is_reported_as_the_exit() {
        let (pool, stream) = ready_pool();
        drop(stream);
        // The script exits with 4 once this file is there.
        std::fs::write(pool.layout.child_dir(FIRST).join("exit"), "").unwrap();
        let exited = GoneCause::Exited(ExitStatus::from_raw(4 << 8));
        assert_eq!(pool.gone().cause, exited);
        pool.stop();
    }

    #[test]
    fn a_stop_of_a_ready_child_is_reported_as_a_stop() {
        let (pool, _stream) = ready_pool();
        let events = pool.stop();
        assert!(
            matches!(&events[..], [ChildEvent::Gone(gone)] if gone.cause == GoneCause::Stopped),
            "{events:?}"
        );
    }

    #[test]
    fn a_stop_during_the_handshake_does_not_wait_for_its_deadline() {
        let pool = pool("sleeps.sh", HOUR, HOUR);
        let (_silent, _) = pool.accept();
        let stopped = ChildGone {
            id: FIRST,
            cause: GoneCause::Stopped,
            culprit: Culprit::False,
            crash: CrashFile::Empty,
            retry_in: None,
        };
        assert_eq!(pool.stop(), [ChildEvent::Gone(stopped)]);
    }

    #[test]
    fn an_incarnation_too_high_for_the_wire_is_refused_at_the_start() {
        let dir = TempDir::new("high");
        std::fs::write(dir.0.join("incarnation"), format!("{}\n", u32::MAX)).unwrap();
        let layout = Layout::new(&dir.0);
        let incarnation = layout.next_incarnation().unwrap();
        let (tx, _events) = channel();
        assert!(ChildSlot::start(layout, incarnation, PathBuf::new(), tx).is_err());
    }

    #[test]
    fn a_stop_during_the_backoff_starts_no_further_child() {
        let pool = pool("exits.sh", HOUR, HOUR);
        assert_eq!(pool.gone().retry_in, Some(HOUR));
        assert_eq!(pool.stop(), []);
    }
}
