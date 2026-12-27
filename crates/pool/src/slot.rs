//! The child of one key on its thread: adoption or spawn, supervisor handshake,
//! idle end, exit.

use std::cell::Cell;
use std::convert::Infallible;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write as _};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use iso4_types::DESCRIPTOR_TOKEN_LEN;
use iso4_wire::frame;

use crate::hang::{Hang, HangDetector, PAUSE, TICK};
use crate::layout::{
    has_trace, is_absent, is_locked, open_file, read_process, remove_child_dir, ChildId,
};
use crate::log::{log, log_crash_record};
use crate::memory::Ender;
use crate::peer::{self, HostProcess, Noted, Peer};
use crate::pool::{PoolEvent, Shared};
use crate::record::{crash_record, Remains, Table};

/// The longest frame of a ready child: a `StatsPush` with thousands of turns.
const PUSH_MAX_LENGTH: u32 = 64 * 1024;
/// A dying child closes its connection shortly before it can be reaped, and
/// writes its crash line after SIGABRT. A drained one may stay this long.
const EXIT_GRACE: Duration = Duration::from_secs(2);
/// How long a killed process may take to disappear.
const KILL_WAIT: Duration = Duration::from_secs(5);
/// The bound of the child's own crash line (`crates/server/src/crash.rs`).
const CRASH_MAX_BYTES: u64 = 1024;
const CONNECT_POLL: Duration = Duration::from_millis(5);
/// How long a child may start isolates without another grant; one goes out
/// every [`TICK`] while the container's memory can be read.
pub(crate) const LEASE: Duration = Duration::from_secs(10);
/// The id of each `Drain`: the pool waits for one answer at a time.
const DRAIN_REQUEST: u32 = 1;
/// How long a key stays in its idle end without an answer to a `Drain`.
const DRAIN_WAIT: Duration = Duration::from_secs(10);
/// The longest a read goes on before stop and exit are looked at.
const READ_POLL: Duration = Duration::from_millis(50);
/// How often one look at a key, the handshake with a new child or the way back to
/// a ready one starts over because this process stood still: three tries.
const RESTARTS: u32 = 2;

/// The host variables a child gets, `CHILD_ENV` in `iso4-sandbox/src/supervisor.ts`:
/// change both.
fn is_child_env(name: &str) -> bool {
    matches!(name, "TZ" | "LANG" | "RUST_BACKTRACE")
        || name.starts_with("LC_")
        || name.starts_with("ISO4_")
}

/// `1` in a child's environment turns its OS sandbox off, as in
/// `crates/server/src/hardening.rs`.
pub const NO_OS_SANDBOX: &str = "ISO4_NO_OS_SANDBOX";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildEvent {
    /// The handshake is done and the memory ceiling in force; the child serves
    /// on [`Layout::socket`](crate::Layout::socket). `pid` is for logs: once
    /// the child is reaped it may name another process.
    Ready { id: ChildId, pid: u32 },
    /// Like `Ready`, for a child an earlier supervisor started, with the
    /// prefixes it holds.
    Adopted {
        id: ChildId,
        pid: u32,
        prefixes: Vec<frame::HeldPrefix>,
    },
    /// The child was idle, runs nothing and takes no new run. It exits once the
    /// host has closed its connections to it, and is killed after 2 s. A run
    /// refused around this event with `ERR_CAPACITY_CPU` never started: wake the
    /// key and send it again.
    Drained { id: ChildId },
    /// The process is reaped and its directory removed (a failed removal is
    /// logged). Also sent for a child that never was ready and for what an
    /// earlier supervisor left.
    Gone(ChildGone),
    /// Old processes of this key may still run, and at least one could not be
    /// ended; this child is the oldest of them. None is served and the key gets no
    /// other; a wake noted meanwhile is used up. Sent after each look
    /// that found it still there, not for each wake: those in between get
    /// [`WakeError::Blocked`](crate::WakeError::Blocked). Before any look it is
    /// sent only if the start of the pool got no thread for one.
    Blocked { id: ChildId },
    /// A supervisor with a higher incarnation owns the pool directory. This
    /// key's child, if any, is left to it.
    TakenOver,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildGone {
    pub id: ChildId,
    pub cause: GoneCause,
    pub culprit: Culprit,
    pub crash: CrashFile,
    /// After a failure, how long a wake must wait for the next child: zero after
    /// a first crash. `None` after a stop or an idle end, without memory for it,
    /// and for a child that was found at the start and not adopted.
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
    /// The process never started, or was killed at once because its `process`
    /// file could not be written.
    Spawn(String),
    /// The process never started because the system has no memory left for it.
    NoMemory(String),
    /// Never started: the container had no free memory left when its turn came, or
    /// none was known. No failure, so wake the key again.
    NoRoom,
    /// The process ended by itself or by a signal from elsewhere.
    Exited(ExitStatus),
    /// Its status is unknown: an earlier supervisor started it, or something
    /// else in this process reaped it.
    ReapedElsewhere,
    /// No valid `Hello` or first answer in time, also when a ready child was
    /// connected anew; killed. The text may be the child's own: escape it before
    /// showing it.
    Handshake(String),
    /// The program is of another version than this pool; killed. The text holds
    /// the version the child named: escape it before showing it.
    Version(String),
    /// The connection closed or broke after `Ready` but the process stayed;
    /// killed.
    ConnectionLost,
    /// It got stuck; ended with SIGABRT, then SIGKILL if it stayed.
    Hung(Hang),
    /// The container was about to run out of memory, and this child held the most
    /// of it; killed.
    ContainerFull {
        /// The container's use and limit.
        used_bytes: u64,
        limit_bytes: u64,
        /// The child's own resident memory.
        rss_bytes: u64,
    },
    /// It was idle and confirmed that nothing runs; it exited, or was killed
    /// because it was still there 2 s later.
    Idle,
    /// The pool was dropped; killed.
    Stopped,
    /// Found next to another one that could be adopted; killed.
    Surplus,
}

impl fmt::Display for GoneCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(e) | Self::NoMemory(e) => write!(f, "cannot start: {e}"),
            Self::NoRoom => f.write_str("the container has no free memory to start it"),
            Self::Exited(status) => write!(f, "{status}"),
            Self::ReapedElsewhere => f.write_str("reaped elsewhere, exit status unknown"),
            // Quoted: the text may come from the child.
            Self::Handshake(e) => write!(f, "handshake failed: {e:?}"),
            Self::Version(e) => write!(f, "another version: {e:?}"),
            Self::ConnectionLost => f.write_str(
                "its supervisor connection was lost but it kept running, \
                 so it was killed and its runs are lost",
            ),
            Self::Hung(Hang::Silent) => {
                f.write_str("it hung: no stats for 5 s, so it was ended and its runs are lost")
            }
            Self::Hung(Hang::Turn(t)) => write!(
                f,
                "it hung: a turn ran for {} ms with a limit of {} ms, \
                 so it was ended and its runs are lost",
                t.age_ms, t.wall_cap_ms
            ),
            Self::ContainerFull {
                used_bytes,
                limit_bytes,
                rss_bytes,
            } => write!(
                f,
                "the container was almost out of memory ({} of {} MiB used) and this child \
                 held the most, {} MiB, so it was killed and its runs are lost",
                used_bytes >> 20,
                limit_bytes >> 20,
                rss_bytes >> 20
            ),
            Self::Idle => f.write_str("ended after its idle time"),
            Self::Stopped => f.write_str("stopped"),
            Self::Surplus => f.write_str("surplus after a restart, killed"),
        }
    }
}

/// A child and its directory; the drop ends both, unless it was released.
struct Running {
    process: Process,
    /// Held from before the spawn or from the adoption: the child could put
    /// anything at the path later.
    crash: Option<File>,
    /// Its activity table; only the supervisor that started it has it.
    activity: Option<Table>,
    /// Set when this child, once ready, is to be killed for this cause.
    end: Arc<OnceLock<GoneCause>>,
    /// Dropped after the child is gone.
    dir: ChildDir,
}

enum Process {
    Own(Child),
    Adopted(Peer),
}

struct ChildDir {
    path: PathBuf,
    /// Leave it: the child may still run.
    keep: bool,
}

impl ChildDir {
    fn remove(&mut self) {
        if !self.keep {
            remove_child_dir(&self.path);
            self.keep = true;
        }
    }
}

impl Drop for ChildDir {
    fn drop(&mut self) {
        self.remove();
    }
}

impl Running {
    fn pid(&self) -> u32 {
        match &self.process {
            Process::Own(child) => child.id(),
            Process::Adopted(peer) => peer.pid(),
        }
    }

    /// Why the process is gone; `None` while it runs or may run.
    fn over(&mut self) -> Option<GoneCause> {
        match &mut self.process {
            Process::Own(child) => match child.try_wait() {
                Ok(status) => status.map(GoneCause::Exited),
                Err(_) => Some(GoneCause::ReapedElsewhere),
            },
            // Its first thread can end before the others, and only they hold the lock then.
            Process::Adopted(peer) => (peer.is_gone()
                && matches!(is_locked(&self.dir.path), Ok(false)))
            .then_some(GoneCause::ReapedElsewhere),
        }
    }

    /// `None` once it has ended and is this process's own.
    fn peer(&self) -> io::Result<Option<Peer>> {
        match &self.process {
            Process::Own(child) => Peer::of_child(child.id()),
            Process::Adopted(peer) => Ok(Some(peer.clone())),
        }
    }

    /// Whether both name one process; an ended child is none any more.
    fn is_same(&self, other: &Self) -> io::Result<bool> {
        let own = self.peer()?;
        Ok(own.is_some() && own == other.peer()?)
    }

    /// Leaves the process and its directory alone when this value is dropped.
    fn leave(&mut self) {
        self.dir.keep = true;
    }

    /// Asks the process to end with a crash line.
    fn abort(&mut self) {
        // As in `kill`: never after the child is reaped.
        if self.over().is_none() {
            match &self.process {
                Process::Own(child) => {
                    if let Ok(pid) = i32::try_from(child.id()) {
                        // SAFETY: plain syscall; the child is not reaped, so the pid is its own.
                        unsafe { libc::kill(pid, libc::SIGABRT) };
                    }
                }
                Process::Adopted(peer) => peer.signal(libc::SIGABRT),
            }
        }
    }

    /// Returns its own end, if that came before the kill; an error if the process
    /// is still there after `wait`. `look` is called meanwhile.
    fn kill(&mut self, wait: Duration, look: impl Fn()) -> Result<Option<GoneCause>, &'static str> {
        // Never after the child is reaped: the pid may be another process's.
        if let Some(end) = self.over() {
            return Ok(Some(end));
        }
        match &mut self.process {
            Process::Own(child) => {
                let _ = child.kill();
            }
            Process::Adopted(peer) => peer.signal(libc::SIGKILL),
        }
        // Not `wait`: a process stuck in the kernel outlives SIGKILL.
        let deadline = Instant::now() + wait;
        let end = loop {
            if let Some(end) = self.over() {
                break end;
            }
            if Instant::now() >= deadline {
                return Err("it did not end or its pid is not readable");
            }
            look();
            std::thread::sleep(CONNECT_POLL);
        };
        Ok(Some(end).filter(outran_the_kill))
    }
}

/// Whether an end seen after a SIGKILL shows that the process had failed before
/// it. A success does not count: it may have been asked to exit.
fn outran_the_kill(end: &GoneCause) -> bool {
    matches!(end, GoneCause::Exited(status)
        if !status.success() && status.signal() != Some(libc::SIGKILL))
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.dir.keep && self.kill(KILL_WAIT, || {}).is_err() {
            self.dir.keep = true;
        }
    }
}

/// The first bytes of a dead child's crash file.
fn read_crash(crash: Option<&File>) -> CrashFile {
    let mut bytes = Vec::new();
    match crash.map(|file| file.take(CRASH_MAX_BYTES).read_to_end(&mut bytes)) {
        Some(Ok(0)) => CrashFile::Empty,
        Some(Ok(_)) => CrashFile::Untrusted(bytes),
        Some(Err(_)) | None => CrashFile::Missing,
    }
}

/// What a child of an earlier supervisor left.
fn without_table(crash: CrashFile, no_trace: bool) -> Remains {
    Remains {
        crash,
        no_trace,
        ..Remains::NONE
    }
}

/// How [`Keeper::finish`] left a child.
enum Finish {
    Gone(Remains),
    /// The process could not be ended, for this reason; it and its directory stay.
    Left(String),
    TakenOver,
}

/// Whether this supervisor may start, kill and remove children.
enum Claim {
    /// Yes, while the lock is held; `None` if the pool directory is gone, which
    /// then has no other owner either.
    Ours(Option<File>),
    /// A supervisor with a higher incarnation has the pool directory.
    TakenOver,
    Unknown(io::Error),
}

/// What [`Keeper::reach`] found in an earlier supervisor's child directory.
enum Found {
    /// With the standstills before the connection was opened.
    Live(Running, UnixStream, u32),
    /// The process is gone or never was; the directory is removed.
    Dead(Remains),
    /// It takes no connection, as it showed itself each time it was asked, but
    /// its `process` file says that it lives.
    Stuck(Running, io::Error),
    /// Neither to be adopted nor to be killed safely.
    Unknown(io::Error),
    TakenOver,
}

/// A process that may still run and is not its key's child.
pub(crate) struct Old {
    id: ChildId,
    /// Known to live, and left when this value is dropped.
    stuck: Option<Stuck>,
    logged: bool,
}

struct Stuck {
    running: Running,
    cause: GoneCause,
    culprit: Culprit,
}

impl Old {
    pub(crate) fn id(&self) -> ChildId {
        self.id
    }

    /// A child of an earlier supervisor, not looked at yet.
    pub(crate) fn new(id: ChildId) -> Self {
        Self {
            id,
            stuck: None,
            logged: false,
        }
    }
}

/// An earlier child that can be adopted.
type Adopted = (Old, Running, Connected);

/// Why a handshake failed.
#[derive(Debug)]
enum Failed {
    /// The child is over, or its own doing ends it.
    Child(GoneCause),
    /// An error of this side, which shows nothing about the child.
    Own(io::Error),
    /// No answer in time or a closed connection, but this process stood still
    /// meanwhile, so the child may be well. Counts once no restart is left.
    Paused(GoneCause),
}

impl From<GoneCause> for Failed {
    fn from(cause: GoneCause) -> Self {
        Self::Child(cause)
    }
}

/// Notices that this process stood still: its thread looks at least every
/// [`READ_POLL`] while it waits for a child.
struct Clock {
    looked: Cell<Instant>,
    standstills: Cell<u32>,
}

impl Clock {
    fn new() -> Self {
        Self {
            looked: Cell::new(now()),
            standstills: Cell::new(0),
        }
    }

    fn look(&self) -> Instant {
        let now = now();
        // The bound leaves room for a busy machine.
        if now.saturating_duration_since(self.looked.replace(now)) > PAUSE {
            self.standstills.set(self.standstills.get().wrapping_add(1));
        }
        now
    }

    /// The standstills up to now, for [`Clock::stood_still_since`].
    fn standstills(&self) -> u32 {
        self.look();
        self.standstills.get()
    }

    fn stood_still_since(&self, standstills: u32) -> bool {
        self.standstills() != standstills
    }
}

#[cfg(not(test))]
fn now() -> Instant {
    Instant::now()
}
#[cfg(test)]
use tests::now;

/// The time a child gets for the handshake.
struct Patience {
    end: Instant,
    /// The standstills before the connection was opened.
    since: u32,
}

/// Uses up one restart; false if none is left.
fn start_over(restarts: &mut u32) -> bool {
    let left = restarts.checked_sub(1);
    *restarts = left.unwrap_or(0);
    left.is_some()
}

/// A ready child: its supervisor connection, and its prefixes if adopted.
struct Connected {
    /// Only this one keeps it open.
    stream: Arc<UnixStream>,
    /// The standstills before it was opened.
    since: u32,
    prefixes: Option<Vec<frame::HeldPrefix>>,
}

/// Where the idle end of a ready child stands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Drain {
    No,
    /// Asked. Until this time the key is in its idle end.
    Asked(Instant),
    /// No answer came in time: the key is ready again. The answer is still owed,
    /// so no other `Drain` goes out; `drained` counts, any other settles it.
    Owed,
    /// It runs nothing and takes no new run; killed at this time.
    Done(Instant),
}

/// A ready child on its thread.
struct Watch {
    detector: HangDetector,
    id: ChildId,
    next_grant: Instant,
    drain: Drain,
    /// The standstills up to which the connection is known to have survived.
    since: u32,
}

impl Watch {
    fn new(id: ChildId, now: Instant, since: u32) -> Self {
        Self {
            id,
            detector: HangDetector::new(now),
            next_grant: now + TICK,
            drain: Drain::No,
            since,
        }
    }
}

/// Another supervisor took over: none of these is this one's any more.
fn leave_all<T>(others: Vec<(Old, Running, GoneCause)>, adopted: Option<Adopted>) -> Option<T> {
    let others = others.into_iter().map(|(_, running, _)| running);
    for mut running in others.chain(adopted.map(|(_, running, _)| running)) {
        running.leave();
    }
    None
}

/// The connection a ready child is watched on: shutting it down for reading ends
/// the read its thread waits in.
pub(crate) type Watched = Arc<Mutex<Weak<UnixStream>>>;

#[expect(clippy::expect_used, reason = "the message states the invariant")]
fn grant_frame(max_bytes: u64, lease: Duration) -> Vec<u8> {
    let payload = frame::encode_grant_payload(frame::Grant {
        max_bytes,
        lease_ms: lease.as_millis() as u32,
    });
    let mut out = Vec::new();
    let grant = frame::TsToRustMessageType::Grant;
    frame::write_ts_to_rust_frame(&mut out, grant, &payload)
        .expect("a grant is short and a Vec takes every write");
    out
}

#[expect(clippy::expect_used, reason = "the message states the invariant")]
fn shed_frame(target_bytes: u64) -> Vec<u8> {
    let payload = frame::encode_shed_payload(target_bytes);
    let mut out = Vec::new();
    frame::write_ts_to_rust_frame(&mut out, frame::TsToRustMessageType::Shed, &payload)
        .expect("a request is short and a Vec takes every write");
    out
}

/// The thread of one key.
pub(crate) struct Keeper {
    pool: Arc<Shared>,
    /// Never logged. Empty on the thread that cleans up.
    key: String,
    stop: Receiver<Infallible>,
    watched: Watched,
    clock: Clock,
}

impl Keeper {
    pub(crate) fn new(
        pool: Arc<Shared>,
        key: String,
        stop: Receiver<Infallible>,
        watched: Watched,
    ) -> Self {
        Self {
            pool,
            key,
            stop,
            watched,
            clock: Clock::new(),
        }
    }

    pub(crate) fn run(self) {
        if self.keep_running().is_none() {
            self.note_taken_over();
            self.send(ChildEvent::TakenOver);
        }
    }

    fn note_taken_over(&self) {
        self.pool.taken_over();
        log(format_args!(
            "a newer supervisor took over from incarnation {}",
            self.pool.incarnation
        ));
    }

    fn send(&self, event: ChildEvent) {
        let _ = self.pool.events.send(PoolEvent {
            key: self.key.clone(),
            event,
        });
    }

    /// Returns once the key has no child and no wake is noted, once it is
    /// blocked, or after a stop; `None` once another supervisor took over.
    fn keep_running(&self) -> Option<()> {
        let mut old = self.pool.take_old(&self.key);
        let mut restarts = RESTARTS;
        loop {
            let mut adopted = None;
            if !old.is_empty() {
                (adopted, old) = self.adopt(old, &mut restarts)?;
                if !old.is_empty() {
                    if let Some((mut earlier, mut running, _)) = adopted {
                        running.leave();
                        self.note_left(&mut earlier, "another old process of it may still run too");
                        old.push(earlier);
                    }
                    self.block(old);
                    return Some(());
                }
                let stopped = self.stopped_within(Duration::ZERO);
                if adopted.is_none() && (stopped || !self.pool.start_again(&self.key)) {
                    return Some(());
                }
            }
            let (id, cause, was_ready, mut running) = match adopted {
                Some((earlier, mut running, connected)) => {
                    let id = earlier.id;
                    // Looking at the others may have outlasted the first grant.
                    let wait = self.patience(connected.since);
                    let watched = match self.agree(id, &mut running, connected.stream, wait) {
                        Ok(connected) => self.watch(id, &mut running, connected),
                        Err(Failed::Paused(_)) if start_over(&mut restarts) => {
                            running.leave();
                            old = vec![earlier];
                            continue;
                        }
                        // Calls reached it under the earlier supervisor.
                        Err(Failed::Child(cause) | Failed::Paused(cause)) => Ok(cause),
                        Err(Failed::Own(e)) => Err(e),
                    };
                    let cause = match watched {
                        Ok(cause) => cause,
                        Err(e) => {
                            self.leave_refused(earlier, running, &e);
                            return Some(());
                        }
                    };
                    (id, cause, true, Some(running))
                }
                None => {
                    if self.stopped_within(self.pool.wait_left(&self.key)) {
                        return Some(());
                    }
                    let id = match self.pool.next_child() {
                        Ok(id) => id,
                        Err(e) => {
                            log(format_args!("no further child: {e}"));
                            self.pool.give_up(&self.key);
                            return Some(());
                        }
                    };
                    let deadline = Instant::now() + EXIT_GRACE;
                    let claim = loop {
                        match self.claim() {
                            // It may pass: a supervisor may just be starting.
                            Claim::Unknown(_) if Instant::now() < deadline => {
                                if self.stopped_within(CONNECT_POLL) {
                                    return Some(());
                                }
                            }
                            claim => break claim,
                        }
                    };
                    // Held over the spawn: a successor finds this child or stops it here.
                    let spawned = match claim {
                        // Again, since a wait may lie between the wake and this.
                        Claim::Ours(_) if !self.pool.memory.has_room() => {
                            // Before the event: a wake that follows it is not lost.
                            self.pool.give_up(&self.key);
                            let cause = GoneCause::NoRoom;
                            self.report(id, cause, Culprit::False, None, Remains::NONE);
                            return Some(());
                        }
                        Claim::Ours(_lock) => self.spawn(id),
                        Claim::TakenOver => return None,
                        Claim::Unknown(e) => Err(e),
                    };
                    match spawned {
                        Ok((running, Err(e))) => {
                            let cause = GoneCause::Spawn(format!("cannot note its process: {e}"));
                            (id, cause, false, Some(running))
                        }
                        Ok((mut running, Ok(()))) => {
                            let (cause, was_ready) = match self.handshake(id, &mut running) {
                                Ok(connected) => match self.watch(id, &mut running, connected) {
                                    Ok(cause) => (cause, true),
                                    Err(e) => {
                                        self.leave_refused(Old::new(id), running, &e);
                                        return Some(());
                                    }
                                },
                                Err(cause) => (cause, false),
                            };
                            (id, cause, was_ready, Some(running))
                        }
                        Err(e) if e.kind() == io::ErrorKind::OutOfMemory => {
                            (id, GoneCause::NoMemory(e.to_string()), false, None)
                        }
                        Err(e) => (id, GoneCause::Spawn(e.to_string()), false, None),
                    }
                }
            };
            #[cfg(test)]
            tests::stand_still(&self.pool.layout.child_dir(id), "over");
            // From here on, also before the event, a wake is noted.
            self.pool.ending(&self.key);
            self.pool.memory.leaves(id);
            // Its end may have been wanted at the same moment, but not any more now.
            let wanted = running.as_mut().and_then(|running| {
                let there = cause != GoneCause::Stopped && running.over().is_none();
                running.end.get().filter(|_| there).cloned()
            });
            let cause = wanted.unwrap_or(cause);
            let (finish, running) = match running {
                Some(mut running) => (self.finish(&mut running, &cause), Some(running)),
                None => (Finish::Gone(Remains::NONE), None),
            };
            let cause = match &finish {
                // It was to end by itself, but crashed on the way.
                Finish::Gone(Remains {
                    ended: Some(GoneCause::Exited(status)),
                    ..
                }) if cause == GoneCause::Idle && !status.success() => GoneCause::Exited(*status),
                _ => cause,
            };
            let crashed = matches!(&finish, Finish::Gone(remains) if remains.failed_itself());
            let retry_in = match cause {
                GoneCause::Stopped | GoneCause::Idle => None,
                _ => Some(self.pool.failed(&self.key, was_ready)),
            };
            // No call reaches a child before it is ready, and an idle one runs none.
            let culprit = match cause {
                GoneCause::Stopped if crashed && was_ready => Culprit::Unknown,
                GoneCause::Stopped | GoneCause::Idle => Culprit::False,
                _ if !was_ready => Culprit::False,
                _ => Culprit::Unknown,
            };
            let stopped = cause == GoneCause::Stopped;
            match finish {
                Finish::Gone(remains) => self.report(id, cause, culprit, retry_in, remains),
                Finish::TakenOver => return None,
                Finish::Left(why) => {
                    let mut left = Old::new(id);
                    self.note_left(&mut left, &format!("{cause}; {why}"));
                    left.stuck = running.map(|running| Stuck {
                        running,
                        cause,
                        culprit,
                    });
                    self.block(vec![left]);
                    return Some(());
                }
            }
            if stopped || !self.pool.start_again(&self.key) {
                return Some(());
            }
        }
    }

    /// Ends the thread's work on a key whose `old` may still run. Noted also
    /// during a stop, which then tries once more to end them.
    fn block(&self, mut old: Vec<Old>) {
        old.sort_by_key(|old| old.id);
        let first = old.first().map(|old| old.id);
        // Before the event: a wake that follows it is refused, not lost.
        self.pool.block(&self.key, old);
        if let Some(id) = first.filter(|_| !self.stopped_within(Duration::ZERO)) {
            self.send(ChildEvent::Blocked { id });
        }
    }

    /// An error of this side keeps the pool from this child, and the child from
    /// its key.
    fn leave_refused(&self, mut old: Old, mut running: Running, e: &io::Error) {
        running.leave();
        self.pool.memory.leaves(old.id);
        self.note_left(&mut old, &format!("it cannot be asked: {e}"));
        self.block(vec![old]);
        // The next look knows it by its files only, so its end is collected here.
        if matches!(running.process, Process::Own(_)) {
            let _ = std::thread::Builder::new().spawn(move || {
                if let Process::Own(child) = &mut running.process {
                    let _ = child.wait();
                }
            });
        }
    }

    /// Logs once that this process is left.
    fn note_left(&self, old: &mut Old, why: &str) {
        if !old.logged {
            old.logged = true;
            log(format_args!(
                "child {} may still run, so its key gets no other: {why}; {} is left",
                old.id,
                self.pool
                    .layout
                    .shown(&self.pool.layout.child_dir(old.id))
                    .display()
            ));
        }
    }

    /// Sends and logs how a child ended, with its crash record if it has one.
    fn report(
        &self,
        id: ChildId,
        cause: GoneCause,
        culprit: Culprit,
        retry_in: Option<Duration>,
        remains: Remains,
    ) {
        self.pool.memory.remove(id);
        let dir = self.pool.layout.child_dir(id);
        let record = if self.ended_with_host(&cause) {
            None
        } else {
            crash_record(id, &cause, culprit, &remains, SystemTime::now())
        };
        let left = match remains.crash {
            CrashFile::Untrusted(_) => "it left a crash line",
            CrashFile::Empty => "its crash file is empty",
            CrashFile::Missing => "it has no crash file",
        };
        let line = match retry_in {
            Some(wait) if !wait.is_zero() => {
                format!("child {id} is gone: {cause}; {left}; no next start for {wait:?}")
            }
            _ => format!("child {id} is gone: {cause}; {left}"),
        };
        self.send(ChildEvent::Gone(ChildGone {
            id,
            cause,
            culprit,
            crash: remains.crash,
            retry_in,
        }));
        log(format_args!("{line}"));
        if let Some(record) = record {
            log_crash_record(&record);
        }
        if dir.exists() {
            let dir = self.pool.layout.shown(&dir);
            log(format_args!("cannot remove {}", dir.display()));
        }
    }

    /// A child ends by itself, without an error, once the host is gone.
    fn ended_with_host(&self, cause: &GoneCause) -> bool {
        let host = self.pool.program.host.as_ref();
        matches!(cause, GoneCause::Exited(status) if status.success())
            && host.is_some_and(HostProcess::is_gone)
    }

    /// Keeps the pool directory from changing hands while the value lives.
    /// Never waits: it is `Unknown` while another supervisor is just starting.
    fn claim(&self) -> Claim {
        match self.pool.layout.try_lock_shared() {
            Ok((_, newest)) if newest > self.pool.incarnation => Claim::TakenOver,
            Ok((lock, newest)) if newest == self.pool.incarnation => Claim::Ours(Some(lock)),
            Ok((_, newest)) => Claim::Unknown(io::Error::other(format!(
                "the pool directory records incarnation {newest}, not {}",
                self.pool.incarnation
            ))),
            Err(_) if self.pool.layout.is_gone() => Claim::Ours(None),
            Err(e) => Claim::Unknown(e),
        }
    }

    /// The claim to end this child, or why it is left alone after `wait`.
    fn claim_child(&self, running: &mut Running, wait: Duration) -> Result<Claim, Finish> {
        let deadline = Instant::now() + wait;
        loop {
            self.clock.look();
            match self.claim() {
                Claim::TakenOver => return Err(Finish::TakenOver),
                // Nothing left to kill: no owner is needed.
                Claim::Unknown(_) if running.over().is_some() => return Ok(Claim::Ours(None)),
                Claim::Unknown(e) if Instant::now() >= deadline => {
                    let why = format!("cannot read the pool's incarnation: {e}");
                    return Err(Finish::Left(why));
                }
                Claim::Unknown(_) => std::thread::sleep(CONNECT_POLL),
                ours => return Ok(ours),
            }
        }
    }

    /// Ends the child for `cause` and removes its directory.
    fn finish(&self, running: &mut Running, cause: &GoneCause) -> Finish {
        if matches!(cause, GoneCause::Hung(_)) {
            if let Ok(claim) = self.claim_child(running, EXIT_GRACE) {
                running.abort();
                // Not held while waiting: a next supervisor needs it to start.
                drop(claim);
                let deadline = Instant::now() + EXIT_GRACE;
                while running.over().is_none()
                    && Instant::now() < deadline
                    && !self.stopped_within(CONNECT_POLL)
                {}
            }
        }
        self.end(running, EXIT_GRACE, KILL_WAIT)
    }

    /// Ends the child and removes its directory. If that fails, or another
    /// supervisor took over, both are left alone from then on.
    fn end(&self, running: &mut Running, claim_wait: Duration, kill_wait: Duration) -> Finish {
        running.leave();
        let _claim = match self.claim_child(running, claim_wait) {
            Ok(claim) => claim,
            Err(finish) => return finish,
        };
        let look = || {
            self.clock.look();
        };
        let ended = match running.kill(kill_wait, look) {
            Ok(ended) => ended,
            Err(why) => return Finish::Left(why.to_string()),
        };
        let remains = Remains {
            ended,
            crash: read_crash(running.crash.as_ref()),
            activity: running.activity.as_ref().and_then(Table::read),
            no_trace: false,
        };
        // Before the claim ends.
        running.dir.keep = false;
        running.dir.remove();
        Finish::Gone(remains)
    }

    /// Ends what earlier supervisors left without a key file, and removes these
    /// directories.
    pub(crate) fn clean(self, keyless: Vec<ChildId>) {
        for id in keyless {
            let mut restarts = RESTARTS;
            let end = match self.reach(id, self.pool.times.handshake, &mut restarts, None) {
                Found::Live(mut running, ..) | Found::Stuck(mut running, _) => {
                    match self.end(&mut running, EXIT_GRACE, KILL_WAIT) {
                        Finish::Gone(_) => "its process was ended".to_string(),
                        Finish::Left(why) => format!("it is left: {why}"),
                        Finish::TakenOver => return self.note_taken_over(),
                    }
                }
                Found::Dead(_) => "it had no process".to_string(),
                Found::Unknown(e) => format!("it is left: {e}"),
                Found::TakenOver => return self.note_taken_over(),
            };
            let layout = &self.pool.layout;
            let dir = layout.shown(&layout.child_dir(id));
            log(format_args!("cleaning up {}: {end}", dir.display()));
        }
    }

    /// What the `process` file in this directory says: `Gone` also if there is
    /// none, so only the lock shows a child then.
    fn judge(&self, dir: &Path) -> io::Result<Noted> {
        match read_process(dir) {
            Ok((peer, place)) => Ok(peer.judge(&place, &self.pool.place)),
            Err(e) if is_absent(&e) => Ok(Noted::Gone),
            Err(e) => Err(e),
        }
    }

    /// Looks at the old processes of this key, oldest first in `old`: adopts the
    /// newest that completes the handshake and ends the others. Returns those
    /// that may still run as well; beside them the adopted one must not serve.
    fn adopt(&self, mut old: Vec<Old>, restarts: &mut u32) -> Option<(Option<Adopted>, Vec<Old>)> {
        let mut adopted: Option<Adopted> = None;
        let mut left = Vec::new();
        // To be ended, with why.
        let mut others = Vec::new();
        // An error of this side ended their handshake; their process is known.
        let mut refused = Vec::new();
        // Killed at an earlier look, and still there after it.
        let mut signalled = Vec::new();
        let ended = |(_, running, _): &mut Adopted| running.over();
        while let Some(mut next) = old.pop() {
            if next.stuck.is_some() {
                signalled.push(next);
                continue;
            }
            let id = next.id;
            let found = self.reach(id, self.pool.times.handshake, restarts, None);
            // Its `process` file may not have been readable at the start.
            if let Found::Live(running, ..) | Found::Stuck(running, _) = &found {
                if let Ok(Some(process)) = running.peer() {
                    self.pool.memory.found(id, process);
                }
            }
            // It may have ended while this one was looked at.
            if let Some(cause) = adopted.as_mut().and_then(ended) {
                others.extend(adopted.take().map(|(old, r, _)| (old, r, cause)));
            }
            match found {
                Found::Live(mut running, stream, since) if adopted.is_none() => {
                    match self.take_over(id, &mut running, stream, self.patience(since)) {
                        Ok(connected) => adopted = Some((next, running, connected)),
                        Err(Failed::Paused(_)) if start_over(restarts) => {
                            running.leave();
                            old.push(next);
                        }
                        Err(Failed::Child(cause) | Failed::Paused(cause)) => {
                            others.push((next, running, cause));
                        }
                        Err(Failed::Own(e)) => {
                            running.leave();
                            refused.push((next, running, e));
                        }
                    }
                }
                Found::Live(running, ..) => others.push((next, running, GoneCause::Surplus)),
                Found::Stuck(running, e) => {
                    let cause = GoneCause::Handshake(format!("cannot connect: {e}"));
                    others.push((next, running, cause));
                }
                Found::Dead(remains) => {
                    let cause = GoneCause::ReapedElsewhere;
                    self.report(id, cause, Culprit::Unknown, None, remains);
                }
                Found::Unknown(e) => {
                    self.note_left(&mut next, &format!("it cannot be adopted or ended: {e}"));
                    left.push(next);
                }
                Found::TakenOver => return leave_all(others, adopted),
            }
        }
        let mut taken_over = false;
        for (old, running, cause) in others {
            let cause = if adopted.is_some() {
                GoneCause::Surplus
            } else {
                cause
            };
            taken_over |= self.end_other(old, running, cause, &mut left).is_none();
        }
        for (mut old, running, e) in refused {
            // The ends before this one took time, and it may be the only one left now.
            if let Some(cause) = adopted.as_mut().and_then(ended) {
                if let Some((old, running, _)) = adopted.take() {
                    taken_over |= self.end_other(old, running, cause, &mut left).is_none();
                }
            }
            if adopted.is_some() {
                let surplus = GoneCause::Surplus;
                taken_over |= self.end_other(old, running, surplus, &mut left).is_none();
            } else {
                self.note_left(&mut old, &format!("it cannot be adopted: {e}"));
                left.push(old);
            }
        }
        if taken_over {
            return leave_all(Vec::new(), adopted);
        }
        // All waits come before the last look, so it sees what ended meanwhile. This
        // one is short, since the key's wake waits too.
        for mut old in signalled {
            match self.is_gone(&mut old, Some(TICK)) {
                Some(true) => {}
                Some(false) => left.push(old),
                None => return leave_all(Vec::new(), adopted),
            }
        }
        // Only what is still there now counts. Nothing is signalled again.
        let mut stays = Vec::new();
        for mut old in left {
            match self.is_gone(&mut old, None) {
                Some(true) => {}
                Some(false) => stays.push(old),
                None => return leave_all(Vec::new(), adopted),
            }
        }
        Some((adopted, stays))
    }

    /// Ends an old process that is not adopted, and adds it to `left` if that
    /// fails. `None` if another supervisor took over.
    fn end_other(
        &self,
        mut old: Old,
        mut running: Running,
        cause: GoneCause,
        left: &mut Vec<Old>,
    ) -> Option<()> {
        let cause = running.over().unwrap_or(cause);
        // Calls reached it under the earlier supervisor.
        let culprit = match cause {
            GoneCause::Surplus | GoneCause::Stopped => Culprit::False,
            _ => Culprit::Unknown,
        };
        match self.end(&mut running, EXIT_GRACE, KILL_WAIT) {
            Finish::Gone(remains) => self.report(old.id, cause, culprit, None, remains),
            Finish::Left(why) => {
                self.note_left(&mut old, &format!("{cause}; {why}"));
                old.stuck = Some(Stuck {
                    running,
                    cause,
                    culprit,
                });
                left.push(old);
            }
            Finish::TakenOver => return None,
        }
        Some(())
    }

    /// Whether this process, which could not be adopted or ended before, is gone
    /// now, and reports it then. With `kill_wait` one known to live is killed
    /// again and gets that long. `None` if another supervisor took over.
    fn is_gone(&self, old: &mut Old, kill_wait: Option<Duration>) -> Option<bool> {
        let (cause, culprit, remains) = match old.stuck.take() {
            Some(mut stuck) => {
                if kill_wait.is_none() && stuck.running.over().is_none() {
                    old.stuck = Some(stuck);
                    return (!matches!(self.claim(), Claim::TakenOver)).then_some(false);
                }
                let kill_wait = kill_wait.unwrap_or_default();
                match self.end(&mut stuck.running, Duration::ZERO, kill_wait) {
                    // It was killed before, so its end is not its own.
                    Finish::Gone(remains) => {
                        let remains = Remains {
                            ended: None,
                            ..remains
                        };
                        (stuck.cause, stuck.culprit, remains)
                    }
                    Finish::Left(_) => {
                        old.stuck = Some(stuck);
                        return Some(false);
                    }
                    Finish::TakenOver => return None,
                }
            }
            None => match self.reach(old.id, Duration::ZERO, &mut 0, None) {
                Found::Dead(remains) => {
                    let cause = GoneCause::ReapedElsewhere;
                    (cause, Culprit::Unknown, remains)
                }
                Found::Live(mut running, ..) | Found::Stuck(mut running, _) => {
                    running.leave();
                    return Some(false);
                }
                Found::Unknown(_) => return Some(false),
                Found::TakenOver => return None,
            },
        };
        self.report(old.id, cause, culprit, None, remains);
        Some(true)
    }

    /// Connects to an earlier supervisor's child, or removes what a dead one
    /// left. Any sign of life wins: the lock, the socket or the `process` file.
    /// An error that is not the child's doing is waited out, never held against it.
    /// A wait in which this process stood still starts over while `restarts` allows.
    /// Once `wanted` is set it waits no longer, as after a stop.
    fn reach(
        &self,
        id: ChildId,
        wait: Duration,
        restarts: &mut u32,
        wanted: Option<&OnceLock<GoneCause>>,
    ) -> Found {
        let crash = open_file(&self.pool.layout.crash(id)).ok();
        let path = self.pool.layout.child_dir(id);
        let mut since = self.clock.standstills();
        let mut end = self.clock.look() + wait;
        let mut always_asked = true;
        loop {
            let opened = self.clock.standstills();
            #[cfg(test)]
            tests::stand_still(&path, "reach");
            let connected = peer::connect(&self.pool.layout.socket(id));
            // Any other error leaves it open whether something listens.
            let nobody_listens = matches!(
                connected.as_ref().map_err(io::Error::kind),
                Err(io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound)
            );
            let found = connected.and_then(|s| Ok((Peer::of(&s)?, s)));
            let noted = self.judge(&path);
            let locked = is_locked(&path);
            let running = |peer, crash| Running {
                process: Process::Adopted(peer),
                crash,
                activity: None,
                end: Arc::default(),
                dir: ChildDir {
                    path: path.clone(),
                    keep: false,
                },
            };
            let error = match found {
                Ok((peer, stream)) => return Found::Live(running(peer, crash), stream, opened),
                Err(e) => e,
            };
            let gone = nobody_listens && matches!((&noted, &locked), (Ok(Noted::Gone), Ok(false)));
            let no_claim = match self.claim() {
                // Held over the removal: the directory may be a newer supervisor's.
                Claim::Ours(_lock) if gone => {
                    let crash = read_crash(crash.as_ref());
                    // The crash file is there before the start, but empty.
                    let wrote = matches!(crash, CrashFile::Untrusted(_));
                    let no_trace = !wrote && !has_trace(&path);
                    remove_child_dir(&path);
                    return Found::Dead(without_table(crash, no_trace));
                }
                Claim::Ours(_) => None,
                Claim::Unknown(e) => Some(e),
                Claim::TakenOver => return Found::TakenOver,
            };
            // What the child shows: no socket, a refusal, a full queue, a reset,
            // or bytes before the handshake. Anything else may be this side's.
            always_asked &= matches!(
                error.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::WouldBlock
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::InvalidData
            );
            // The rest may pass: it may still be starting, or be too busy to accept.
            let settled = matches!(
                error.kind(),
                io::ErrorKind::InvalidData | io::ErrorKind::Unsupported
            );
            let go_on = || {
                let stopped = self.stopped_within(CONNECT_POLL);
                !stopped && wanted.is_none_or(|end| end.get().is_none())
            };
            if !settled && self.clock.look() < end && go_on() {
                continue;
            }
            if !settled && self.clock.stood_still_since(since) && start_over(restarts) {
                since = self.clock.standstills();
                end = self.clock.look() + wait;
                always_asked = true;
                continue;
            }
            if let Some(e) = no_claim {
                return Found::Unknown(e);
            }
            return match noted {
                Ok(Noted::Lives(peer)) if always_asked => Found::Stuck(running(peer, crash), error),
                noted => {
                    let process = match noted {
                        Ok(Noted::Unclear(e)) | Err(e) => e.to_string(),
                        Ok(Noted::Lives(_)) => "alive".to_string(),
                        Ok(Noted::Gone) => "none is known".to_string(),
                    };
                    let lock = match locked {
                        Ok(true) => "held".to_string(),
                        Ok(false) => "free".to_string(),
                        Err(e) => e.to_string(),
                    };
                    let text = format!("socket: {error}; process: {process}; lock: {lock}");
                    Found::Unknown(io::Error::other(text))
                }
            };
        }
    }

    /// The handshake with a child that listens, and what it holds.
    fn take_over(
        &self,
        id: ChildId,
        running: &mut Running,
        stream: UnixStream,
        wait: Patience,
    ) -> Result<Connected, Failed> {
        self.authenticate(id, running, &stream, &wait)?;
        self.agree(id, running, Arc::new(stream), wait)
    }

    /// The time for a handshake that begins now.
    fn patience(&self, since: u32) -> Patience {
        Patience {
            end: self.clock.look() + self.pool.times.handshake,
            since,
        }
    }

    /// Whether the child is to blame, by the standstills up to now.
    fn failed(&self, cause: GoneCause, since: u32) -> Failed {
        if self.clock.stood_still_since(since) {
            Failed::Paused(cause)
        } else {
            Failed::Child(cause)
        }
    }

    /// Takes over anew a ready child whose connection a standstill has cost.
    fn reconnect(&self, id: ChildId, running: &mut Running) -> Result<Connected, Failed> {
        let mut restarts = RESTARTS;
        loop {
            // The child is another supervisor's then, and the end leaves it alone.
            if matches!(self.claim(), Claim::TakenOver) {
                return Err(Failed::Child(GoneCause::ConnectionLost));
            }
            let wait = self.pool.times.handshake;
            let found = self.reach(id, wait, &mut restarts, Some(&running.end));
            if let Some(cause) = self.ended(running) {
                if let Found::Live(mut found, ..) | Found::Stuck(mut found, _) = found {
                    found.leave();
                }
                return Err(Failed::Child(cause));
            }
            let (stream, since) = match found {
                Found::Live(mut found, stream, since) => {
                    found.leave();
                    if !running.is_same(&found).map_err(Failed::Own)? {
                        let text = "another process answers on its socket";
                        return Err(Failed::Child(GoneCause::Handshake(text.to_string())));
                    }
                    (stream, since)
                }
                Found::Stuck(mut found, e) => {
                    found.leave();
                    let text = format!("cannot connect: {e}");
                    return Err(Failed::Child(GoneCause::Handshake(text)));
                }
                Found::Unknown(e) => return Err(Failed::Own(e)),
                Found::Dead(_) | Found::TakenOver => {
                    return Err(Failed::Child(GoneCause::ConnectionLost))
                }
            };
            match self.take_over(id, running, stream, self.patience(since)) {
                Err(Failed::Paused(_)) if start_over(&mut restarts) => {}
                done => return done,
            }
        }
    }

    /// Does a step of the handshake that waits for no answer. Only a closed
    /// connection is the child's doing; it may go on after any other error.
    fn step<T>(
        &self,
        running: &mut Running,
        wait: &Patience,
        step: impl FnOnce() -> io::Result<T>,
    ) -> Result<T, Failed> {
        #[cfg(test)]
        let step = || tests::refuse_step(&running.dir.path).and_then(|()| step());
        step().map_err(|e| match e.kind() {
            // The last is what macOS says if the child closes during a write.
            io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::NotConnected => self.closed(running, wait.since, Some(wait.end)),
            _ => self.ended(running).map_or(Failed::Own(e), Failed::Child),
        })
    }

    /// Puts a grant in force and asks what the child holds. The child handles
    /// frames in order: its answer shows that it has the grant.
    fn agree(
        &self,
        id: ChildId,
        running: &mut Running,
        stream: Arc<UnixStream>,
        mut wait: Patience,
    ) -> Result<Connected, Failed> {
        // So half the lease is left once the child is reported.
        wait.end = wait.end.min(self.clock.look() + LEASE / 2);
        // A child without any grant starts isolates freely, so without a ceiling it
        // gets a lease that is over.
        let grant = match self.pool.memory.ceiling(id) {
            Some(max_bytes) => grant_frame(max_bytes, LEASE),
            None => grant_frame(0, Duration::ZERO),
        };
        self.step(running, &wait, || (&*stream).write_all(&grant))?;
        let list = frame::TsToRustMessageType::ListPrefixes;
        let request_id = 1u32;
        let request = request_id.to_be_bytes();
        self.step(running, &wait, || {
            frame::write_ts_to_rust_frame(&mut &*stream, list, &request)
        })?;
        loop {
            let limit = frame::DEFAULT_MAX_FRAME_LENGTH;
            let answer = self.read_frame(running, &stream, &wait, limit)?;
            // A `StatsPush` comes first, and more may follow.
            if answer.message_type == frame::RustToTsMessageType::StatsPush as u8 {
                if let Ok(push) = frame::parse_stats_push_payload(&answer.payload) {
                    self.pool.memory.push(id, &push);
                }
                continue;
            }
            if answer.message_type != frame::RustToTsMessageType::ListPrefixesResult as u8 {
                return Err(Failed::Child(GoneCause::Handshake(format!(
                    "expected ListPrefixesResult, got message type {:#04x}",
                    answer.message_type
                ))));
            }
            let (answered, prefixes) = frame::parse_list_prefixes_result_payload(&answer.payload)
                .map_err(|e| GoneCause::Handshake(e.to_string()))?;
            if answered != request_id {
                let text = format!("request {answered} answered, not {request_id}");
                return Err(Failed::Child(GoneCause::Handshake(text)));
            }
            return Ok(Connected {
                stream,
                since: wait.since,
                prefixes: Some(prefixes),
            });
        }
    }

    /// Sends a frame to a ready child; false if it finds the child's buffer full
    /// and is left out. So a child that reads nothing cannot hold this thread.
    fn offer(&self, mut stream: &UnixStream, frame: &[u8]) -> bool {
        let _ = stream.set_write_timeout(Some(READ_POLL));
        let written = stream.write(frame);
        if written.as_ref().is_ok_and(|n| *n < frame.len()) {
            // Half a frame is out: nothing readable can follow.
            let _ = stream.shutdown(Shutdown::Both);
        }
        written.is_ok()
    }

    /// Asks an idle child to end, unless a wake came lately; true if it was
    /// asked. It refuses while something runs, so only its answer decides.
    fn ask_to_drain(&self, stream: &UnixStream) -> bool {
        if !self.pool.begin_idle_end(&self.key) {
            return false;
        }
        let mut frame = Vec::new();
        let drain = frame::TsToRustMessageType::Drain;
        let request = DRAIN_REQUEST.to_be_bytes();
        let encoded = frame::write_ts_to_rust_frame(&mut frame, drain, &request).is_ok();
        if encoded && self.offer(stream, &frame) {
            return true;
        }
        self.pool.cancel_idle_end(&self.key, false);
        false
    }

    /// Lets a nearly full container end this child, connected like this.
    fn endable(&self, id: ChildId, running: &Running, connected: &Connected) {
        let ender = Ender {
            cause: Arc::clone(&running.end),
            connection: Arc::downgrade(&connected.stream),
        };
        let process = running.peer().ok().flatten();
        self.pool.memory.ready(id, process, ender);
    }

    /// Reports the child ready, then returns why it is over; or the error of
    /// this side that keeps the pool from it.
    fn watch(
        &self,
        id: ChildId,
        running: &mut Running,
        mut connected: Connected,
    ) -> io::Result<GoneCause> {
        let ready = Instant::now();
        let pid = running.pid();
        self.endable(id, running, &connected);
        // Before the event: a wake that follows it finds the child ready.
        self.pool.ready(&self.key, connected.prefixes.is_none());
        self.send(match connected.prefixes.take() {
            Some(prefixes) => ChildEvent::Adopted { id, pid, prefixes },
            None => ChildEvent::Ready { id, pid },
        });
        let mut watch = Watch::new(id, ready, connected.since);
        let cause = loop {
            let mut wait = Wait::Push(&mut watch);
            let stream = &connected.stream;
            // Before the look at stop in the read, so one of the two sees it.
            *self.watched.lock().unwrap_or_else(|p| p.into_inner()) = Arc::downgrade(stream);
            let frame = match self.next_frame(running, stream, &mut wait, PUSH_MAX_LENGTH) {
                Ok(Ok(frame)) => frame,
                // Where the next frame starts is unknown now.
                Ok(Err(_)) => break GoneCause::ConnectionLost,
                // The child hangs up on a supervisor that reads nothing for long.
                Err(Failed::Paused(_)) if !matches!(watch.drain, Drain::Done(_)) => {
                    connected = match self.reconnect(id, running) {
                        Ok(connected) => connected,
                        Err(Failed::Child(cause) | Failed::Paused(cause)) => break cause,
                        Err(Failed::Own(e)) => return Err(e),
                    };
                    self.endable(id, running, &connected);
                    log(format_args!(
                        "child {id} is connected again after a standstill of the supervisor"
                    ));
                    // An answer to a `Drain` went with the old connection.
                    self.pool.cancel_idle_end(&self.key, false);
                    watch = Watch::new(id, Instant::now(), connected.since);
                    continue;
                }
                Err(Failed::Child(cause) | Failed::Paused(cause)) => break cause,
                Err(Failed::Own(e)) => return Err(e),
            };
            // Anything but a push is no sign of life.
            if frame.message_type == frame::RustToTsMessageType::StatsPush as u8 {
                let Ok(push) = frame::parse_stats_push_payload(&frame.payload) else {
                    continue;
                };
                self.pool.memory.push(id, &push);
                if let Some(hang) = watch.detector.push(Instant::now(), &push.turns) {
                    break GoneCause::Hung(hang);
                }
                let idle = Duration::from_millis(push.idle_ms.into()) >= self.pool.times.idle;
                let may_ask = watch.drain == Drain::No && !self.key.is_empty();
                if may_ask && push.running == 0 && idle && self.ask_to_drain(stream) {
                    watch.drain = Drain::Asked(Instant::now() + DRAIN_WAIT);
                }
            } else if matches!(watch.drain, Drain::Asked(_) | Drain::Owed)
                && frame.message_type == frame::RustToTsMessageType::DrainResult as u8
            {
                match frame::parse_drain_result_payload(&frame.payload) {
                    Ok((DRAIN_REQUEST, frame::DrainStatus::Drained)) => {
                        watch.drain = Drain::Done(Instant::now() + EXIT_GRACE);
                        // Also if the answer came late and the key was ready again.
                        self.pool.ending(&self.key);
                        self.send(ChildEvent::Drained { id });
                    }
                    Ok((DRAIN_REQUEST, _)) => {
                        // Too late, the key is ready already.
                        if watch.drain != Drain::Owed {
                            self.pool.cancel_idle_end(&self.key, false);
                        }
                        watch.drain = Drain::No;
                    }
                    _ => {}
                }
            }
        };
        Ok(match cause {
            GoneCause::Exited(status) if !status.success() => cause,
            GoneCause::Exited(_) | GoneCause::ReapedElsewhere | GoneCause::ConnectionLost
                if matches!(watch.drain, Drain::Done(_)) =>
            {
                GoneCause::Idle
            }
            cause => cause,
        })
    }

    /// Starts the process and notes which one it is; the inner error if that
    /// failed, and the caller ends it.
    fn spawn(&self, id: ChildId) -> io::Result<(Running, io::Result<()>)> {
        let wire_id = id.to_wire()?;
        let dir = ChildDir {
            path: self.pool.layout.create_child_dir(id)?,
            keep: false,
        };
        self.pool.layout.write_key(id, &self.key)?;
        // The child gets it as stdin and holds it until it is gone, whoever
        // supervises it. The one copy here goes with the command.
        let lock = self.pool.layout.take_lock(id)?;
        let crash = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(self.pool.layout.crash(id))?;
        // Without it the child serves as ever, and only its crash record says less.
        let activity = Table::create(&dir.path)
            .inspect_err(|e| log(format_args!("child {id} gets no activity table: {e}")))
            .ok();
        let mut command = Command::new(&self.pool.program.path);
        command
            .arg("--socket")
            .arg(self.pool.layout.socket(id))
            .arg("--id")
            .arg(wire_id.to_string())
            .arg("--tick-ms")
            .arg(TICK.as_millis().to_string());
        if !self.key.is_empty() {
            command.arg("--key").arg(&self.key);
        }
        let program = &self.pool.program;
        let host = program.host.as_ref();
        let numbers = [
            ("--cores", self.pool.cores.map(|n| n as u64)),
            ("--warm-budget-bytes", program.warm_budget_bytes),
            ("--host-reserve-bytes", program.host_reserve_bytes),
            ("--node-pid", host.map(|host| host.pid().into())),
            ("--node-start", host.map(HostProcess::start)),
        ];
        for (flag, value) in numbers {
            if let Some(value) = value {
                command.arg(flag).arg(value.to_string());
            }
        }
        if let Some(table) = &activity {
            table.hand_over(&mut command);
        }
        command
            .env_clear()
            .envs(std::env::vars_os().filter(|(name, _)| name.to_str().is_some_and(is_child_env)));
        match program.os_sandbox {
            Some(true) => command.env_remove(NO_OS_SANDBOX),
            Some(false) => command.env(NO_OS_SANDBOX, "1"),
            None => &mut command,
        };
        let child = command.stdin(lock).stdout(Stdio::null()).spawn()?;
        // Not reaped yet, so the pid is its own. One that has ended needs no note.
        let noted = Peer::of_child(child.id()).and_then(|peer| match peer {
            Some(peer) => self.pool.layout.write_process(id, &peer, &self.pool.place),
            None => Ok(()),
        });
        let running = Running {
            process: Process::Own(child),
            crash: Some(crash),
            activity,
            end: Arc::default(),
            dir,
        };
        Ok((running, noted))
    }

    /// Connects once the child listens and authenticates as its supervisor.
    fn handshake(&self, id: ChildId, running: &mut Running) -> Result<Connected, GoneCause> {
        let mut restarts = RESTARTS;
        loop {
            let wait = self.patience(self.clock.standstills());
            let agreed = self
                .connect(&self.pool.layout.socket(id), running, &wait)
                .and_then(|stream| self.take_over(id, running, stream, wait));
            match agreed {
                Ok(connected) => {
                    return Ok(Connected {
                        prefixes: None,
                        ..connected
                    })
                }
                Err(Failed::Paused(_)) if start_over(&mut restarts) => {}
                Err(Failed::Child(cause) | Failed::Paused(cause)) => return Err(cause),
                // No run ever reached it.
                Err(Failed::Own(e)) => return Err(GoneCause::Handshake(e.to_string())),
            }
        }
    }

    fn authenticate(
        &self,
        id: ChildId,
        running: &mut Running,
        stream: &UnixStream,
        wait: &Patience,
    ) -> Result<(), Failed> {
        self.step(running, wait, || {
            stream
                .set_read_timeout(Some(READ_POLL))
                .map_err(|e| match e.kind() {
                    // What macOS says if the child has closed the connection already.
                    io::ErrorKind::InvalidInput => io::ErrorKind::ConnectionReset.into(),
                    _ => e,
                })
        })?;
        let mut descriptor_token = vec![0; DESCRIPTOR_TOKEN_LEN];
        self.step(running, wait, || {
            (&self.pool.random).read_exact(&mut descriptor_token)
        })?;
        let auth = frame::encode_authenticate_payload(&frame::AuthenticatePayload {
            version: frame::VERSION.to_string(),
            role: frame::PeerRole::Supervisor,
            incarnation: Some(self.pool.incarnation),
            // Not compared for a supervisor.
            probe: Vec::new(),
            descriptor_token,
            member: None,
            pinned: false,
        });
        let authenticate = frame::TsToRustMessageType::Authenticate;
        self.step(running, wait, || {
            frame::write_ts_to_rust_frame(&mut &*stream, authenticate, &auth)
        })?;
        let answer = self.read_frame(running, stream, wait, frame::AUTH_MAX_FRAME_LENGTH)?;
        if answer.message_type != frame::RustToTsMessageType::Hello as u8 {
            return Err(Failed::Child(GoneCause::Handshake(format!(
                "expected Hello, got message type {:#04x}",
                answer.message_type
            ))));
        }
        // First: the rest may be laid out differently in another version.
        let version = frame::parse_hello_version(&answer.payload)
            .map_err(|e| GoneCause::Handshake(e.to_string()))?;
        if version != frame::VERSION {
            return Err(Failed::Child(GoneCause::Version(format!(
                "iso4 version mismatch: the child is {version}, this side is {}",
                frame::VERSION
            ))));
        }
        let hello = frame::parse_hello_payload(&answer.payload)
            .map_err(|e| GoneCause::Handshake(e.to_string()))?;
        if hello.status != frame::HelloStatus::Ok {
            return Err(Failed::Child(GoneCause::Handshake(format!(
                "{:?}: {}",
                hello.status, hello.message
            ))));
        }
        let expected = self.step(running, wait, || id.to_wire())?;
        if hello.child.id != expected {
            return Err(Failed::Child(GoneCause::Handshake(format!(
                "child {} answered for child {expected}",
                hello.child.id
            ))));
        }
        let expected = Some(self.key.as_str()).filter(|key| !key.is_empty());
        if hello.child.key.as_deref() != expected {
            let text = "the child does not name the key it was started with";
            return Err(Failed::Child(GoneCause::Handshake(text.to_string())));
        }
        Ok(())
    }

    fn read_frame(
        &self,
        running: &mut Running,
        stream: &UnixStream,
        wait: &Patience,
        limit: u32,
    ) -> Result<frame::Frame, Failed> {
        let frame = self.next_frame(running, stream, &mut Wait::Handshake(wait), limit)?;
        Ok(frame.map_err(|e| GoneCause::Handshake(e.to_string()))?)
    }

    /// The next frame, or why its bytes are none; `Err` once the child is over.
    fn next_frame(
        &self,
        running: &mut Running,
        stream: &UnixStream,
        wait: &mut Wait<'_>,
        limit: u32,
    ) -> Result<io::Result<frame::Frame>, Failed> {
        let mut reader = FrameReader {
            keeper: self,
            stream,
            running,
            wait,
            failed: None,
        };
        let frame = frame::read_frame_with_limit(&mut reader, limit);
        match reader.failed {
            Some(failed) => Err(failed),
            None => Ok(frame),
        }
    }

    fn connect(
        &self,
        socket: &Path,
        running: &mut Running,
        wait: &Patience,
    ) -> Result<UnixStream, Failed> {
        loop {
            if let Some(cause) = self.ended(running) {
                return Err(cause.into());
            }
            match peer::connect(socket) {
                Ok(stream) => return Ok(stream),
                // Before the child's bind, and between its bind and listen.
                Err(e) if self.clock.look() >= wait.end => {
                    let cause = GoneCause::Handshake(format!("cannot connect: {e}"));
                    return Err(self.failed(cause, wait.since));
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
        wait: &mut Wait<'_>,
    ) -> Result<usize, Failed> {
        use io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
        loop {
            if let Some(cause) = self.ended(running) {
                // The answer of a child that drained and exited may still be unread.
                let asked = matches!(
                    wait,
                    Wait::Push(w) if matches!(w.drain, Drain::Asked(_) | Drain::Owed)
                );
                if asked && cause != GoneCause::Stopped {
                    if let Ok(n @ 1..) = stream.read(buf) {
                        return Ok(n);
                    }
                }
                return Err(cause.into());
            }
            #[cfg(test)]
            if matches!(wait, Wait::Push(_)) {
                tests::stand_still(&running.dir.path, "watch");
            }
            let looked = self.clock.look();
            let now = Instant::now();
            match wait {
                Wait::Handshake(patience) if looked >= patience.end => {
                    let cause = GoneCause::Handshake("no answer in time".to_string());
                    return Err(self.failed(cause, patience.since));
                }
                Wait::Handshake(_) => {}
                Wait::Push(watch) => {
                    if let Some(hang) = watch.detector.check(now) {
                        return Err(GoneCause::Hung(hang).into());
                    }
                    match watch.drain {
                        Drain::Done(end) if now >= end => return Err(GoneCause::Idle.into()),
                        Drain::Asked(end) if now >= end => {
                            watch.drain = Drain::Owed;
                            self.pool.cancel_idle_end(&self.key, true);
                        }
                        _ => {}
                    }
                    if now >= watch.next_grant {
                        // One left out is made up for by the next. Without a
                        // ceiling none goes out, and the lease runs out.
                        if let Some(max_bytes) = self.pool.memory.ceiling(watch.id) {
                            self.offer(stream, &grant_frame(max_bytes, LEASE));
                        }
                        // After a standstill four pushes may be waiting: read later than
                        // the request, they would end it.
                        let behind = self.clock.stood_still_since(watch.since);
                        if watch.drain == Drain::No && !behind {
                            let send = |target| self.offer(stream, &shed_frame(target));
                            self.pool.memory.ask(watch.id, send);
                        }
                        watch.next_grant = now + TICK;
                    }
                }
            }
            match stream.read(buf) {
                Err(e) if matches!(e.kind(), WouldBlock | TimedOut) => {
                    if let Wait::Push(watch) = wait {
                        // Open, and all from before the last look is read.
                        watch.since = self.clock.standstills.get();
                    }
                }
                Err(e) if e.kind() == Interrupted => {}
                Ok(0) | Err(_) => {
                    let (since, handshake) = match wait {
                        Wait::Handshake(patience) => (patience.since, Some(patience.end)),
                        Wait::Push(watch) => (watch.since, None),
                    };
                    return Err(self.closed(running, since, handshake));
                }
                Ok(n) => return Ok(n),
            }
        }
    }

    /// Why the child is over once its connection is closed; `handshake` is the
    /// deadline of a handshake still running.
    fn closed(&self, running: &mut Running, since: u32, handshake: Option<Instant>) -> Failed {
        let cause = match handshake {
            Some(_) => GoneCause::Handshake("closed during the handshake".to_string()),
            None => GoneCause::ConnectionLost,
        };
        // Before the wait: a standstill from here on did not cause the close.
        let lost = self.failed(cause, since);
        #[cfg(test)]
        tests::stand_still(&running.dir.path, "closed");
        let grace = self.clock.look() + EXIT_GRACE;
        let deadline = handshake.map_or(grace, |d| d.min(grace));
        loop {
            // Before the deadline check, so the last wait is looked at too.
            if let Some(cause) = self.ended(running) {
                return cause.into();
            }
            if self.clock.look() >= deadline {
                return lost;
            }
            self.stopped_within(CONNECT_POLL);
        }
    }

    /// Set once the pool is stopped, the process gone or its end wanted.
    fn ended(&self, running: &mut Running) -> Option<GoneCause> {
        if let Err(TryRecvError::Disconnected) = self.stop.try_recv() {
            return Some(GoneCause::Stopped);
        }
        running.over().or_else(|| running.end.get().cloned())
    }

    /// Waits `wait`, or less if the pool is stopped meanwhile (true).
    fn stopped_within(&self, wait: Duration) -> bool {
        matches!(
            self.stop.recv_timeout(wait),
            Err(RecvTimeoutError::Disconnected)
        )
    }
}

/// What ends a read from a child that is not over.
enum Wait<'a> {
    /// Its time running out.
    Handshake(&'a Patience),
    /// The child being stuck, or drained and not gone in time. Grants and
    /// requests for memory go out.
    Push(&'a mut Watch),
}

/// [`Keeper::read`] as a `Read` for the frame codec; keeps why it failed.
struct FrameReader<'a, 'w> {
    keeper: &'a Keeper,
    stream: &'a UnixStream,
    running: &'a mut Running,
    wait: &'a mut Wait<'w>,
    failed: Option<Failed>,
}

impl Read for FrameReader<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.keeper
            .read(self.stream, self.running, buf, self.wait)
            .map_err(|failed| {
                self.failed = Some(failed);
                io::ErrorKind::Other.into()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::tests::TempDir;
    use crate::layout::{Incarnation, Layout};
    use crate::memory::tests::Container;
    use crate::memory::{Memory, Reader};
    use crate::peer::Place;
    use crate::pool::{ChildProgram, PoolLimits, PoolTimes, WakeError};
    use crate::ContainerMemory;
    use iso4_wire::frame::TurnAge;
    use std::io::{BufRead as _, BufReader};
    #[cfg(target_os = "linux")]
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{channel, Iter};

    const TIMEOUT: Duration = Duration::from_secs(30);
    const HOUR: Duration = Duration::from_secs(3600);
    const CEILING: u64 = 123_456_789;
    const KEY: &str = "a key";
    /// The use of a [`Container`] with this line: over it by a twentieth of the use but
    /// not nearly full.
    const OVER: u64 = CEILING + CEILING / 19 + 1;
    /// All of its limit.
    #[cfg(target_os = "linux")]
    const FULL: u64 = CEILING / 9 * 10;

    /// The events of [`KEY`]; no other key has any.
    struct Events(Receiver<PoolEvent>);

    fn of_key(event: PoolEvent) -> ChildEvent {
        assert_eq!(event.key, KEY);
        event.event
    }

    impl Events {
        fn recv_timeout(&self, wait: Duration) -> Result<ChildEvent, RecvTimeoutError> {
            self.0.recv_timeout(wait).map(of_key)
        }

        /// Until the pool is gone.
        fn iter(&self) -> std::iter::Map<Iter<'_, PoolEvent>, fn(PoolEvent) -> ChildEvent> {
            self.0.iter().map(of_key)
        }
    }

    /// The pool with [`KEY`] over a script from `testdata/`, in a pool directory
    /// of its own. `real` comes first: it stops before the directory goes.
    struct Pool {
        real: crate::Pool,
        events: Events,
        layout: Layout,
        dir: TempDir,
    }

    fn times(handshake: Duration, first_wait: Duration) -> PoolTimes {
        PoolTimes {
            handshake,
            first_wait,
            ..PoolTimes::default()
        }
    }

    const LIMITS: PoolLimits = PoolLimits { max_children: 100 };

    /// No container limit, and a machine whose line is [`CEILING`]: what one child
    /// may hold whatever it reports.
    fn machine() -> io::Result<ContainerMemory> {
        let total = Some(CEILING / 9 * 10);
        Ok(ContainerMemory::at(Path::new("/no such root"), b"", total))
    }

    fn script(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join(name)
    }

    /// A child of [`KEY`] is wanted.
    fn pool(script: &str, handshake_deadline: Duration, first_wait: Duration) -> Pool {
        pool_with(script, times(handshake_deadline, first_wait))
    }

    fn pool_with(script: &str, times: PoolTimes) -> Pool {
        let dir = TempDir::new("slot");
        let incarnation = Layout::new(&dir.0).next_incarnation().unwrap();
        let pool = pool_in(dir, incarnation, script, times);
        pool.wake();
        pool
    }

    fn pool_in(dir: TempDir, incarnation: Incarnation, name: &str, times: PoolTimes) -> Pool {
        pool_on(dir, incarnation, name, times, machine)
    }

    fn pool_on(
        dir: TempDir,
        incarnation: Incarnation,
        name: &str,
        times: PoolTimes,
        memory: impl FnMut() -> io::Result<ContainerMemory> + Send + 'static,
    ) -> Pool {
        let layout = Layout::new(&dir.0);
        let (tx, events) = channel();
        let binary = script(name);
        let shared = Arc::new(Memory::default());
        let reader = Reader::start(Arc::clone(&shared), memory).unwrap();
        let of_pool = layout.clone();
        let prepared =
            crate::Pool::prepare(incarnation, of_pool, binary, LIMITS, tx, times, shared);
        let real = crate::Pool::begin(prepared.unwrap(), reader);
        Pool {
            real,
            events: Events(events),
            layout,
            dir,
        }
    }

    /// Fails if no connection comes.
    fn accept(listener: &UnixListener) -> UnixStream {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + TIMEOUT;
        let stream = loop {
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
        stream
    }

    impl Pool {
        fn wake(&self) {
            self.real.wake(KEY).unwrap();
        }

        fn gone(&self) -> ChildGone {
            match self.events.recv_timeout(TIMEOUT).unwrap() {
                ChildEvent::Gone(gone) => gone,
                ready => panic!("expected Gone, got {ready:?}"),
            }
        }

        /// Listens in the child's place and takes its supervisor connection.
        fn accept(&self) -> (UnixStream, frame::AuthenticatePayload) {
            self.accept_as(FIRST)
        }

        fn accept_as(&self, id: ChildId) -> (UnixStream, frame::AuthenticatePayload) {
            let socket = self.layout.socket(id);
            let deadline = Instant::now() + TIMEOUT;
            let listener = loop {
                match UnixListener::bind(&socket) {
                    Ok(listener) => break listener,
                    Err(e) => assert!(Instant::now() < deadline, "bind: {e}"),
                }
                std::thread::sleep(CONNECT_POLL);
            };
            let mut stream = accept(&listener);
            let auth = frame::read_ts_to_rust_frame(&mut stream).unwrap();
            assert_eq!(auth.message_type, frame::TsToRustMessageType::Authenticate);
            let auth = frame::parse_authenticate_payload(&auth.payload).unwrap();
            (stream, auth)
        }

        /// Stops the pool; returns what it still sent.
        fn stop(self) -> Vec<ChildEvent> {
            drop(self.real);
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

    const SECOND: ChildId = ChildId {
        incarnation: 1,
        n: 2,
    };

    fn say_hello(
        stream: &mut UnixStream,
        status: frame::HelloStatus,
        id: u64,
        message: &str,
    ) -> io::Result<()> {
        say_hello_with_key(stream, status, id, message, Some(KEY))
    }

    /// Only its front is laid out like this version's.
    fn say_hello_of_another_version(stream: &mut UnixStream) -> io::Result<()> {
        let mut hello = vec![frame::HelloStatus::VersionMismatch as u8];
        hello.extend(5u32.to_be_bytes());
        hello.extend(b"0.0.0");
        frame::write_rust_to_ts_frame(stream, frame::RustToTsMessageType::Hello, &hello)
    }

    fn another_version() -> GoneCause {
        GoneCause::Version(format!(
            "iso4 version mismatch: the child is 0.0.0, this side is {}",
            frame::VERSION
        ))
    }

    fn say_hello_with_key(
        stream: &mut UnixStream,
        status: frame::HelloStatus,
        id: u64,
        message: &str,
        key: Option<&str>,
    ) -> io::Result<()> {
        let facts = frame::ChildFacts {
            id,
            kind: frame::ChildKind::None,
            key: key.map(str::to_string),
        };
        let hello = frame::encode_hello_payload(status, &facts, &[], message);
        frame::write_rust_to_ts_frame(stream, frame::RustToTsMessageType::Hello, &hello)
    }

    fn read_grant(stream: &mut UnixStream) -> io::Result<frame::Grant> {
        let grant = frame::read_ts_to_rust_frame(stream)?;
        assert_eq!(grant.message_type, frame::TsToRustMessageType::Grant);
        Ok(frame::parse_grant_payload(&grant.payload).unwrap())
    }

    /// Reads the first grant and the request after it; returns the request's payload.
    fn read_grant_then_list(stream: &mut UnixStream) -> io::Result<Vec<u8>> {
        let grant = frame::Grant {
            max_bytes: CEILING,
            lease_ms: 10_000,
        };
        assert_eq!(read_grant(stream)?, grant);
        let list = frame::read_ts_to_rust_frame(stream)?;
        assert_eq!(list.message_type, frame::TsToRustMessageType::ListPrefixes);
        Ok(list.payload)
    }

    /// Answers a `ListPrefixes` with one held prefix.
    fn answer_list(stream: &mut UnixStream, mut answer: Vec<u8>) -> io::Result<()> {
        answer.extend([1, 0, 0, 0, 0, 1, 0, 0, 0, 1, b'p']);
        answer.extend([7; 16]);
        answer.extend([0, 0, 0, 0, 64, 0, 0, 0, 87]);
        let result = frame::RustToTsMessageType::ListPrefixesResult;
        frame::write_rust_to_ts_frame(stream, result, &answer)
    }

    #[test]
    fn a_child_gets_the_numbers_its_program_names() {
        let arguments = |program: ChildProgram| {
            let dir = TempDir::new("arguments");
            let (tx, events) = channel();
            let (layout, times) = (Layout::new(&dir.0), times(HOUR, HOUR));
            let pool =
                crate::Pool::start_with(layout, program, LIMITS, tx, times, machine).unwrap();
            pool.wake(KEY).unwrap();
            events.recv_timeout(TIMEOUT).unwrap();
            let all = std::fs::read_to_string(dir.0.join("arguments")).unwrap();
            let (_, numbers) = all.trim_end().split_once(" --key a key").unwrap();
            // Last comes the open activity table, whose number is any; without
            // enough lockable memory there is none.
            let table = numbers.split_once(" --activity-fd ");
            table.map_or(numbers, |(numbers, _)| numbers).to_string()
        };
        let program = ChildProgram::from(script("arguments.sh"));
        let cores = arguments(program.clone());
        assert!(cores.starts_with(" --cores "), "{cores}");
        assert_eq!(cores.split_whitespace().count(), 2);
        let host = HostProcess::parent().unwrap().unwrap();
        assert!(!host.is_gone());
        let (pid, start) = (host.pid(), host.start());
        let all = arguments(ChildProgram {
            warm_budget_bytes: Some(1),
            host_reserve_bytes: Some(2),
            host: Some(host),
            all_cores: true,
            ..program
        });
        assert_eq!(
            all,
            format!(
                " --warm-budget-bytes 1 --host-reserve-bytes 2 --node-pid {pid} --node-start {start}"
            )
        );
    }

    #[test]
    fn a_child_that_reads_nothing_does_not_hold_up_its_grants() {
        let dir = TempDir::new("full");
        let layout = Layout::new(&dir.0);
        let incarnation = layout.next_incarnation().unwrap();
        let (binary, times) = (PathBuf::new(), PoolTimes::default());
        let shared = Shared::new(incarnation, layout, binary, LIMITS, channel().0, times).unwrap();
        let keeper = Keeper::new(
            Arc::new(shared),
            KEY.to_string(),
            channel().1,
            Arc::default(),
        );
        let (stream, mut child) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        let mut sent = 0;
        while (&stream).write_all(&grant_frame(CEILING, LEASE)).is_ok() {
            sent += 1;
        }
        stream.set_nonblocking(false).unwrap();
        let (tx, done) = channel();
        std::thread::spawn(move || {
            let _ = tx.send(keeper.offer(&stream, &grant_frame(CEILING, LEASE)));
        });
        assert_eq!(done.recv_timeout(TIMEOUT), Ok(false));
        // What did go out is whole.
        let mut read = 0;
        while let Ok(grant) = frame::read_ts_to_rust_frame(&mut child) {
            frame::parse_grant_payload(&grant.payload).unwrap();
            read += 1;
        }
        assert_eq!(read, sent);
    }

    #[test]
    fn a_child_that_confirms_its_grant_too_late_is_never_ready() {
        let pool = pool("sleeps.sh", HOUR, HOUR);
        let (mut stream, _) = pool.accept();
        say_hello(
            &mut stream,
            frame::HelloStatus::Ok,
            FIRST.to_wire().unwrap(),
            "",
        )
        .unwrap();
        read_grant_then_list(&mut stream).unwrap();
        let since = Instant::now();
        let cause = GoneCause::Handshake("no answer in time".to_string());
        assert_eq!(pool.gone().cause, cause);
        assert!(since.elapsed() < LEASE);
    }

    #[test]
    fn a_ready_child_gets_a_grant_every_tick() {
        let (pool, mut stream) = ready_pool();
        let since = Instant::now();
        for _ in 0..8 {
            assert_eq!(read_grant(&mut stream).unwrap().max_bytes, CEILING);
        }
        assert!(since.elapsed() >= TICK * 6 && since.elapsed() < TICK * 8 + LEASE / 2);
        pool.stop();
    }

    /// A pool over `script` that reads this container, with nothing woken yet.
    fn pool_of(container: &Container, script: &str, times: PoolTimes) -> Pool {
        let dir = TempDir::new("container");
        let incarnation = Layout::new(&dir.0).next_incarnation().unwrap();
        pool_on(dir, incarnation, script, times, container.reader())
    }

    /// Reads grants until one has this ceiling.
    fn wait_for_ceiling(stream: &mut UnixStream, max_bytes: u64) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let grant = read_grant(stream).unwrap();
            assert_eq!(grant.lease_ms, 10_000);
            if grant.max_bytes == max_bytes {
                return;
            }
            assert!(Instant::now() < deadline, "{grant:?}, not {max_bytes}");
        }
    }

    /// Until the pool refuses another key, or no longer does.
    fn wait_for_room(pool: &Pool, room: bool) {
        wait_until("another room", || pool.real.has_room() == room);
    }

    #[test]
    fn a_ceiling_follows_the_container_and_starts_anew_with_each_child() {
        let container = Container::new(CEILING);
        let pool = pool_of(&container, "sleeps.sh", times(HOUR, Duration::ZERO));
        pool.wake();
        let (pool, mut stream) = ready_of(pool);
        container.uses(700);
        wait_for_ceiling(&mut stream, CEILING - 700);
        let stats = frame::encode_stats_push_payload(&frame::StatsPush {
            rss_bytes: 500,
            ..Default::default()
        });
        let push = frame::RustToTsMessageType::StatsPush;
        frame::write_rust_to_ts_frame(&mut stream, push, &stats).unwrap();
        wait_for_ceiling(&mut stream, CEILING - 200);

        std::fs::write(pool.layout.child_dir(FIRST).join("exit"), "").unwrap();
        pool.gone();
        pool.wake();
        let (mut stream, _) = pool.accept_as(SECOND);
        let id = SECOND.to_wire().unwrap();
        say_hello(&mut stream, frame::HelloStatus::Ok, id, "").unwrap();
        assert_eq!(read_grant(&mut stream).unwrap().max_bytes, CEILING - 700);
        // Before the answer counts too.
        let list = frame::read_ts_to_rust_frame(&mut stream).unwrap();
        frame::write_rust_to_ts_frame(&mut stream, push, &stats).unwrap();
        std::thread::sleep(TICK * 3);
        answer_list(&mut stream, list.payload).unwrap();
        assert_eq!(read_grant(&mut stream).unwrap().max_bytes, CEILING - 200);
        pool.stop();
    }

    /// The next request for memory within `wait`; grants come all the time.
    fn shed_comes(stream: &mut UnixStream, wait: Duration) -> Option<u64> {
        let end = Instant::now() + wait;
        while Instant::now() < end {
            let frame = frame::read_ts_to_rust_frame(stream).unwrap();
            match frame.message_type {
                frame::TsToRustMessageType::Grant => {}
                frame::TsToRustMessageType::Shed => {
                    return Some(frame::parse_shed_payload(&frame.payload).unwrap());
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        None
    }

    fn push_memory(stream: &mut UnixStream, rss_bytes: u64, idle_bytes: u64) {
        let stats = frame::encode_stats_push_payload(&frame::StatsPush {
            rss_bytes,
            idle_bytes,
            ..Default::default()
        });
        let push = frame::RustToTsMessageType::StatsPush;
        frame::write_rust_to_ts_frame(stream, push, &stats).unwrap();
    }

    #[test]
    fn a_child_is_asked_for_memory_over_the_line_and_again_after_four_pushes_without_it() {
        let container = Container::new(CEILING);
        let pool = pool_of(&container, "sleeps.sh", times(HOUR, HOUR));
        pool.wake();
        let (pool, mut stream) = ready_of(pool);
        push_memory(&mut stream, 10_000, 8000);
        container.uses(CEILING);
        assert_eq!(shed_comes(&mut stream, TICK * 4), None, "not over the line");
        // A twentieth of the use is over it.
        container.uses(OVER);
        assert_eq!(shed_comes(&mut stream, TIMEOUT), Some(500));
        for _ in 0..3 {
            push_memory(&mut stream, 10_000, 8000);
        }
        assert_eq!(shed_comes(&mut stream, TICK * 4), None, "asked already");
        push_memory(&mut stream, 10_000, 8000);
        assert_eq!(shed_comes(&mut stream, TIMEOUT), Some(500));
        // Given back: still over the line, so its next part, but only what is idle.
        push_memory(&mut stream, 5000, 100);
        assert_eq!(shed_comes(&mut stream, TIMEOUT), Some(100));
        push_memory(&mut stream, 4000, 0);
        assert_eq!(shed_comes(&mut stream, TICK * 4), None, "nothing is idle");
        pool.stop();
    }

    #[test]
    fn after_a_standstill_what_was_waiting_is_read_before_a_child_is_asked_for_memory() {
        let container = Container::new(CEILING);
        let pool = pool_of(&container, "sleeps.sh", times(HOUR, HOUR));
        pool.wake();
        let (pool, mut stream) = ready_of(pool);
        container.uses(CEILING - 5000);
        push_memory(&mut stream, 10_000, 8000);
        // The push is read.
        wait_for_ceiling(&mut stream, 15_000);
        let path = pool.layout.child_dir(FIRST);
        // The thread stands still until this file is gone.
        let still = path.join("hang-up");
        stand_still_later(&path, "watch", "h");
        wait_until("it never stood still", || still.exists());
        container.uses(OVER);
        wait_for_room(&pool, false);
        for _ in 0..4 {
            push_memory(&mut stream, 10_000, 8000);
        }
        // So that the next grant is due.
        std::thread::sleep(TICK);
        std::fs::remove_file(&still).unwrap();
        assert_eq!(shed_comes(&mut stream, TIMEOUT), Some(500));
        assert_eq!(shed_comes(&mut stream, TICK * 4), None, "asked already");
        pool.stop();
    }

    #[test]
    fn a_child_that_is_not_ready_is_not_asked_for_memory() {
        let container = Container::new(CEILING);
        let pool = pool_of(&container, "sleeps.sh", times(HOUR, HOUR));
        pool.wake();
        let (mut stream, _) = pool.accept();
        container.uses(OVER);
        wait_for_room(&pool, false);
        let id = FIRST.to_wire().unwrap();
        say_hello(&mut stream, frame::HelloStatus::Ok, id, "").unwrap();
        assert_eq!(read_grant(&mut stream).unwrap().max_bytes, 0);
        let list = frame::read_ts_to_rust_frame(&mut stream).unwrap();
        push_memory(&mut stream, 10_000, 8000);
        stream.set_read_timeout(Some(TICK * 4)).unwrap();
        assert!(frame::read_ts_to_rust_frame(&mut stream).is_err());
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        answer_list(&mut stream, list.payload).unwrap();
        assert_eq!(shed_comes(&mut stream, TIMEOUT), Some(500));
        pool.stop();
    }

    #[test]
    fn a_child_that_is_being_drained_is_not_asked_for_memory() {
        let container = Container::new(CEILING);
        let idle = PoolTimes {
            idle: IDLE,
            ..times(HOUR, HOUR)
        };
        let pool = pool_of(&container, "sleeps.sh", idle);
        pool.wake();
        let (pool, mut stream) = ready_of(pool);
        std::thread::sleep(IDLE);
        push_idle(&mut stream, IDLE);
        assert!(drain_comes(&mut stream, TIMEOUT));
        push_memory(&mut stream, 10_000, 8000);
        container.uses(OVER);
        assert_eq!(shed_comes(&mut stream, TICK * 4), None);
        answer_drain(&mut stream, frame::DrainStatus::Busy);
        assert_eq!(shed_comes(&mut stream, TIMEOUT), Some(500));
        pool.stop();
    }

    /// Asserts that the child was killed for the memory of the container.
    #[cfg(target_os = "linux")]
    fn assert_killed_when_full(gone: &ChildGone) {
        let GoneCause::ContainerFull {
            used_bytes,
            limit_bytes,
            rss_bytes,
        } = gone.cause
        else {
            panic!("{gone:?}");
        };
        assert_eq!((used_bytes, limit_bytes), (FULL, FULL));
        let text = gone.cause.to_string();
        assert!(
            text.contains("out of memory (130 of 130 MiB used)"),
            "{text}"
        );
        assert!(text.contains(&format!("{} MiB, so", rss_bytes >> 20)));
        // Read from its process: it never pushed so much, and a shell holds some.
        assert!((100_000..CEILING).contains(&rss_bytes), "{rss_bytes}");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_child_is_killed_when_the_container_is_nearly_full_and_the_next_needs_room() {
        let container = Container::new(CEILING);
        let pool = pool_of(&container, "ignores-abort.sh", times(HOUR, HOUR));
        pool.wake();
        let (pool, mut stream) = ready_of(pool);
        push_memory(&mut stream, CEILING, 0);
        container.uses(OVER);
        quiet(&pool, TICK * 2);
        let since = Instant::now();
        container.uses(FULL);
        let gone = pool.gone();
        // Neither a drain nor an abort.
        let quick = since.elapsed() < Duration::from_secs(1);
        assert!(quick, "{:?}", since.elapsed());
        assert_killed_when_full(&gone);
        assert_eq!(gone.culprit, Culprit::Unknown);
        assert_eq!(gone.retry_in, Some(Duration::ZERO));
        assert!(!pool.layout.child_dir(FIRST).exists());
        // The event comes first, and a wake before this is noted, not refused.
        wait_until("it still has a child", || !pool.real.has_child(KEY));
        assert_eq!(pool.real.wake(KEY), Err(WakeError::NoMemory));
        container.uses(0);
        wait_for_room(&pool, true);
        pool.wake();
        let (mut stream, _) = pool.accept_as(SECOND);
        let id = SECOND.to_wire().unwrap();
        say_hello(&mut stream, frame::HelloStatus::Ok, id, "").unwrap();
        let list = read_grant_then_list(&mut stream).unwrap();
        answer_list(&mut stream, list).unwrap();
        let ready = pool.events.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(ready, ChildEvent::Ready { id: SECOND, .. }));
        // It counts like a crash.
        push_memory(&mut stream, CEILING, 0);
        container.uses(FULL);
        let gone = pool.gone();
        assert_killed_when_full(&gone);
        assert_eq!(gone.retry_in, Some(HOUR));
        pool.stop();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn an_adopted_child_is_killed_too_when_the_container_is_nearly_full() {
        let dir = TempDir::new("adopted");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let mut fake = Fake::start(&layout, &mut first, "answers");
        let second = layout.next_incarnation().unwrap();
        let container = Container::new(CEILING);
        let times = times(HOUR, HOUR);
        let pool = pool_on(dir, second, "sleeps.sh", times, container.reader());
        pool.adopted();
        container.uses(FULL);
        assert_killed_when_full(&pool.gone());
        assert!(fake.killed());
        pool.stop();
    }

    /// Not after the time for the handshake, which is an hour here.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_child_that_cannot_be_connected_again_is_killed_at_once_in_a_full_container() {
        let dir = TempDir::new("reconnect");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let mut fake = Fake::start(&layout, &mut first, "answers");
        let second = layout.next_incarnation().unwrap();
        let container = Container::new(CEILING);
        let times = times(HOUR, HOUR);
        let pool = pool_on(dir, second, "sleeps.sh", times, container.reader());
        pool.adopted();
        // From now on one listens on its socket that accepts nobody.
        let queue = pool.dir.0.join("queue");
        let listener = UnixListener::bind(&queue).unwrap();
        // SAFETY: plain syscall; a second listen only shortens the queue.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let _first = peer::connect(&queue).unwrap();
        std::fs::rename(&queue, pool.layout.socket(fake.id)).unwrap();
        let path = pool.layout.child_dir(fake.id);
        stand_still_later(&path, "reach", ".");
        stand_still_later(&path, "watch", "h");
        wait_until_gone(&path.join("stands-reach"));
        let since = Instant::now();
        container.uses(FULL);
        let gone = pool.gone();
        assert!(since.elapsed() < EXIT_GRACE, "{:?}", since.elapsed());
        assert_killed_when_full(&gone);
        assert!(fake.killed());
        pool.stop();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_full_container_ends_no_child_of_a_newer_supervisor() {
        let container = Container::new(CEILING);
        let pool = pool_of(&container, "sleeps.sh", times(HOUR, HOUR));
        pool.wake();
        let (pool, _stream) = ready_of(pool);
        pool.layout.next_incarnation().unwrap();
        container.uses(FULL);
        let taken = pool.events.recv_timeout(TIMEOUT);
        // It is there still, and the pool leaves it: the test ends it by its file.
        let there = is_locked(&pool.layout.child_dir(FIRST)).unwrap();
        let path = pool.layout.child_dir(FIRST);
        std::fs::write(path.join("exit"), "").unwrap();
        // Before its directory goes, or it never sees the file.
        wait_until("it never ended", || !is_locked(&path).unwrap());
        assert_eq!((taken, there), (Ok(ChildEvent::TakenOver), true));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_drained_child_killed_for_its_memory_is_a_failure_like_any_other() {
        let container = Container::new(CEILING);
        let idle = PoolTimes {
            idle: IDLE,
            ..times(HOUR, HOUR)
        };
        let pool = pool_of(&container, "sleeps.sh", idle);
        pool.wake();
        let (pool, mut stream) = ready_of(pool);
        std::thread::sleep(IDLE);
        push_idle(&mut stream, IDLE);
        assert!(drain_comes(&mut stream, TIMEOUT));
        answer_drain(&mut stream, frame::DrainStatus::Drained);
        let drained = pool.events.recv_timeout(TIMEOUT);
        assert_eq!(drained, Ok(ChildEvent::Drained { id: FIRST }));
        let since = Instant::now();
        container.uses(FULL);
        let gone = pool.gone();
        assert!(since.elapsed() < EXIT_GRACE / 2, "{:?}", since.elapsed());
        assert_killed_when_full(&gone);
        assert_eq!(gone.culprit, Culprit::Unknown);
        assert_eq!(gone.retry_in, Some(Duration::ZERO));
        pool.stop();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_child_found_stuck_as_the_container_fills_is_killed_for_the_memory() {
        let container = Container::new(CEILING);
        let pool = pool_of(&container, "ignores-abort.sh", times(HOUR, HOUR));
        pool.wake();
        let (pool, stream) = ready_of(pool);
        let path = pool.layout.child_dir(FIRST);
        // Its thread stands still once it found the child stuck.
        stand_still_later(&path, "over", "h");
        let still = path.join("hang-up");
        let turn = TurnAge {
            age_ms: 60_000,
            wall_cap_ms: 1,
        };
        wait_until("it never counted as stuck", || {
            let _ = push(&mut stream.try_clone().unwrap(), &[turn]);
            still.exists()
        });
        container.uses(FULL);
        wait_until("its end is not wanted", || pool.real.away() == [FIRST]);
        let since = Instant::now();
        std::fs::remove_file(&still).unwrap();
        let gone = pool.gone();
        // An abort would come first, and this child ignores it.
        assert!(since.elapsed() < EXIT_GRACE / 2, "{:?}", since.elapsed());
        assert_killed_when_full(&gone);
        pool.stop();
    }

    /// Else a small child that is ready first would be ended in place of a big one.
    #[test]
    fn an_earlier_child_is_known_before_any_is_adopted() {
        let dir = TempDir::new("known");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let fake = Fake::start(&layout, &mut first, "silent");
        let peer = Peer::of_child(fake.process.id()).unwrap().unwrap();
        let place = Place::here().unwrap();
        layout.write_process(fake.id, &peer, &place).unwrap();
        let second = layout.next_incarnation().unwrap();
        let (binary, times) = (script("sleeps.sh"), times(HOUR, HOUR));
        let memory = Arc::new(Memory::default());
        let of_pool = Arc::clone(&memory);
        let _prepared =
            crate::Pool::prepare(second, layout, binary, LIMITS, channel().0, times, of_pool);
        assert_eq!(memory.away(), [fake.id]);
    }

    #[test]
    fn an_earlier_child_without_a_process_file_is_known_while_it_is_adopted() {
        let dir = TempDir::new("unknown");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let fake = Fake::start(&layout, &mut first, "silent");
        let second = layout.next_incarnation().unwrap();
        let (binary, times) = (script("sleeps.sh"), times(HOUR, HOUR));
        let memory = Arc::new(Memory::default());
        let reader = Reader::start(Arc::clone(&memory), machine).unwrap();
        let of_pool = Arc::clone(&memory);
        let prepared =
            crate::Pool::prepare(second, layout, binary, LIMITS, channel().0, times, of_pool);
        assert_eq!(memory.away(), []);
        let _pool = crate::Pool::begin(prepared.unwrap(), reader);
        // It never answers, so this is before the end of the handshake.
        wait_until("it is not known", || memory.away() == [fake.id]);
    }

    /// Without a container limit the use is what the children report.
    #[test]
    fn what_a_gone_child_reported_takes_no_room_from_the_next() {
        let (pool, mut stream) = ready_pool_of("sleeps.sh", Duration::ZERO);
        let stats = frame::encode_stats_push_payload(&frame::StatsPush {
            rss_bytes: CEILING,
            ..Default::default()
        });
        let push = frame::RustToTsMessageType::StatsPush;
        frame::write_rust_to_ts_frame(&mut stream, push, &stats).unwrap();
        wait_for_room(&pool, false);
        std::fs::write(pool.layout.child_dir(FIRST).join("exit"), "").unwrap();
        pool.gone();
        wait_for_room(&pool, true);
        pool.wake();
        let (mut stream, _) = pool.accept_as(SECOND);
        let id = SECOND.to_wire().unwrap();
        say_hello(&mut stream, frame::HelloStatus::Ok, id, "").unwrap();
        assert_eq!(read_grant(&mut stream).unwrap().max_bytes, CEILING);
        pool.stop();
    }

    #[test]
    fn no_grant_goes_out_while_the_container_cannot_be_read() {
        let container = Container::new(CEILING);
        let pool = pool_of(&container, "sleeps.sh", times(HOUR, HOUR));
        pool.wake();
        let (pool, mut stream) = ready_of(pool);
        container.cannot_be_read();
        let since = Instant::now();
        stream.set_read_timeout(Some(TICK * 4)).unwrap();
        while let Ok(grant) = read_grant(&mut stream) {
            assert_eq!(grant.max_bytes, CEILING);
            assert!(since.elapsed() < TICK * 6, "grants go on");
        }
        // The child's thread goes on.
        push(&mut stream, &[]).unwrap();
        container.has_room_up_to(CEILING);
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        assert_eq!(read_grant(&mut stream).unwrap().max_bytes, CEILING);
        quiet(&pool, TICK);
        pool.stop();
    }

    #[test]
    fn a_child_that_comes_while_the_container_cannot_be_read_gets_a_lease_that_is_over() {
        let container = Container::new(CEILING);
        let pool = pool_of(&container, "sleeps.sh", times(HOUR, HOUR));
        pool.wake();
        let (mut stream, _) = pool.accept();
        container.cannot_be_read();
        std::thread::sleep(TICK * 3);
        let id = FIRST.to_wire().unwrap();
        say_hello(&mut stream, frame::HelloStatus::Ok, id, "").unwrap();
        let over = frame::Grant {
            max_bytes: 0,
            lease_ms: 0,
        };
        assert_eq!(read_grant(&mut stream).unwrap(), over);
        let list = frame::read_ts_to_rust_frame(&mut stream).unwrap();
        answer_list(&mut stream, list.payload).unwrap();
        let ready = pool.events.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(ready, ChildEvent::Ready { id: FIRST, .. }));
        container.has_room_up_to(CEILING);
        let grant = read_grant(&mut stream).unwrap();
        assert_eq!((grant.max_bytes, grant.lease_ms), (CEILING, 10_000));
        pool.stop();
    }

    #[test]
    fn without_room_only_a_key_without_a_child_is_refused() {
        let container = Container::new(CEILING);
        let pool = pool_of(&container, "sleeps.sh", times(HOUR, HOUR));
        pool.wake();
        let (mut stream, _) = pool.accept();
        container.uses(CEILING);
        wait_for_room(&pool, false);
        // Being started, then ready.
        pool.wake();
        let id = FIRST.to_wire().unwrap();
        say_hello(&mut stream, frame::HelloStatus::Ok, id, "").unwrap();
        assert_eq!(read_grant(&mut stream).unwrap().max_bytes, 0);
        let list = frame::read_ts_to_rust_frame(&mut stream).unwrap();
        answer_list(&mut stream, list.payload).unwrap();
        let ready = pool.events.recv_timeout(TIMEOUT).unwrap();
        let ChildEvent::Ready { id: FIRST, pid } = ready else {
            panic!("expected Ready, got {ready:?}");
        };
        pool.wake();
        let other = || pool.real.wake("another key");
        assert_eq!(other(), Err(WakeError::NoMemory));
        assert!(matches!(pool.real.wake(""), Err(WakeError::BadKey(_))));
        // What holds for good is said first.
        pool.layout.next_incarnation().unwrap();
        drop(stream);
        let taken = pool.events.recv_timeout(TIMEOUT);
        // SAFETY: plain syscall; nobody has reaped the child.
        unsafe { libc::kill(i32::try_from(pid).unwrap(), libc::SIGKILL) };
        assert_eq!(taken, Ok(ChildEvent::TakenOver));
        assert_eq!(other(), Err(WakeError::TakenOver));
    }

    #[test]
    fn a_full_pool_says_so_also_without_room() {
        let container = Container::new(CEILING);
        let (dir, tx) = (TempDir::new("fullness"), channel().0);
        let (layout, binary) = (Layout::new(&dir.0), script("sleeps.sh"));
        let (limits, times) = (PoolLimits { max_children: 1 }, times(HOUR, HOUR));
        let memory = container.reader();
        let pool = crate::Pool::start_with(layout, binary, limits, tx, times, memory).unwrap();
        pool.wake(KEY).unwrap();
        container.uses(CEILING);
        wait_until("no room", || !pool.has_room());
        assert_eq!(pool.wake("another key"), Err(WakeError::Full));
    }

    fn refused_for_memory(n: u64) -> ChildGone {
        let id = ChildId { incarnation: 1, n };
        ChildGone {
            crash: CrashFile::Missing,
            ..left_over(id, GoneCause::NoRoom, Culprit::False)
        }
    }

    #[test]
    fn a_start_after_the_wait_of_a_failure_needs_room_too_and_is_no_failure_without() {
        let container = Container::new(CEILING);
        let first_wait = Duration::from_secs(1);
        let pool = pool_of(&container, "exits.sh", times(HOUR, first_wait));
        pool.wake();
        assert_eq!(pool.gone().retry_in, Some(first_wait));
        pool.wake();
        container.uses(CEILING);
        assert_eq!(pool.gone(), refused_for_memory(2));
        assert!(!pool.layout.child_dir(SECOND).exists());
        // The key has no child, and nothing starts one.
        assert_eq!(pool.real.wake(KEY), Err(WakeError::NoMemory));
        quiet(&pool, TICK * 2);
        container.uses(0);
        wait_for_room(&pool, true);
        pool.wake();
        let gone = pool.gone();
        // The second failure, not the third.
        assert_eq!((gone.id.n, gone.retry_in), (3, Some(first_wait * 2)));
        pool.stop();
    }

    #[test]
    fn a_start_after_an_idle_end_needs_room_too() {
        let container = Container::new(CEILING);
        let pool = pool_of(
            &container,
            "sleeps.sh",
            PoolTimes {
                idle: IDLE,
                ..times(HOUR, HOUR)
            },
        );
        pool.wake();
        let (pool, mut stream) = ready_of(pool);
        std::thread::sleep(IDLE);
        push_idle(&mut stream, IDLE);
        assert!(drain_comes(&mut stream, TIMEOUT));
        pool.wake();
        container.uses(CEILING);
        wait_for_room(&pool, false);
        answer_drain(&mut stream, frame::DrainStatus::Drained);
        let drained = pool.events.recv_timeout(TIMEOUT);
        assert_eq!(drained, Ok(ChildEvent::Drained { id: FIRST }));
        assert_eq!(pool.gone().cause, GoneCause::Idle);
        assert_eq!(pool.gone(), refused_for_memory(2));
        assert_eq!(pool.real.wake(KEY), Err(WakeError::NoMemory));
        assert_eq!(pool.stop(), []);
    }

    #[test]
    fn the_reader_of_the_container_ends_with_the_pool() {
        let container = Container::new(CEILING);
        let (mut open, held) = (container.reader(), Arc::new(()));
        let of_reader = Arc::clone(&held);
        let memory = move || {
            let _ = &of_reader;
            open()
        };
        let dir = TempDir::new("reader");
        let incarnation = Layout::new(&dir.0).next_incarnation().unwrap();
        let pool = pool_on(dir, incarnation, "sleeps.sh", times(HOUR, HOUR), memory);
        pool.wake();
        wait_for(&pool.layout.child_dir(FIRST));
        assert_eq!(Arc::strong_count(&held), 2);
        pool.stop();
        assert_eq!(Arc::strong_count(&held), 1);
    }

    const LOGS_ONCE: &str = "ISO4_TEST_LOGS_ONCE";

    #[test]
    fn a_container_that_cannot_be_read_is_logged_once_and_so_is_its_end() {
        if std::env::var_os(LOGS_ONCE).is_none() {
            let name = "a_container_that_cannot_be_read_is_logged_once_and_so_is_its_end";
            let mut process = alone(name, LOGS_ONCE, Path::new(""));
            let mut log = String::new();
            let mut stderr = process.0.stderr.take().unwrap();
            stderr.read_to_string(&mut log).unwrap();
            assert!(process.0.wait().unwrap().success(), "{log}");
            let lines: Vec<&str> = log.lines().filter(|l| l.contains("container")).collect();
            let [begin, end, again] = lines[..] else {
                panic!("{log}");
            };
            assert!(begin.contains("cannot read") && begin.contains("memory.max"));
            assert!(end.contains("read again") && again.contains("cannot read"));
            return;
        }
        let container = Container::new(CEILING);
        container.cannot_be_read();
        let pool = pool_of(&container, "sleeps.sh", times(HOUR, HOUR));
        std::thread::sleep(TICK * 4);
        container.has_room_up_to(CEILING);
        wait_for_room(&pool, true);
        std::thread::sleep(TICK * 3);
        container.cannot_be_read();
        // The lines still have to be written, too.
        std::thread::sleep(TICK * 4);
        drop(pool);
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
    fn after_a_failure_a_wake_starts_the_next_child_once_the_wait_is_over() {
        let pool = pool("exits.sh", HOUR, Duration::from_millis(250));
        let mut earliest = Instant::now();
        for (n, wait) in [(1, 250), (2, 500), (3, 1000)] {
            let gone = pool.gone();
            assert!(Instant::now() >= earliest, "child {n} came too early");
            // Taken after the wait began: a little less is left.
            earliest = Instant::now() + Duration::from_millis(wait * 4 / 5);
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
            if n < 3 {
                pool.wake();
            }
        }
        // Without a wake nothing starts.
        let quiet = pool.events.recv_timeout(Duration::from_millis(2_500));
        assert_eq!(quiet, Err(RecvTimeoutError::Timeout));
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
            pool.wake();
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
    #[cfg(target_os = "linux")]
    fn a_child_whose_queue_is_full_is_killed_at_the_deadline() {
        let pool = pool("sleeps.sh", Duration::from_secs(3), HOUR);
        let queue = pool.dir.0.join("queue");
        let listener = UnixListener::bind(&queue).unwrap();
        // SAFETY: plain syscall; a second listen only shortens the queue.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let first = peer::connect(&queue).unwrap();
        wait_for(&pool.layout.child_dir(FIRST));
        std::fs::rename(&queue, pool.layout.socket(FIRST)).unwrap();
        let event = pool.events.recv_timeout(TIMEOUT);
        // Whoever waits for room in the queue goes on now.
        drop((listener, first));
        let Ok(ChildEvent::Gone(gone)) = event else {
            panic!("expected Gone, got {event:?}");
        };
        // Not that there was no socket: the full queue was met.
        let full = io::Error::from_raw_os_error(libc::EAGAIN);
        let cause = GoneCause::Handshake(format!("cannot connect: {full}"));
        assert_eq!(gone.cause, cause);
        pool.stop();
    }

    #[test]
    fn a_child_that_never_answers_is_killed_at_the_deadline() {
        let pool = pool("sleeps.sh", Duration::from_secs(3), HOUR);
        let (_silent, auth) = pool.accept();
        assert_eq!(auth.role, frame::PeerRole::Supervisor);
        assert_eq!(auth.incarnation, Some(1));
        assert_eq!(
            pool.gone().cause,
            GoneCause::Handshake("no answer in time".to_string())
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
            say_hello(&mut stream, status, id, "refused").unwrap();
            let gone = pool.gone();
            assert!(
                matches!(gone.cause, GoneCause::Handshake(_)),
                "{status:?}: {}",
                gone.cause
            );
            pool.stop();
        }
    }

    #[test]
    fn a_hello_of_another_version_is_told_apart() {
        let pool = pool("sleeps.sh", HOUR, HOUR);
        let (mut stream, _) = pool.accept();
        say_hello_of_another_version(&mut stream).unwrap();
        assert_eq!(pool.gone().cause, another_version());
        pool.stop();
    }

    /// A `sleeps.sh` child made ready by the test, and its connection.
    fn ready_pool() -> (Pool, UnixStream) {
        ready_pool_of("sleeps.sh", HOUR)
    }

    fn ready_pool_of(script: &str, first_wait: Duration) -> (Pool, UnixStream) {
        ready_of(pool(script, HOUR, first_wait))
    }

    fn ready_of(pool: Pool) -> (Pool, UnixStream) {
        let (mut stream, _) = pool.accept();
        let id = FIRST.to_wire().unwrap();
        say_hello(&mut stream, frame::HelloStatus::Ok, id, "").unwrap();
        let list = read_grant_then_list(&mut stream).unwrap();
        // Read, but not yet answered: the grant may not be in force.
        let early = pool.events.recv_timeout(Duration::from_millis(100));
        assert_eq!(early, Err(RecvTimeoutError::Timeout));
        answer_list(&mut stream, list).unwrap();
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
    fn nothing_after_a_broken_frame_is_read() {
        let (pool, mut stream) = ready_pool();
        // Its body holds stats with a stuck turn.
        let too_long = PUSH_MAX_LENGTH + 1;
        stream.write_all(&too_long.to_be_bytes()).unwrap();
        let stuck = TurnAge {
            age_ms: 60_000,
            wall_cap_ms: 1_000,
        };
        for _ in 0..20 {
            // Fails once the slot is through with the child.
            let _ = push(&mut stream, &[stuck]);
            std::thread::sleep(TICK);
        }
        assert_eq!(pool.gone().cause, GoneCause::ConnectionLost);
        pool.stop();
    }

    #[test]
    fn a_child_that_closes_its_connection_before_hello_failed_the_handshake() {
        let pool = pool("sleeps.sh", HOUR, HOUR);
        drop(pool.accept());
        let gone = pool.gone();
        let closed = GoneCause::Handshake("closed during the handshake".to_string());
        assert_eq!((gone.cause, gone.culprit), (closed, Culprit::False));
        pool.stop();
    }

    #[test]
    fn a_ready_child_never_waits_for_its_frames_to_be_read() {
        let (pool, mut stream) = ready_pool();
        stream.set_write_timeout(Some(TIMEOUT)).unwrap();
        // Far more than a socket buffers.
        for _ in 0..20_000 {
            push(&mut stream, &[TurnAge::default(); 100]).unwrap();
        }
        pool.stop();
    }

    fn push(stream: &mut UnixStream, turns: &[TurnAge]) -> io::Result<()> {
        let stats = frame::encode_stats_push_payload(&frame::StatsPush {
            turns: turns.to_vec(),
            ..Default::default()
        });
        frame::write_rust_to_ts_frame(stream, frame::RustToTsMessageType::StatsPush, &stats)
    }

    #[test]
    fn a_silent_child_is_aborted_and_replaced() {
        let (pool, mut stream) = ready_pool_of("aborts.sh", HOUR);
        let since = Instant::now();
        push(&mut stream, &[]).unwrap();
        // Frames that are no stats are no sign of life either.
        let mut noise = stream.try_clone().unwrap();
        let noise = std::thread::spawn(move || {
            let hello = frame::RustToTsMessageType::Hello;
            while frame::write_rust_to_ts_frame(&mut noise, hello, b"x").is_ok() {
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let gone = pool.gone();
        assert!(since.elapsed() >= Duration::from_secs(5));
        assert_eq!(gone.cause, GoneCause::Hung(Hang::Silent));
        assert_eq!(gone.culprit, Culprit::Unknown);
        assert_eq!(gone.crash, CrashFile::Untrusted(b"aborted\n".to_vec()));
        assert_eq!(gone.retry_in, Some(Duration::ZERO));
        pool.wake();
        let next = ChildId {
            incarnation: 1,
            n: 2,
        };
        let deadline = Instant::now() + TIMEOUT;
        while !pool.layout.child_dir(next).exists() {
            assert!(Instant::now() < deadline, "no next child");
            std::thread::sleep(CONNECT_POLL);
        }
        noise.join().unwrap();
        pool.stop();
    }

    #[test]
    fn a_silent_child_that_ignores_sigabrt_is_killed() {
        let since = Instant::now();
        let (pool, _stream) = ready_pool_of("ignores-abort.sh", HOUR);
        assert_eq!(pool.gone().cause, GoneCause::Hung(Hang::Silent));
        assert!(since.elapsed() >= Duration::from_secs(5) + EXIT_GRACE);
        pool.stop();
    }

    #[test]
    fn a_child_with_a_frozen_turn_is_aborted_though_it_pushes() {
        let (pool, mut stream) = ready_pool_of("aborts.sh", HOUR);
        let since = Instant::now();
        let gone = loop {
            let turn = TurnAge {
                age_ms: since.elapsed().as_millis() as u32,
                wall_cap_ms: 1_000,
            };
            // Fails once the slot is through with the child.
            let _ = push(&mut stream, &[TurnAge::default(), turn]);
            match pool.events.recv_timeout(Duration::from_millis(50)) {
                Ok(ChildEvent::Gone(gone)) => break gone,
                Ok(other) => panic!("expected Gone, got {other:?}"),
                Err(_) => assert!(since.elapsed() < TIMEOUT, "never caught"),
            }
        };
        let GoneCause::Hung(Hang::Turn(turn)) = gone.cause else {
            panic!("{gone:?}");
        };
        assert!(turn.age_ms > 3_000 && turn.wall_cap_ms == 1_000, "{turn:?}");
        assert_eq!(gone.crash, CrashFile::Untrusted(b"aborted\n".to_vec()));
        pool.stop();
    }

    /// Until the child, which stays, has got SIGABRT.
    fn wait_for_abort(pool: &Pool, id: ChildId) {
        let deadline = Instant::now() + TIMEOUT;
        while !pool.layout.child_dir(id).join("aborted").exists() {
            assert!(Instant::now() < deadline, "no SIGABRT");
            std::thread::sleep(CONNECT_POLL);
        }
    }

    #[test]
    fn a_stop_does_not_wait_for_a_child_that_ignores_sigabrt() {
        let (pool, stream) = ready_pool_of("ignores-abort.sh", HOUR);
        wait_for_abort(&pool, FIRST);
        let since = Instant::now();
        pool.stop();
        assert!(since.elapsed() < Duration::from_secs(1));
        drop(stream);

        let (pool, mut fakes) = restart(&["ignores sigabrt"], HOUR);
        wait_for_abort(&pool, pool.adopted().0);
        let since = Instant::now();
        pool.stop();
        assert!(since.elapsed() < Duration::from_secs(1));
        assert!(fakes[0].killed());
    }

    #[test]
    fn a_next_supervisor_can_take_over_while_a_stuck_child_may_still_end() {
        let (pool, mut fakes) = restart(&["ignores sigabrt"], HOUR);
        wait_for_abort(&pool, pool.adopted().0);
        let since = Instant::now();
        pool.layout.next_incarnation().unwrap();
        assert!(since.elapsed() < Duration::from_secs(1));
        let event = pool.events.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(event, ChildEvent::TakenOver);
        assert!(fakes[0].alive());
    }

    #[test]
    fn a_child_reaped_elsewhere_is_over() {
        let dir = TempDir::new("reaped");
        let mut running = Running {
            end: Arc::default(),
            process: Process::Own(Command::new("true").spawn().unwrap()),
            crash: None,
            activity: None,
            dir: ChildDir {
                path: dir.0.join("child"),
                keep: false,
            },
        };
        let pid = i32::try_from(running.pid()).unwrap();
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
    fn a_stop_ends_the_read_from_a_ready_child_at_once() {
        // One quick stop is enough: a loaded machine only makes one slower.
        let quick = (0..20).any(|_| {
            let (pool, _stream) = ready_pool();
            // The read has begun, and most of its time is left.
            std::thread::sleep(Duration::from_millis(5));
            let begun = Instant::now();
            pool.stop();
            begun.elapsed() < READ_POLL / 2
        });
        assert!(quick);
    }

    #[test]
    fn an_incarnation_too_high_for_the_wire_is_refused_at_the_start() {
        let dir = TempDir::new("high");
        std::fs::write(dir.0.join("incarnation"), format!("{}\n", u32::MAX)).unwrap();
        let layout = Layout::new(&dir.0);
        assert!(crate::Pool::start(layout, PathBuf::new(), LIMITS, channel().0).is_err());
    }

    #[test]
    fn a_key_no_child_can_be_started_with_is_refused() {
        let dir = TempDir::new("refused");
        let layout = Layout::new(&dir.0);
        let pool = crate::Pool::start(layout, PathBuf::new(), LIMITS, channel().0).unwrap();
        let longest = "k".repeat(frame::MAX_KEY_BYTES);
        for key in ["", "a\0b", &format!("{longest}k")] {
            assert!(matches!(pool.wake(key), Err(WakeError::BadKey(_))));
        }
        assert_eq!(pool.wake(&longest), Ok(()));
    }

    #[test]
    fn the_key_file_is_complete_when_the_child_starts() {
        // The script copies the file to its crash file, then its `--key`.
        let pool = pool("copies-key.sh", HOUR, HOUR);
        let mut seen = (KEY.len() as u32).to_be_bytes().to_vec();
        seen.extend(KEY.as_bytes());
        seen.resize(4 + frame::MAX_KEY_BYTES, 0);
        seen.extend(KEY.as_bytes());
        assert_eq!(pool.gone().crash, CrashFile::Untrusted(seen));
        pool.stop();
    }

    #[test]
    fn a_child_that_names_another_key_or_none_is_killed() {
        let cause = "the child does not name the key it was started with";
        let cause = GoneCause::Handshake(cause.to_string());
        for key in [Some("another key"), None] {
            let pool = pool("sleeps.sh", HOUR, HOUR);
            let (mut stream, _) = pool.accept();
            let id = FIRST.to_wire().unwrap();
            say_hello_with_key(&mut stream, frame::HelloStatus::Ok, id, "", key).unwrap();
            assert_eq!(pool.gone().cause, cause);
            pool.stop();
        }
        for mode in ["other key", "no key"] {
            let (pool, mut fakes) = restart(&[mode], HOUR);
            let gone = left_over(fakes[0].id, cause.clone(), Culprit::Unknown);
            assert_eq!(pool.gone(), gone);
            assert!(fakes[0].killed());
            pool.stop();
        }
        // The other way round.
        let dir = TempDir::new("named");
        let incarnation = Layout::new(&dir.0).next_incarnation().unwrap();
        let pool = pool_in(dir, incarnation, "sleeps.sh", times(HOUR, HOUR));
        pool.real.wake_without_key().unwrap();
        let (mut stream, _) = pool.accept();
        let id = FIRST.to_wire().unwrap();
        say_hello_with_key(&mut stream, frame::HelloStatus::Ok, id, "", Some(KEY)).unwrap();
        let event = pool.events.0.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(event.key, "");
        assert!(matches!(event.event, ChildEvent::Gone(gone) if gone.cause == cause));
    }

    #[test]
    fn a_stop_during_the_backoff_starts_no_further_child() {
        let pool = pool("exits.sh", HOUR, HOUR);
        assert_eq!(pool.gone().retry_in, Some(HOUR));
        pool.wake();
        assert_eq!(pool.stop(), []);
    }

    const FAKE_ID: &str = "ISO4_TEST_FAKE_ID";
    const FAKE_SOCKET: &str = "ISO4_TEST_FAKE_SOCKET";
    const FAKE_MODE: &str = "ISO4_TEST_FAKE_MODE";
    const FAKE_KEY: &str = "ISO4_TEST_FAKE_KEY";
    /// Set for a child of an earlier supervisor, not for one from `fake.sh`.
    const FAKE_LEFT: &str = "ISO4_TEST_FAKE_LEFT";

    /// Not a test: the process of a [`Fake`], in this binary.
    #[test]
    fn fake_child() {
        let Some(socket) = std::env::var_os(FAKE_SOCKET).map(PathBuf::from) else {
            return;
        };
        let id = std::env::var(FAKE_ID).unwrap().parse().unwrap();
        let mode = std::env::var(FAKE_MODE).unwrap();
        let own_key = std::env::var(FAKE_KEY).unwrap();
        let started = std::env::var_os(FAKE_LEFT).is_none();
        // Should the test die without killing this process.
        std::thread::spawn(|| {
            std::thread::sleep(TIMEOUT * 2);
            std::process::exit(1);
        });
        // A test that aborts it needs no core dump. With 0 one is still piped to
        // a program such as systemd-coredump, which holds up the end.
        let none = libc::rlimit {
            rlim_cur: 1,
            rlim_max: 1,
        };
        // SAFETY: `none` is valid for the call.
        let set = unsafe { libc::setrlimit(libc::RLIMIT_CORE, &raw const none) };
        assert_eq!(set, 0);
        let listener = UnixListener::bind(&socket).unwrap();
        let hang_up = socket.with_file_name("hang-up");
        let (mut connections, mut hung_up) = (0, false);
        let mut handshake = |stream: &mut UnixStream| -> io::Result<()> {
            frame::read_ts_to_rust_frame(stream)?;
            connections += 1;
            match mode.as_str() {
                "silent" => {}
                "mutes" if hung_up => {}
                "closes once" if connections == 1 => {
                    return Err(io::ErrorKind::ConnectionReset.into());
                }
                "drips" => {
                    // A frame that never gets whole.
                    stream.write_all(&1000u32.to_be_bytes())?;
                    loop {
                        stream.write_all(&[frame::RustToTsMessageType::Hello as u8])?;
                        std::thread::sleep(READ_POLL);
                    }
                }
                "hangs up" | "hangs up once" if mode == "hangs up" || connections == 1 => {
                    // First so that nothing can be written once `Hello` is there.
                    stream.shutdown(Shutdown::Read)?;
                    say_hello(stream, frame::HelloStatus::Ok, id, "")?;
                    // macOS refuses it if the other end has closed already.
                    let _ = stream.shutdown(Shutdown::Both);
                    return Err(io::ErrorKind::ConnectionReset.into());
                }
                "other version" => {
                    say_hello_of_another_version(stream)?;
                }
                "other key" | "no key" => {
                    let key = (mode == "other key").then_some("another key");
                    let status = frame::HelloStatus::Ok;
                    say_hello_with_key(stream, status, id, "", key)?;
                }
                _ => {
                    let status = frame::HelloStatus::Ok;
                    say_hello_with_key(stream, status, id, "", Some(&own_key))?;
                    let mut answer = read_grant_then_list(stream)?;
                    // A push may come before the answer.
                    let push = frame::RustToTsMessageType::StatsPush;
                    frame::write_rust_to_ts_frame(stream, push, &[0; 9])?;
                    if mode == "other request" {
                        answer[3] += 1;
                    }
                    answer_list(stream, answer)?;
                    // Asked again once the other children were looked at.
                    let once = matches!(mode.as_str(), "exits" | "answers once");
                    if !started && !once && !hung_up {
                        let list = read_grant_then_list(stream)?;
                        answer_list(stream, list)?;
                    }
                }
            }
            if mode == "idles" {
                // Then it reads no more, so nothing holds up its hanging up.
                loop {
                    push_idle(stream, HOUR);
                    if drain_comes(stream, TICK) {
                        break;
                    }
                }
                File::create(socket.with_file_name("asked")).unwrap();
            }
            if matches!(mode.as_str(), "answers" | "idles")
                || mode.ends_with(" once") && mode != "answers once"
                || mode == "mutes" && !hung_up
            {
                loop {
                    push(stream, &[])?;
                    if std::fs::exists(&hang_up)? {
                        hung_up = true;
                        stream.shutdown(Shutdown::Both)?;
                        std::fs::remove_file(&hang_up)?;
                        return Err(io::ErrorKind::ConnectionReset.into());
                    }
                    std::thread::sleep(TICK);
                }
            }
            Ok(())
        };
        // Like a real child it outlives a closed connection and takes the next.
        // Any other error ends it, which its test then sees.
        let mut stream = loop {
            let (mut stream, _) = listener.accept().unwrap();
            match handshake(&mut stream) {
                Ok(()) => break stream,
                Err(e) => assert!(
                    matches!(
                        e.kind(),
                        io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::BrokenPipe
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::NotConnected
                    ),
                    "{e}"
                ),
            }
        };
        match mode.as_str() {
            "leaves" => drop(stream),
            "exits" => return,
            "ignores sigabrt" => {
                static ABORTED: AtomicBool = AtomicBool::new(false);
                extern "C" fn note(_: libc::c_int) {
                    ABORTED.store(true, Ordering::Relaxed);
                }
                let handler = note as extern "C" fn(libc::c_int);
                // SAFETY: the handler only stores to an atomic.
                unsafe { libc::signal(libc::SIGABRT, handler as libc::sighandler_t) };
                while !ABORTED.load(Ordering::Relaxed) {
                    std::thread::sleep(CONNECT_POLL);
                }
                File::create(socket.with_file_name("aborted")).unwrap();
            }
            "freezes" => {
                let start = Instant::now();
                loop {
                    let turn = TurnAge {
                        age_ms: start.elapsed().as_millis() as u32,
                        wall_cap_ms: 100,
                    };
                    // Fails once the slot is through with it.
                    let _ = push(&mut stream, &[turn]);
                    std::thread::sleep(TICK);
                }
            }
            _ => {}
        }
        // Until killed.
        loop {
            std::thread::park();
        }
    }

    /// Lets a step of the handshake with the child of this directory fail as if
    /// the system had no memory, once: the one after `skip` others.
    fn refuse_later(dir: &Path, skip: usize) {
        std::fs::write(dir.join("refuse"), skip.to_string()).unwrap();
    }

    thread_local! {
        /// How far the clock of this thread's waits is ahead.
        static AHEAD: Cell<Duration> = const { Cell::new(Duration::ZERO) };
    }

    /// The clock of [`Clock`].
    pub(super) fn now() -> Instant {
        Instant::now() + AHEAD.get()
    }

    /// Lets the supervisor's thread stand still for longer than any wait at each
    /// `x` of `when`, which has one character per step of the handshake with the
    /// child of this directory, per try to `reach` it, or per read while it is
    /// ready (`watch`), or once its connection is `closed`. At an `h` the child
    /// hangs up meanwhile.
    fn stand_still_later(dir: &Path, at: &str, when: &str) {
        let new = dir.join("stands.tmp");
        std::fs::write(&new, when).unwrap();
        std::fs::rename(new, dir.join(format!("stands-{at}"))).unwrap();
    }

    pub(super) fn stand_still(dir: &Path, at: &str) {
        let path = dir.join(format!("stands-{at}"));
        let Ok(when) = std::fs::read_to_string(&path) else {
            return;
        };
        if when.starts_with('h') {
            hang_up(dir);
        }
        if when.starts_with(['x', 'h']) {
            AHEAD.set(AHEAD.get() + HOUR * 2);
        }
        match &when[1..] {
            "" => std::fs::remove_file(&path).unwrap(),
            rest => stand_still_later(dir, at, rest),
        }
    }

    /// Lets the [`Fake`] of this directory, in the mode `answers`, `idles` or
    /// `mutes`, hang up, and waits until it has.
    fn hang_up(dir: &Path) {
        let path = dir.join("hang-up");
        File::create(&path).unwrap();
        let deadline = Instant::now() + TIMEOUT;
        while path.exists() {
            assert!(Instant::now() < deadline, "it never hung up");
            std::thread::sleep(CONNECT_POLL);
        }
    }

    pub(super) fn refuse_step(dir: &Path) -> io::Result<()> {
        stand_still(dir, "step");
        let path = dir.join("refuse");
        let Ok(skip) = std::fs::read_to_string(&path) else {
            return Ok(());
        };
        match skip.parse::<usize>().unwrap().checked_sub(1) {
            Some(skip) => refuse_later(dir, skip),
            None => {
                std::fs::remove_file(&path).unwrap();
                return Err(no_memory());
            }
        }
        Ok(())
    }

    fn no_memory() -> io::Error {
        io::Error::from_raw_os_error(libc::ENOBUFS)
    }

    /// The directory of a child of an earlier supervisor, with its key file and
    /// no other: it was never started.
    fn child_dir(layout: &Layout, id: ChildId) -> PathBuf {
        child_dir_of(layout, id, KEY)
    }

    fn child_dir_of(layout: &Layout, id: ChildId, key: &str) -> PathBuf {
        let dir = layout.create_child_dir(id).unwrap();
        layout.write_key(id, key).unwrap();
        dir
    }

    /// A live child of an earlier supervisor, in its own directory.
    struct Fake {
        id: ChildId,
        process: Child,
    }

    impl Fake {
        fn start(layout: &Layout, incarnation: &mut Incarnation, mode: &str) -> Self {
            let fake = Self::start_of(layout, incarnation, mode, KEY);
            fake.wait_until_it_listens(layout);
            fake
        }

        fn start_of(layout: &Layout, incarnation: &mut Incarnation, mode: &str, key: &str) -> Self {
            let id = incarnation.next_child().unwrap();
            child_dir_of(layout, id, key);
            let lock = layout.take_lock(id).unwrap();
            File::create(layout.crash(id)).unwrap();
            let process = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "slot::tests::fake_child"])
                .env(FAKE_ID, id.to_wire().unwrap().to_string())
                .env(FAKE_SOCKET, layout.socket(id))
                .env(FAKE_MODE, mode)
                .env(FAKE_KEY, key)
                .env(FAKE_LEFT, "")
                .stdin(lock)
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            Self { id, process }
        }

        fn wait_until_it_listens(&self, layout: &Layout) {
            let deadline = Instant::now() + TIMEOUT;
            while !layout.socket(self.id).exists() {
                assert!(Instant::now() < deadline, "the fake child never listened");
                std::thread::sleep(CONNECT_POLL);
            }
        }

        /// Waits: a killed process is a zombie before its last threads end.
        fn killed(&mut self) -> bool {
            let deadline = Instant::now() + TIMEOUT;
            while self.alive() && Instant::now() < deadline {
                std::thread::sleep(CONNECT_POLL);
            }
            let status = self.process.try_wait().unwrap();
            status == Some(ExitStatus::from_raw(libc::SIGKILL))
        }

        fn aborted(&mut self) -> bool {
            let status = self.process.wait().unwrap();
            status.signal() == Some(libc::SIGABRT)
        }

        fn alive(&mut self) -> bool {
            self.process.try_wait().unwrap().is_none()
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = self.process.kill();
            let status = self.process.wait();
            // How the test harness ends after a panic.
            let failed = status.is_ok_and(|status| status.code() == Some(101));
            assert!(!failed || std::thread::panicking(), "the stand-in failed");
        }
    }

    /// Starts a pool over a directory where children of incarnation 1 run, one
    /// per mode, oldest first.
    fn restart(modes: &[&str], handshake_deadline: Duration) -> (Pool, Vec<Fake>) {
        restart_in(TempDir::new("restart"), modes, handshake_deadline)
    }

    fn restart_in(dir: TempDir, modes: &[&str], handshake_deadline: Duration) -> (Pool, Vec<Fake>) {
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let fakes = modes
            .iter()
            .map(|mode| Fake::start(&layout, &mut first, mode))
            .collect();
        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "sleeps.sh", times(handshake_deadline, HOUR));
        (pool, fakes)
    }

    impl Pool {
        fn blocked(&self) -> ChildId {
            match self.events.recv_timeout(TIMEOUT).unwrap() {
                ChildEvent::Blocked { id } => id,
                other => panic!("expected Blocked, got {other:?}"),
            }
        }

        fn adopted(&self) -> (ChildId, u32, Vec<frame::HeldPrefix>) {
            match self.events.recv_timeout(TIMEOUT).unwrap() {
                ChildEvent::Adopted { id, pid, prefixes } => (id, pid, prefixes),
                other => panic!("expected Adopted, got {other:?}"),
            }
        }
    }

    /// A child killed at the start and not adopted.
    fn left_over(id: ChildId, cause: GoneCause, culprit: Culprit) -> ChildGone {
        ChildGone {
            id,
            cause,
            culprit,
            crash: CrashFile::Empty,
            retry_in: None,
        }
    }

    #[test]
    fn a_restart_adopts_the_newest_child_and_ends_the_other() {
        let (pool, mut fakes) = restart(&["answers", "answers"], HOUR);
        let surplus = left_over(fakes[0].id, GoneCause::Surplus, Culprit::False);
        assert_eq!(pool.gone(), surplus);
        assert!(fakes[0].killed());
        assert!(!pool.layout.child_dir(fakes[0].id).exists());

        let (id, pid, prefixes) = pool.adopted();
        assert_eq!((id, pid), (fakes[1].id, fakes[1].process.id()));
        let prefix = frame::HeldPrefix {
            id: "p".to_string(),
            hash: [7; 16],
            broken: false,
            memory_mb: 64,
            hard_memory_mb: 87,
        };
        assert_eq!(prefixes, [prefix]);
        assert!(fakes[1].alive());

        // The surplus child did not count: this is the first wait.
        fakes[1].process.kill().unwrap();
        let gone = pool.gone();
        assert_eq!(gone.cause, GoneCause::ReapedElsewhere);
        assert_eq!(gone.culprit, Culprit::Unknown);
        assert_eq!(gone.retry_in, Some(Duration::ZERO));
        pool.stop();
    }

    #[test]
    fn an_older_child_is_adopted_if_the_newest_does_not_answer() {
        // Long enough for the older one to answer on a busy machine.
        let (pool, mut fakes) = restart(&["answers", "silent"], Duration::from_secs(3));
        let surplus = left_over(fakes[1].id, GoneCause::Surplus, Culprit::False);
        assert_eq!(pool.gone(), surplus);
        assert!(fakes[1].killed());
        assert_eq!(pool.adopted().0, fakes[0].id);
        assert!(fakes[0].alive());
        pool.stop();
        assert!(fakes[0].killed(), "a stop ends the adopted child");
    }

    #[test]
    fn children_that_cannot_be_adopted_are_killed_and_a_new_one_starts() {
        let modes = ["silent", "other version"];
        let (pool, mut fakes) = restart(&modes, Duration::from_secs(3));
        // Noted: the adoption still runs.
        pool.wake();
        for (n, cause) in [
            (1, another_version()),
            (0, GoneCause::Handshake("no answer in time".to_string())),
        ] {
            assert_eq!(pool.gone(), left_over(fakes[n].id, cause, Culprit::Unknown));
            assert!(fakes[n].killed());
        }
        // The new child never listens, and its failure is the first one.
        let gone = pool.gone();
        assert_eq!(gone.id.to_string(), "2.1");
        assert_eq!(gone.retry_in, Some(HOUR));
        pool.stop();
    }

    /// No wait runs out, and a wake looks at a blocked key at once.
    const AT_ONCE: PoolTimes = PoolTimes {
        idle: HOUR,
        handshake: HOUR,
        first_wait: HOUR,
        look_again: Duration::ZERO,
    };

    /// A directory whose socket this process listens on itself: its own pid comes
    /// back, so it is neither adopted nor ended.
    fn unclear(layout: &Layout, incarnation: &mut Incarnation) -> Lone {
        let id = incarnation.next_child().unwrap();
        child_dir(layout, id);
        (id, UnixListener::bind(layout.socket(id)).unwrap())
    }

    /// Nothing is served or started beside a process that may still run.
    #[test]
    fn a_child_that_could_be_adopted_waits_until_the_other_old_one_is_gone() {
        for unclear_first in [false, true] {
            let dir = TempDir::new("unconfirmed");
            let layout = Layout::new(&dir.0);
            let mut first = layout.next_incarnation().unwrap();
            let mut other = unclear_first.then(|| unclear(&layout, &mut first));
            let mut fake = Fake::start(&layout, &mut first, "answers");
            let other = other.take().unwrap_or_else(|| unclear(&layout, &mut first));
            let second = layout.next_incarnation().unwrap();
            let pool = pool_in(dir, second, "sleeps.sh", AT_ONCE);
            let oldest = other.0.min(fake.id);
            assert_eq!(pool.blocked(), oldest);
            // A wake changes nothing.
            pool.wake();
            assert_eq!(pool.blocked(), oldest);
            assert!(fake.alive());
            assert_eq!(layout.children().unwrap().len(), 2);

            drop(other.1);
            pool.wake();
            assert_eq!(pool.gone().id, other.0);
            let (id, pid, _) = pool.adopted();
            assert_eq!((id, pid), (fake.id, fake.process.id()));
            quiet(&pool, TICK);
            assert_eq!(layout.children().unwrap(), [fake.id]);
            pool.stop();
        }
    }

    #[test]
    fn a_key_runs_again_once_the_child_it_could_have_adopted_is_gone_too() {
        let dir = TempDir::new("bothgone");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let other = unclear(&layout, &mut first);
        let mut fake = Fake::start(&layout, &mut first, "answers");
        let second = layout.next_incarnation().unwrap();
        let times = PoolTimes {
            look_again: Duration::from_secs(2),
            ..AT_ONCE
        };
        let pool = pool_in(dir, second, "exits.sh", times);
        assert_eq!(pool.blocked(), other.0);
        assert_eq!(pool.real.wake(KEY), Err(WakeError::Blocked));
        fake.process.kill().unwrap();
        fake.process.wait().unwrap();
        std::thread::sleep(times.look_again);
        pool.wake();
        assert_eq!(pool.gone().id, fake.id);
        assert_eq!(pool.blocked(), other.0);
        assert_eq!(pool.real.wake(KEY), Err(WakeError::Blocked));
        drop(other.1);
        std::thread::sleep(times.look_again);
        pool.wake();
        assert_eq!(pool.gone().id, other.0);
        assert_eq!(pool.gone().id.to_string(), "2.1");
        pool.stop();
    }

    #[test]
    fn a_stop_ends_a_child_that_waits_for_another_old_one() {
        let dir = TempDir::new("waits");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let other = unclear(&layout, &mut first);
        let mut fake = Fake::start(&layout, &mut first, "answers");
        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "sleeps.sh", AT_ONCE);
        assert_eq!(pool.blocked(), other.0);
        drop(pool.real);
        assert!(fake.killed());
        assert!(layout.socket(other.0).exists());
        let sent: Vec<ChildEvent> = pool.events.iter().collect();
        let stopped = left_over(fake.id, GoneCause::Stopped, Culprit::False);
        assert_eq!(sent, [ChildEvent::Gone(stopped)]);
    }

    #[test]
    fn a_stop_during_a_look_also_ends_a_child_left_earlier_in_it() {
        let dir = TempDir::new("stoplook");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        // Looks like a child still starting: the look lasts until the stop.
        let starting = first.next_child().unwrap();
        child_dir(&layout, starting);
        let _lock = layout.take_lock(starting).unwrap();
        let mut fake = Fake::start(&layout, &mut first, "answers");
        let path = layout.child_dir(fake.id);
        refuse_later(&path, AUTHENTICATE);
        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "sleeps.sh", AT_ONCE);
        wait_until("it was never refused", || !path.join("refuse").exists());
        quiet(&pool, TICK);
        assert!(fake.alive());
        drop(pool.real);
        assert!(fake.killed());
        assert_eq!(layout.children().unwrap(), [starting]);
        let sent: Vec<ChildEvent> = pool.events.iter().collect();
        let stopped = left_over(fake.id, GoneCause::Stopped, Culprit::False);
        assert_eq!(sent, [ChildEvent::Gone(stopped)]);
    }

    /// As a supervisor that stands still while it takes the next incarnation.
    fn starting_supervisor(dir: &Path) -> File {
        let lock = File::open(dir.join("incarnation.lock")).unwrap();
        lock.lock().unwrap();
        lock
    }

    #[test]
    fn a_supervisor_that_stands_still_while_it_starts_holds_up_no_stop() {
        // With a child in service, and with one to be started.
        for serves in [true, false] {
            let dir = TempDir::new("held");
            let layout = Layout::new(&dir.0);
            let mut first = layout.next_incarnation().unwrap();
            let mut fake = serves.then(|| Fake::start(&layout, &mut first, "answers"));
            let second = layout.next_incarnation().unwrap();
            let pool = pool_in(dir, second, "sleeps.sh", AT_ONCE);
            if let Some(fake) = &fake {
                assert_eq!(pool.adopted().0, fake.id);
            }
            let lock = starting_supervisor(&pool.dir.0);
            if !serves {
                pool.wake();
                quiet(&pool, TICK);
            }
            let (tx, stopped) = channel();
            let real = pool.real;
            std::thread::spawn(move || {
                drop(real);
                let _ = tx.send(());
            });
            assert_eq!(stopped.recv_timeout(TIMEOUT), Ok(()));
            // It may be the other one's by now.
            assert!(fake.as_mut().is_none_or(Fake::alive));
            assert_eq!(pool.events.iter().count(), 0);
            assert_eq!(layout.children().unwrap().len(), usize::from(serves));
            drop(lock);
        }
    }

    #[test]
    fn a_child_starts_once_the_directory_is_free_and_fails_if_it_stays_held() {
        for stays in [false, true] {
            let dir = TempDir::new("free");
            let incarnation = Layout::new(&dir.0).next_incarnation().unwrap();
            let pool = pool_in(dir, incarnation, "exits.sh", AT_ONCE);
            let lock = starting_supervisor(&pool.dir.0);
            pool.wake();
            quiet(&pool, TICK);
            if !stays {
                drop(lock.unlock());
            }
            let gone = pool.gone();
            assert_eq!(gone.id, FIRST);
            let spawn = matches!(gone.cause, GoneCause::Spawn(_));
            assert_eq!(spawn, stays, "{gone:?}");
            drop(lock);
            pool.stop();
        }
    }

    /// A process that ends while another one is waited for does not count.
    #[test]
    fn what_ends_during_the_last_waits_of_a_look_is_not_left() {
        let dir = TempDir::new("lastwaits");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        // Killed at an earlier look, but their locks are held: each is waited for.
        let (mut old, mut locks) = (Vec::new(), Vec::new());
        for _ in 0..8 {
            let id = first.next_child().unwrap();
            let path = child_dir(&layout, id);
            locks.push(layout.take_lock(id).unwrap());
            let peer = Peer::from_parts(std::process::id(), 1).unwrap();
            let stuck = Stuck {
                running: Running {
                    end: Arc::default(),
                    process: Process::Adopted(peer),
                    crash: None,
                    activity: None,
                    dir: ChildDir { path, keep: true },
                },
                cause: GoneCause::ConnectionLost,
                culprit: Culprit::Unknown,
            };
            old.push(Old {
                stuck: Some(stuck),
                ..Old::new(id)
            });
        }
        let stuck: Vec<ChildId> = old.iter().map(Old::id).collect();
        // Newer, so looked at first.
        let (other, listener) = unclear(&layout, &mut first);
        old.push(Old::new(other));
        let second = layout.next_incarnation().unwrap();
        let (binary, times) = (PathBuf::new(), AT_ONCE);
        let shared = Shared::new(second, layout, binary, LIMITS, channel().0, times).unwrap();
        let (_stop, stopped) = channel();
        let keeper = Keeper::new(Arc::new(shared), KEY.to_string(), stopped, Arc::default());
        let look = std::thread::spawn(move || {
            let (adopted, left) = keeper.adopt(old, &mut 0).unwrap();
            assert!(adopted.is_none());
            left.iter().map(Old::id).collect::<Vec<_>>()
        });
        accept(&listener);
        // The waits take 2 s.
        std::thread::sleep(TICK);
        drop(listener);
        let mut left = look.join().unwrap();
        left.sort_unstable();
        assert_eq!(left, stuck);
    }

    /// It holds its lock and has no socket and no `process` file, so it cannot be
    /// ended, or it has survived SIGKILL as far as the lock shows.
    #[test]
    fn a_child_that_cannot_be_ended_keeps_the_other_from_being_adopted() {
        // Named by its file it is killed, but the lock stays held.
        for survives in [false, true] {
            let (dir, layout, mut process, id) = deaf("both", false, |layout, id, peer, here| {
                if survives {
                    layout.write_process(id, &peer, &here).unwrap();
                }
            });
            let lock = File::open(layout.lock(id)).unwrap();
            lock.lock().unwrap();
            // Of a later supervisor, so newer.
            let mut first = layout.next_incarnation().unwrap();
            let mut fake = Fake::start(&layout, &mut first, "answers");
            let next = layout.next_incarnation().unwrap();
            let times = PoolTimes {
                handshake: Duration::from_secs(3),
                ..AT_ONCE
            };
            let pool = pool_in(dir, next, "sleeps.sh", times);
            for look in 0..2 {
                assert_eq!(pool.blocked(), id, "look {look}");
                assert!(fake.alive());
                assert_eq!(layout.children().unwrap(), [id, fake.id]);
                let signalled = process.0.try_wait().unwrap().is_some();
                assert_eq!(signalled, survives);
                if look == 1 {
                    // Gone now, both ways.
                    drop(lock.unlock());
                    let _ = process.0.kill();
                    process.0.wait().unwrap();
                }
                pool.wake();
            }
            assert_eq!(pool.gone().id, id);
            let (adopted, pid, _) = pool.adopted();
            assert_eq!((adopted, pid), (fake.id, fake.process.id()));
            pool.stop();
        }
    }

    #[test]
    fn a_left_child_is_no_surplus_once_the_chosen_one_is_gone() {
        // Named by its file it is killed, but it is waited for: its lock is held.
        let (dir, layout, mut slow, id) = deaf("chosen", false, |layout, id, peer, here| {
            layout.write_process(id, &peer, &here).unwrap();
        });
        let lock = File::open(layout.lock(id)).unwrap();
        lock.lock().unwrap();
        let mut first = layout.next_incarnation().unwrap();
        let mut chosen = Fake::start(&layout, &mut first, "answers");
        let mut refused = Fake::start(&layout, &mut first, "answers");
        refuse_later(&layout.child_dir(refused.id), AUTHENTICATE);
        let next = layout.next_incarnation().unwrap();
        let times = PoolTimes {
            handshake: Duration::from_secs(3),
            ..AT_ONCE
        };
        let pool = pool_in(dir, next, "sleeps.sh", times);
        // Looked at last and ended first, so the other one is chosen by now.
        assert_eq!(slow.0.wait().unwrap().signal(), Some(libc::SIGKILL));
        chosen.process.kill().unwrap();
        chosen.process.wait().unwrap();
        drop(lock.unlock());
        assert_eq!(pool.gone().id, id);
        let cause = GoneCause::ReapedElsewhere;
        assert_eq!(pool.gone(), left_over(chosen.id, cause, Culprit::Unknown));
        assert_eq!(pool.blocked(), refused.id);
        assert!(refused.alive());
        pool.wake();
        assert_eq!(pool.adopted().0, refused.id);
        pool.stop();
    }

    #[test]
    fn the_last_look_at_a_process_that_could_not_be_ended_sends_no_signal() {
        let (_dir, layout, mut process, id) = deaf("lastlook", false, |_, _, _, _| {});
        let second = layout.next_incarnation().unwrap();
        let (binary, times) = (PathBuf::new(), AT_ONCE);
        let of_pool = layout.clone();
        let shared = Shared::new(second, of_pool, binary, LIMITS, channel().0, times).unwrap();
        let (_stop, stopped) = channel();
        let keeper = Keeper::new(Arc::new(shared), KEY.to_string(), stopped, Arc::default());
        let peer = Peer::of_child(process.0.id()).unwrap().unwrap();
        let mut old = Old {
            stuck: Some(Stuck {
                running: Running {
                    end: Arc::default(),
                    process: Process::Adopted(peer),
                    crash: None,
                    activity: None,
                    dir: ChildDir {
                        path: layout.child_dir(id),
                        keep: true,
                    },
                },
                cause: GoneCause::ConnectionLost,
                culprit: Culprit::Unknown,
            }),
            ..Old::new(id)
        };
        assert_eq!(keeper.is_gone(&mut old, None), Some(false));
        std::thread::sleep(TICK);
        assert!(process.0.try_wait().unwrap().is_none(), "it got a signal");
        // Another supervisor's from here on.
        layout.next_incarnation().unwrap();
        assert_eq!(keeper.is_gone(&mut old, None), None);
        assert!(layout.child_dir(id).exists());
    }

    #[test]
    fn a_process_that_is_gone_by_the_end_of_the_look_blocks_nothing() {
        let dir = TempDir::new("byend");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let mut fake = Fake::start(&layout, &mut first, "answers");
        // The look at this one lasts until its socket is back.
        let (socket, away) = (layout.socket(fake.id), dir.0.join("away"));
        std::fs::rename(&socket, &away).unwrap();
        let (other, listener) = unclear(&layout, &mut first);
        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "sleeps.sh", AT_ONCE);
        // Newer, so looked at first; it cannot be judged from here on.
        accept(&listener);
        drop(listener);
        std::fs::rename(&away, &socket).unwrap();
        assert_eq!(pool.gone().id, other);
        assert_eq!(pool.adopted().0, fake.id);
        assert!(fake.alive());
        pool.stop();
    }

    #[test]
    fn an_adopted_child_that_closes_its_connection_but_stays_is_killed() {
        let (pool, mut fakes) = restart(&["leaves"], HOUR);
        assert_eq!(pool.adopted().0, fakes[0].id);
        assert_eq!(pool.gone().cause, GoneCause::ConnectionLost);
        assert!(fakes[0].killed());
        pool.stop();
    }

    #[test]
    fn a_child_that_hung_up_before_the_handshake_has_closed_it() {
        let dir = TempDir::new("hungup");
        let layout = Layout::new(&dir.0);
        let incarnation = layout.next_incarnation().unwrap();
        let path = child_dir(&layout, FIRST);
        let soon = Duration::from_millis(50);
        let times = PoolTimes {
            handshake: soon,
            ..AT_ONCE
        };
        let shared = Shared::new(
            incarnation,
            layout,
            PathBuf::new(),
            LIMITS,
            channel().0,
            times,
        )
        .unwrap();
        let (_stop, stopped) = channel();
        let keeper = Keeper::new(Arc::new(shared), KEY.to_string(), stopped, Arc::default());
        let mut running = Running {
            end: Arc::default(),
            process: Process::Own(Command::new("sleep").arg("60").spawn().unwrap()),
            crash: None,
            activity: None,
            dir: ChildDir { path, keep: false },
        };
        let (stream, child) = UnixStream::pair().unwrap();
        drop(child);
        let wait = keeper.patience(0);
        let failed = keeper.authenticate(FIRST, &mut running, &stream, &wait);
        let closed = GoneCause::Handshake("closed during the handshake".to_string());
        assert!(
            matches!(&failed, Err(Failed::Child(cause)) if *cause == closed),
            "{failed:?}"
        );
        let not_connected = || Err::<(), _>(io::ErrorKind::NotConnected.into());
        let failed = keeper.step(&mut running, &wait, not_connected);
        assert!(
            matches!(&failed, Err(Failed::Child(cause)) if *cause == closed),
            "{failed:?}"
        );
        if let Process::Own(sleep) = &mut running.process {
            sleep.kill().unwrap();
            sleep.wait().unwrap();
        }
    }

    #[test]
    fn an_adopted_child_that_hangs_up_during_the_handshake_is_killed() {
        let (pool, mut fakes) = restart(&["hangs up"], HOUR);
        let cause = GoneCause::Handshake("closed during the handshake".to_string());
        assert_eq!(pool.gone(), left_over(fakes[0].id, cause, Culprit::Unknown));
        assert!(fakes[0].killed());
        pool.stop();
    }

    /// The steps up to a new child's readiness: the read timeout, the random
    /// bytes, `Authenticate`, the expected id, the grant, `ListPrefixes`. The
    /// last two come once more after an adoption.
    const AUTHENTICATE: usize = 2;
    const GRANT: usize = 4;
    const STEPS: usize = 8;

    /// A pool with children of an earlier supervisor that answer. `trouble` gets
    /// the directory of the newest.
    fn restart_with(older: usize, trouble: impl FnOnce(&Path)) -> (Pool, Vec<Fake>) {
        let dir = TempDir::new("refused");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let fakes: Vec<Fake> = (0..=older)
            .map(|_| Fake::start(&layout, &mut first, "answers"))
            .collect();
        trouble(&layout.child_dir(fakes[older].id));
        let second = layout.next_incarnation().unwrap();
        (pool_in(dir, second, "sleeps.sh", AT_ONCE), fakes)
    }

    /// A child directory whose socket this process listens on.
    type Lone = (ChildId, UnixListener);

    #[test]
    fn an_error_of_the_supervisor_during_the_handshake_leaves_the_child() {
        for skip in 0..STEPS {
            let (pool, mut fakes) = restart_with(0, |dir| refuse_later(dir, skip));
            let fake = &mut fakes[0];
            // No `Gone` before it, nor before the adoption.
            assert_eq!(pool.blocked(), fake.id, "step {skip}");
            assert!(!pool.layout.child_dir(fake.id).join("refuse").exists());
            assert!(fake.alive());
            pool.wake();
            let (id, pid, _) = pool.adopted();
            assert_eq!((id, pid), (fake.id, fake.process.id()), "step {skip}");
            // Nothing counted as a failure: this is the first wait.
            fake.process.kill().unwrap();
            assert_eq!(pool.gone().retry_in, Some(Duration::ZERO), "step {skip}");
            pool.stop();
        }
    }

    #[test]
    fn a_child_left_after_an_error_of_the_supervisor_joins_the_others_that_are_left() {
        let dir = TempDir::new("joins");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let mut fake = Fake::start(&layout, &mut first, "answers");
        refuse_later(&layout.child_dir(fake.id), AUTHENTICATE);
        let (other, listener) = unclear(&layout, &mut first);
        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "sleeps.sh", AT_ONCE);
        // The oldest comes first.
        assert_eq!(pool.blocked(), fake.id);
        assert!(!layout.child_dir(fake.id).join("refuse").exists());
        assert!(fake.alive());
        drop(listener);
        pool.wake();
        assert_eq!(pool.gone().id, other);
        assert_eq!(pool.adopted().0, fake.id);
        pool.stop();
    }

    #[test]
    fn the_newest_is_surplus_if_an_error_of_the_supervisor_made_an_older_one_the_chosen() {
        let stands = UP_TO_HELLO.repeat(RESTARTS as usize + 1);
        let troubles: [&dyn Fn(&Path); 2] = [&|dir| refuse_later(dir, AUTHENTICATE), &|dir| {
            stand_still_later(dir, "step", &stands);
        }];
        for trouble in troubles {
            let (pool, mut fakes) = restart_with(1, trouble);
            let surplus = left_over(fakes[1].id, GoneCause::Surplus, Culprit::False);
            assert_eq!(pool.gone(), surplus);
            assert!(fakes[1].killed());
            assert_eq!(pool.adopted().0, fakes[0].id);
            assert!(fakes[0].alive());
            pool.stop();
        }
    }

    /// A standstill at every step before the first answer is waited for.
    const UP_TO_HELLO: &str = "xxx";

    #[test]
    fn a_standstill_of_the_supervisor_during_the_handshake_is_no_silence_of_the_child() {
        for skip in 0..STEPS {
            let (pool, mut fakes) = restart_with(0, |dir| {
                stand_still_later(dir, "step", &(".".repeat(skip) + "x"))
            });
            let fake = &mut fakes[0];
            let (id, pid, _) = pool.adopted();
            assert_eq!((id, pid), (fake.id, fake.process.id()), "step {skip}");
            assert!(!pool.layout.child_dir(id).join("stands-step").exists());
            quiet(&pool, TICK);
            assert!(fake.alive());
            pool.stop();
        }
    }

    #[test]
    fn after_too_many_standstills_a_child_counts_as_one_that_never_answers() {
        let restarts = RESTARTS as usize;
        // In each try up to the first answer, or once the others were looked at.
        let late = "......x.";
        assert_eq!(restarts + 1, 3, "three tries");
        let too_many = [
            UP_TO_HELLO.repeat(restarts + 1),
            late.repeat(restarts + 1),
            UP_TO_HELLO.to_string() + &late.repeat(restarts),
        ];
        let stand = |when: &str| restart_with(0, |dir| stand_still_later(dir, "step", when));
        for when in &too_many {
            // One less is allowed.
            let last = if when.ends_with(late) {
                late
            } else {
                UP_TO_HELLO
            };
            let (pool, fakes) = stand(when.strip_suffix(last).unwrap());
            assert_eq!(pool.adopted().0, fakes[0].id, "{when}");
            assert!(!pool
                .layout
                .child_dir(fakes[0].id)
                .join("stands-step")
                .exists());
            pool.stop();

            let (pool, mut fakes) = stand(when);
            let gone = pool.gone();
            assert_eq!(gone.id, fakes[0].id);
            assert_eq!((gone.cause, gone.culprit), (no_answer(), Culprit::Unknown));
            assert!(fakes[0].killed(), "{when}");
            pool.stop();
        }
    }

    fn no_answer() -> GoneCause {
        GoneCause::Handshake("no answer in time".to_string())
    }

    #[test]
    fn a_connection_closed_after_a_standstill_is_no_close_by_the_child() {
        // It closes before its answer, seen by a read, or by the write of a grant. A
        // standstill is 2 hours long: the first is within the time for the answer.
        for (mode, when, handshake) in [
            ("closes once", "x", HOUR * 3),
            ("closes once", "x", HOUR),
            ("hangs up once", "....x", HOUR),
        ] {
            let dir = TempDir::new("closes");
            let layout = Layout::new(&dir.0);
            let mut first = layout.next_incarnation().unwrap();
            let mut fake = Fake::start(&layout, &mut first, mode);
            stand_still_later(&layout.child_dir(fake.id), "step", when);
            let second = layout.next_incarnation().unwrap();
            let times = PoolTimes {
                handshake,
                ..AT_ONCE
            };
            let pool = pool_in(dir, second, "sleeps.sh", times);
            assert_eq!(pool.adopted().0, fake.id, "{mode}");
            assert!(fake.alive());
            pool.stop();
        }
    }

    #[test]
    fn a_child_that_closes_at_every_try_is_ended_whatever_the_supervisor_did() {
        for tries in [1, RESTARTS as usize + 1] {
            let dir = TempDir::new("closing");
            let layout = Layout::new(&dir.0);
            let mut first = layout.next_incarnation().unwrap();
            let mut fake = Fake::start(&layout, &mut first, "hangs up");
            // With one try the next has no standstill, else each has.
            let when = "....x".repeat(tries);
            stand_still_later(&layout.child_dir(fake.id), "step", &when);
            let second = layout.next_incarnation().unwrap();
            let pool = pool_in(dir, second, "sleeps.sh", AT_ONCE);
            let cause = GoneCause::Handshake("closed during the handshake".to_string());
            assert_eq!(pool.gone(), left_over(fake.id, cause, Culprit::Unknown));
            assert!(fake.killed());
            pool.stop();
        }
    }

    /// An adopted child in service in this mode, and its directory.
    fn in_service(mode: &str, times: PoolTimes) -> (Pool, Fake, PathBuf) {
        let dir = TempDir::new("service");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let fake = Fake::start(&layout, &mut first, mode);
        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "sleeps.sh", times);
        assert_eq!(pool.adopted().0, fake.id);
        let path = layout.child_dir(fake.id);
        (pool, fake, path)
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(CONNECT_POLL);
        }
    }

    fn wait_until_gone(path: &Path) {
        wait_until("a standstill never came", || !path.exists());
    }

    #[test]
    fn a_ready_child_that_hung_up_during_a_standstill_is_connected_again() {
        // With as many standstills on the way back as are allowed.
        for when in [".", &UP_TO_HELLO.repeat(RESTARTS as usize)] {
            let (pool, mut fake, path) = in_service("answers", AT_ONCE);
            for _ in 0..2 {
                // One more step shows that the handshake got further.
                stand_still_later(&path, "step", &format!("{when}....."));
                stand_still_later(&path, "watch", "h");
                wait_until_gone(&path.join("stands-step"));
                quiet(&pool, TICK * 2);
                assert!(fake.alive());
            }
            // In service, and a wake finds it so.
            pool.wake();
            quiet(&pool, TICK);
            hang_up(&path);
            assert_eq!(pool.gone().cause, GoneCause::ConnectionLost);
            assert!(fake.killed());
            pool.stop();
        }
    }

    #[test]
    fn a_wake_during_the_idle_end_counts_though_the_connection_is_made_anew() {
        // Much longer than the way back takes, which begins with that grace.
        let idle = EXIT_GRACE * 2;
        let (pool, mut fake, path) = in_service("idles", PoolTimes { idle, ..AT_ONCE });
        let asked = path.join("asked");
        wait_until("not asked to end", || asked.exists());
        std::fs::remove_file(&asked).unwrap();
        pool.wake();
        let since = Instant::now();
        stand_still_later(&path, "watch", "h");
        wait_until("not asked again", || asked.exists());
        assert!(since.elapsed() >= idle, "the wake was forgotten");
        hang_up(&path);
        assert_eq!(pool.gone().cause, GoneCause::ConnectionLost);
        assert!(fake.killed());
        pool.stop();
    }

    #[test]
    fn a_connection_lost_long_after_a_standstill_ends_the_child() {
        let (pool, mut fake, path) = in_service("answers", AT_ONCE);
        stand_still_later(&path, "watch", "x");
        wait_until_gone(&path.join("stands-watch"));
        quiet(&pool, TICK * 4);
        hang_up(&path);
        let gone = pool.gone();
        assert_eq!((gone.id, gone.cause), (fake.id, GoneCause::ConnectionLost));
        assert!(fake.killed());
        pool.stop();
    }

    #[test]
    fn a_standstill_after_the_close_does_not_excuse_it() {
        let (pool, mut fake, path) = in_service("answers", AT_ONCE);
        stand_still_later(&path, "closed", "x");
        hang_up(&path);
        assert_eq!(pool.gone().cause, GoneCause::ConnectionLost);
        assert!(!path.join("stands-closed").exists());
        assert!(fake.killed());
        pool.stop();

        // It closes when it has read `Authenticate`: seen by a read.
        let dir = TempDir::new("afterclose");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let mut fake = Fake::start(&layout, &mut first, "closes once");
        stand_still_later(&layout.child_dir(fake.id), "closed", "x");
        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "sleeps.sh", AT_ONCE);
        let cause = GoneCause::Handshake("closed during the handshake".to_string());
        assert_eq!(pool.gone(), left_over(fake.id, cause, Culprit::Unknown));
        assert!(fake.killed());
        pool.stop();
    }

    #[test]
    fn a_ready_child_that_cannot_be_connected_again_is_ended_in_bounded_time() {
        // Standstills in each of the three tries.
        let (pool, mut fake, path) = in_service("answers", AT_ONCE);
        stand_still_later(&path, "step", &UP_TO_HELLO.repeat(3));
        stand_still_later(&path, "watch", "h");
        let gone = pool.gone();
        assert_eq!((gone.id, gone.cause), (fake.id, no_answer()));
        assert_eq!(gone.retry_in, Some(Duration::ZERO));
        assert!(fake.killed());
        pool.stop();

        // Without one: one wait, not one for each try.
        let handshake = Duration::from_secs(3);
        let times = PoolTimes {
            handshake,
            ..AT_ONCE
        };
        let (pool, mut fake, path) = in_service("mutes", times);
        let since = Instant::now();
        stand_still_later(&path, "watch", "h");
        assert_eq!(pool.gone().cause, no_answer());
        let took = since.elapsed();
        assert!(
            took >= handshake && took < handshake * 2 + EXIT_GRACE,
            "{took:?}"
        );
        assert!(fake.killed());
        pool.stop();
    }

    #[test]
    fn after_a_standstill_the_child_of_a_newer_supervisor_is_left_alone() {
        let (pool, mut fake, path) = in_service("answers", AT_ONCE);
        pool.layout.next_incarnation().unwrap();
        // It would be used up by a handshake.
        stand_still_later(&path, "step", "..");
        stand_still_later(&path, "watch", "h");
        let event = pool.events.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(event, ChildEvent::TakenOver);
        drop(pool.real);
        assert!(fake.alive());
        assert_eq!(
            std::fs::read_to_string(path.join("stands-step")).unwrap(),
            ".."
        );
        assert!(path.join("key").exists() && path.join("sock").exists());
    }

    #[test]
    fn an_error_of_the_supervisor_on_the_way_back_leaves_the_child() {
        let (pool, mut fake, path) = in_service("answers", AT_ONCE);
        refuse_later(&path, AUTHENTICATE);
        stand_still_later(&path, "watch", "h");
        assert_eq!(pool.blocked(), fake.id);
        assert!(fake.alive());
        assert!(path.exists());
        drop(pool.real);
        assert!(fake.killed());
    }

    #[test]
    fn another_process_on_the_socket_is_not_taken_for_the_child() {
        let (pool, mut fake, path) = in_service("answers", AT_ONCE);
        let dir = TempDir::new("impostor");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let mut other = Fake::start(&layout, &mut first, "answers");
        std::fs::rename(layout.socket(other.id), path.join("sock")).unwrap();
        stand_still_later(&path, "watch", "h");
        let gone = pool.gone();
        let cause = GoneCause::Handshake("another process answers on its socket".to_string());
        assert_eq!((gone.id, gone.cause), (fake.id, cause));
        assert!(fake.killed());
        assert!(other.alive());
        pool.stop();
    }

    /// A pool with a ready child of its own for the key `answers-1`.
    fn own_child(name: &str) -> (crate::Pool, Receiver<PoolEvent>, TempDir, ChildId, i32) {
        let dir = TempDir::new(name);
        let exe = std::env::current_exe().unwrap();
        std::fs::write(dir.0.join("fake"), exe.to_str().unwrap()).unwrap();
        let (tx, events) = channel();
        let (layout, binary) = (Layout::new(&dir.0), script("fake.sh"));
        let pool = crate::Pool::start_with(layout, binary, LIMITS, tx, AT_ONCE, machine).unwrap();
        pool.wake("answers-1").unwrap();
        let ready = events.recv_timeout(TIMEOUT).unwrap().event;
        let ChildEvent::Ready { id, pid } = ready else {
            panic!("expected Ready, got {ready:?}");
        };
        (pool, events, dir, id, i32::try_from(pid).unwrap())
    }

    /// The pool started it, so its exit status is known also after that.
    #[test]
    fn a_child_connected_again_is_still_the_pools_own() {
        let (_pool, events, dir, id, pid) = own_child("own");
        let path = Layout::new(&dir.0).child_dir(id);
        stand_still_later(&path, "step", ".....");
        stand_still_later(&path, "watch", "h");
        wait_until_gone(&path.join("stands-step"));
        let quiet = events.recv_timeout(TICK * 2);
        assert_eq!(quiet, Err(RecvTimeoutError::Timeout));
        // SAFETY: plain syscall; the pool has not reaped the child.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        let gone = events.recv_timeout(TIMEOUT).unwrap().event;
        let killed = GoneCause::Exited(ExitStatus::from_raw(libc::SIGKILL));
        assert!(
            matches!(&gone, ChildEvent::Gone(gone) if gone.cause == killed),
            "{gone:?}"
        );
    }

    #[test]
    fn an_own_child_left_on_the_way_back_is_collected_and_a_stop_still_ends_it() {
        for stops in [false, true] {
            let (pool, events, dir, id, pid) = own_child("collected");
            let path = Layout::new(&dir.0).child_dir(id);
            refuse_later(&path, AUTHENTICATE);
            stand_still_later(&path, "watch", "h");
            let blocked = events.recv_timeout(TIMEOUT).unwrap().event;
            assert_eq!(blocked, ChildEvent::Blocked { id });
            // SAFETY: plain syscall that only looks, also for a zombie.
            let there = || unsafe { libc::kill(pid, 0) } == 0;
            assert!(there());
            let mut pool = Some(pool);
            if stops {
                pool = None;
            } else {
                // SAFETY: plain syscall; the child was just seen.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            wait_until("it is a zombie", || !there());
            if let Some(pool) = &pool {
                pool.wake("answers-1").unwrap();
            }
            let gone = events.recv_timeout(TIMEOUT).unwrap().event;
            assert!(matches!(&gone, ChildEvent::Gone(gone) if gone.id == id));
            if pool.is_some() {
                let next = events.recv_timeout(TIMEOUT).unwrap().event;
                assert!(matches!(next, ChildEvent::Ready { id: next, .. } if next != id));
            }
        }
    }

    #[test]
    fn a_standstill_before_the_child_listens_is_no_silence_either() {
        let too_many = RESTARTS as usize + 1;
        for stands in [1, too_many] {
            let dir = TempDir::new("unreached");
            let layout = Layout::new(&dir.0);
            let mut first = layout.next_incarnation().unwrap();
            let mut fake = Fake::start(&layout, &mut first, "answers");
            // Known to live: without a standstill it would be ended.
            let peer = Peer::of_child(fake.process.id()).unwrap().unwrap();
            let here = Place::here().unwrap();
            layout.write_process(fake.id, &peer, &here).unwrap();
            let (socket, away) = (layout.socket(fake.id), dir.0.join("away"));
            std::fs::rename(&socket, &away).unwrap();
            let path = layout.child_dir(fake.id);
            stand_still_later(&path, "reach", &"x".repeat(stands));
            let second = layout.next_incarnation().unwrap();
            let pool = pool_in(dir, second, "sleeps.sh", AT_ONCE);
            if stands == too_many {
                let gone = pool.gone();
                assert!(matches!(gone.cause, GoneCause::Handshake(_)), "{gone:?}");
                assert_eq!(gone.id, fake.id);
                assert!(fake.killed());
                std::fs::remove_file(&away).unwrap();
            } else {
                wait_until_gone(&path.join("stands-reach"));
                quiet(&pool, TICK);
                assert!(fake.alive());
                std::fs::rename(&away, &socket).unwrap();
                assert_eq!(pool.adopted().0, fake.id);
            }
            pool.stop();
        }
    }

    #[test]
    fn a_child_that_cannot_be_judged_gets_no_signal_after_too_many_standstills() {
        // Only its lock shows that it lives.
        let (dir, layout, mut process, id) = deaf("unjudged", true, |_, _, _, _| {});
        let stands = "x".repeat(RESTARTS as usize + 1);
        stand_still_later(&layout.child_dir(id), "reach", &stands);
        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "sleeps.sh", AT_ONCE);
        assert_eq!(pool.blocked(), id);
        assert!(process.0.try_wait().unwrap().is_none(), "it got a signal");
        drop(pool.real);
        assert!(process.0.try_wait().unwrap().is_none(), "it got a signal");
    }

    /// Neither silence nor single bytes prolong the wait.
    #[test]
    fn an_old_child_that_never_answers_is_ended_after_one_wait() {
        let wait = Duration::from_secs(3);
        for mode in ["silent", "drips"] {
            let since = Instant::now();
            let (pool, mut fakes) = restart(&[mode], wait);
            let cause = GoneCause::Handshake("no answer in time".to_string());
            assert_eq!(pool.gone(), left_over(fakes[0].id, cause, Culprit::Unknown));
            let took = since.elapsed();
            assert!(took >= wait && took < wait * 2, "{mode}: {took:?}");
            assert!(fakes[0].killed());
            pool.stop();
        }
    }

    #[test]
    fn a_standstill_does_not_end_a_new_child_unless_there_are_too_many() {
        for stands in [1, RESTARTS as usize + 1] {
            let pool = pool("sleeps.sh", HOUR, HOUR);
            let dir = pool.layout.child_dir(FIRST);
            wait_for(&dir.join("process"));
            stand_still_later(&dir, "step", &UP_TO_HELLO.repeat(stands));
            let listener = UnixListener::bind(pool.layout.socket(FIRST)).unwrap();
            // The tries that stood still.
            for _ in 0..stands {
                let mut stream = accept(&listener);
                frame::read_ts_to_rust_frame(&mut stream).unwrap();
                let closed = frame::read_ts_to_rust_frame(&mut stream).unwrap_err();
                assert_eq!(closed.kind(), io::ErrorKind::UnexpectedEof);
            }
            if stands > 1 {
                let gone = pool.gone();
                assert_eq!((gone.cause, gone.culprit), (no_answer(), Culprit::False));
            } else {
                let mut stream = accept(&listener);
                frame::read_ts_to_rust_frame(&mut stream).unwrap();
                let id = FIRST.to_wire().unwrap();
                say_hello(&mut stream, frame::HelloStatus::Ok, id, "").unwrap();
                let list = read_grant_then_list(&mut stream).unwrap();
                answer_list(&mut stream, list).unwrap();
                let ready = pool.events.recv_timeout(TIMEOUT).unwrap();
                assert!(matches!(ready, ChildEvent::Ready { id: FIRST, .. }));
            }
            pool.stop();
        }
    }

    #[test]
    fn a_stop_ends_the_child_also_after_an_error_of_the_supervisor() {
        let dir = TempDir::new("stopped");
        let layout = Layout::new(&dir.0);
        let incarnation = layout.next_incarnation().unwrap();
        let path = child_dir(&layout, FIRST);
        let (binary, times) = (PathBuf::new(), PoolTimes::default());
        let shared = Shared::new(incarnation, layout, binary, LIMITS, channel().0, times).unwrap();
        // Its stop is gone, as after the drop of the pool.
        let keeper = Keeper::new(
            Arc::new(shared),
            KEY.to_string(),
            channel().1,
            Arc::default(),
        );
        let mut running = Running {
            end: Arc::default(),
            process: Process::Own(Command::new("sleep").arg("60").spawn().unwrap()),
            crash: None,
            activity: None,
            dir: ChildDir { path, keep: false },
        };
        let process = Peer::of_child(running.pid()).unwrap().unwrap();
        let wait = keeper.patience(0);
        let failed = keeper.step(&mut running, &wait, || Err::<(), _>(no_memory()));
        let Err(Failed::Child(GoneCause::Stopped)) = failed else {
            panic!("{failed:?}");
        };
        assert!(!process.is_gone());
        let finish = keeper.finish(&mut running, &GoneCause::Stopped);
        assert!(matches!(finish, Finish::Gone(_)));
        assert!(process.is_gone());
    }

    #[test]
    fn a_new_child_is_ended_after_an_error_of_the_supervisor() {
        for skip in [AUTHENTICATE, GRANT] {
            let pool = pool("sleeps.sh", HOUR, HOUR);
            let dir = pool.layout.child_dir(FIRST);
            // The last file before the handshake.
            wait_for(&dir.join("process"));
            let deadline = Instant::now() + TIMEOUT;
            let (process, place) = loop {
                // Created, then written.
                match read_process(&dir) {
                    Ok(noted) => break noted,
                    Err(e) => assert!(Instant::now() < deadline, "{e}"),
                }
                std::thread::sleep(CONNECT_POLL);
            };
            refuse_later(&dir, skip);
            let listener = UnixListener::bind(pool.layout.socket(FIRST)).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            if skip == GRANT {
                let hello = FIRST.to_wire().unwrap();
                say_hello(&mut stream, frame::HelloStatus::Ok, hello, "").unwrap();
            }
            let gone = pool.gone();
            let cause = GoneCause::Handshake(no_memory().to_string());
            assert_eq!((gone.cause, gone.culprit), (cause, Culprit::False));
            assert_eq!(gone.retry_in, Some(HOUR));
            let here = Place::here().unwrap();
            assert!(matches!(process.judge(&place, &here), Noted::Gone));
            pool.stop();
        }
    }

    #[test]
    fn an_older_child_is_adopted_if_the_chosen_one_ends_meanwhile() {
        let dir = TempDir::new("ends");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let older = Fake::start(&layout, &mut first, "answers");
        // Looks like a child still starting: the slot waits for its socket.
        let starting = first.next_child().unwrap();
        child_dir(&layout, starting);
        File::create(layout.crash(starting)).unwrap();
        let lock = layout.take_lock(starting).unwrap();
        let mut newest = Fake::start(&layout, &mut first, "exits");
        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "sleeps.sh", times(HOUR, HOUR));
        // Ends once it is chosen.
        assert!(newest.process.wait().unwrap().success());
        drop(lock);
        assert_eq!(pool.gone().id, starting);
        let gone = pool.gone();
        assert_eq!(gone.id, newest.id);
        assert_eq!(gone.cause, GoneCause::ReapedElsewhere);
        assert_eq!(pool.adopted().0, older.id);
        pool.stop();
    }

    #[test]
    fn what_else_is_in_the_directory_of_a_gone_child_does_not_block_its_key() {
        let dir = TempDir::new("unexpected");
        let layout = Layout::new(&dir.0);
        let id = layout.next_incarnation().unwrap().next_child().unwrap();
        let path = child_dir(&layout, id);
        drop(layout.take_lock(id).unwrap());
        std::fs::create_dir(path.join("other")).unwrap();
        std::fs::write(path.join("other").join("file"), "").unwrap();
        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "exits.sh", times(HOUR, HOUR));
        pool.wake();
        assert_eq!(pool.gone().id, id);
        assert!(!path.exists());
        assert_eq!(pool.gone().id.to_string(), "2.1");
        pool.stop();
    }

    #[test]
    fn a_socket_that_cannot_be_asked_does_not_show_that_the_child_is_gone() {
        let dir = TempDir::new("unasked");
        let layout = Layout::new(&dir.0);
        let id = layout.next_incarnation().unwrap().next_child().unwrap();
        child_dir(&layout, id);
        drop(layout.take_lock(id).unwrap());
        // A link to itself: neither missing nor refusing.
        let socket = layout.socket(id);
        std::os::unix::fs::symlink(&socket, &socket).unwrap();
        let second = layout.next_incarnation().unwrap();
        let times = PoolTimes {
            look_again: Duration::ZERO,
            ..times(SHORT, HOUR)
        };
        let since = Instant::now();
        let pool = pool_in(dir, second, "exits.sh", times);
        assert_eq!(pool.blocked(), id);
        assert!(since.elapsed() >= SHORT, "it might have passed");
        std::fs::remove_file(&socket).unwrap();
        pool.wake();
        assert_eq!(pool.gone().id, id);
        assert_eq!(pool.gone().id.to_string(), "2.1");
        pool.stop();
    }

    #[test]
    fn a_stuck_adopted_child_is_aborted_then_killed() {
        let stuck = |mode: &str| {
            let (pool, fakes) = restart(&[mode], HOUR);
            assert_eq!(pool.adopted().0, fakes[0].id);
            let gone = pool.gone();
            assert_eq!(gone.retry_in, Some(Duration::ZERO));
            pool.stop();
            (gone.cause, fakes)
        };
        std::thread::scope(|s| {
            s.spawn(|| {
                let (cause, mut fakes) = stuck("goes silent");
                assert_eq!(cause, GoneCause::Hung(Hang::Silent));
                assert!(fakes[0].aborted());
            });
            s.spawn(|| {
                let (cause, mut fakes) = stuck("ignores sigabrt");
                assert_eq!(cause, GoneCause::Hung(Hang::Silent));
                assert!(fakes[0].killed());
            });
            s.spawn(|| {
                let (cause, mut fakes) = stuck("freezes");
                assert!(matches!(cause, GoneCause::Hung(Hang::Turn(_))), "{cause:?}");
                assert!(fakes[0].aborted());
            });
        });
    }

    #[test]
    fn a_stuck_child_of_a_newer_supervisor_gets_no_signal() {
        let (pool, mut fakes) = restart(&["goes silent"], HOUR);
        pool.adopted();
        pool.layout.next_incarnation().unwrap();
        let event = pool.events.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(event, ChildEvent::TakenOver);
        assert!(fakes[0].alive());
    }

    #[test]
    fn an_answer_to_another_request_ends_the_adoption() {
        let (pool, mut fakes) = restart(&["other request"], HOUR);
        let cause = GoneCause::Handshake("request 2 answered, not 1".to_string());
        assert_eq!(pool.gone().cause, cause);
        assert!(fakes[0].killed());
        pool.stop();
    }

    #[test]
    fn a_child_is_adopted_only_once_it_has_a_grant_from_after_the_others_ended() {
        let (pool, mut fakes) = restart(&["silent", "answers once"], Duration::from_secs(3));
        assert_eq!(pool.gone().id, fakes[0].id);
        let gone = pool.gone();
        assert_eq!(gone.id, fakes[1].id);
        let cause = GoneCause::Handshake("no answer in time".to_string());
        assert_eq!((gone.cause, gone.culprit), (cause, Culprit::Unknown));
        assert!(fakes[1].killed());
        pool.stop();
    }

    #[test]
    fn nothing_is_killed_or_removed_while_the_owner_cannot_be_read() {
        let (pool, mut fakes) = restart(&["answers"], HOUR);
        let id = pool.adopted().0;
        let lock = pool.dir.0.join("incarnation.lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        drop(pool.real);
        assert!(fakes[0].alive());
        assert!(pool.layout.socket(id).exists());
        assert_eq!(pool.events.iter().count(), 0);
    }

    #[test]
    fn a_child_that_cannot_be_ended_blocks_its_key_until_it_is_gone() {
        let (pool, stream) = ready_of(pool_with(
            "sleeps.sh",
            PoolTimes {
                look_again: Duration::from_secs(1),
                ..times(HOUR, Duration::from_millis(1))
            },
        ));
        let incarnation = pool.dir.0.join("incarnation");
        let away = pool.dir.0.join("incarnation.away");
        // Without a readable owner nothing is killed.
        std::fs::rename(&incarnation, &away).unwrap();
        stream.shutdown(Shutdown::Both).unwrap();
        assert_eq!(pool.blocked(), FIRST);
        assert_eq!(pool.real.wake(KEY), Err(WakeError::Blocked));
        std::thread::sleep(Duration::from_secs(1));
        // A look now, which uses the wake up; then the next ones wait again.
        pool.wake();
        assert_eq!(pool.blocked(), FIRST);
        assert_eq!(pool.real.wake(KEY), Err(WakeError::Blocked));
        // Nothing looks by itself.
        quiet(&pool, Duration::from_secs(2));
        assert!(pool.layout.child_dir(FIRST).exists());

        std::fs::rename(&away, &incarnation).unwrap();
        pool.wake();
        let gone = pool.gone();
        assert_eq!((gone.id, gone.cause), (FIRST, GoneCause::ConnectionLost));
        let next = ChildId {
            incarnation: 1,
            n: 2,
        };
        let deadline = Instant::now() + TIMEOUT;
        while !pool.layout.child_dir(next).exists() {
            assert!(Instant::now() < deadline, "the wake was lost");
            std::thread::sleep(CONNECT_POLL);
        }
        assert!(!pool.layout.child_dir(FIRST).exists());
        pool.stop();
    }

    #[test]
    fn a_stop_tries_once_more_to_end_what_blocks_a_key() {
        let (pool, stream) = ready_pool();
        let (process, place) = read_process(&pool.layout.child_dir(FIRST)).unwrap();
        let incarnation = pool.dir.0.join("incarnation");
        let away = pool.dir.0.join("incarnation.away");
        std::fs::rename(&incarnation, &away).unwrap();
        stream.shutdown(Shutdown::Both).unwrap();
        assert_eq!(pool.blocked(), FIRST);
        std::fs::rename(&away, &incarnation).unwrap();
        // No wake: only the stop is left to end it.
        let events = pool.stop();
        assert!(
            matches!(&events[..], [ChildEvent::Gone(gone)] if gone.id == FIRST),
            "{events:?}"
        );
        let here = Place::here().unwrap();
        assert!(matches!(process.judge(&place, &here), Noted::Gone));
    }

    #[test]
    fn a_stuck_child_gets_no_signal_while_the_owner_cannot_be_read() {
        let (pool, mut fakes) = restart(&["goes silent"], HOUR);
        pool.adopted();
        std::fs::remove_file(pool.dir.0.join("incarnation")).unwrap();
        // It is stuck and the pool has given up on the owner.
        assert_eq!(pool.blocked(), fakes[0].id);
        assert!(fakes[0].alive());
        drop(pool.real);
        assert!(fakes[0].alive());
        assert_eq!(pool.events.iter().count(), 0);
    }

    #[test]
    fn nothing_is_killed_while_the_incarnation_file_is_missing() {
        let (pool, mut fakes) = restart(&["answers"], HOUR);
        pool.adopted();
        std::fs::remove_file(pool.dir.0.join("incarnation")).unwrap();
        drop(pool.real);
        assert!(fakes[0].alive());
        assert_eq!(pool.events.iter().count(), 0);
    }

    #[test]
    fn a_child_that_was_still_starting_is_adopted() {
        let dir = TempDir::new("starting");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let mut fake = Fake::start(&layout, &mut first, "answers");
        // Its socket appears only after the slot has looked.
        let (socket, away) = (layout.socket(fake.id), dir.0.join("away"));
        std::fs::rename(&socket, &away).unwrap();
        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "sleeps.sh", times(HOUR, HOUR));
        quiet(&pool, TICK * 4);
        std::fs::rename(&away, &socket).unwrap();
        assert_eq!(pool.adopted().0, fake.id);
        assert!(pool.layout.crash(fake.id).exists());
        pool.stop();
        assert!(fake.killed());
    }

    #[test]
    fn a_stop_ends_the_child_of_a_deleted_pool_directory() {
        // A name of its own: a deleted one could be taken by another test.
        let (pool, mut fakes) = restart_in(TempDir::new("deleted"), &["answers"], HOUR);
        pool.adopted();
        std::fs::remove_dir_all(&pool.dir.0).unwrap();
        drop(pool.real);
        assert!(fakes[0].killed());
    }

    #[test]
    fn what_dead_children_left_is_removed() {
        let dir = TempDir::new("dead");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let ids = [(); 4].map(|()| first.next_child().unwrap());
        for id in ids {
            child_dir(&layout, id);
        }
        // Killed before its bind, after it, with a link for a crash file, and
        // never started. None has a `process` file.
        for id in &ids[..3] {
            drop(layout.take_lock(*id).unwrap());
        }
        std::fs::write(layout.crash(ids[0]), "early").unwrap();
        drop(UnixListener::bind(layout.socket(ids[1])).unwrap());
        std::os::unix::fs::symlink("/dev/zero", layout.crash(ids[2])).unwrap();
        let second = layout.next_incarnation().unwrap();
        let since = Instant::now();
        let pool = pool_in(dir, second, "exits.sh", times(HOUR, HOUR));
        pool.wake();
        for (id, crash) in [
            (ids[3], CrashFile::Missing),
            (ids[2], CrashFile::Missing),
            (ids[1], CrashFile::Missing),
            (ids[0], CrashFile::Untrusted(b"early".to_vec())),
        ] {
            let left = left_over(id, GoneCause::ReapedElsewhere, Culprit::Unknown);
            assert_eq!(pool.gone(), ChildGone { crash, ..left });
            assert!(!layout.child_dir(id).exists());
        }
        assert_eq!(pool.gone().id.to_string(), "2.1");
        // Nothing was waited for.
        assert!(since.elapsed() < TIMEOUT);
        pool.stop();
    }

    #[test]
    fn a_supervisor_that_is_no_longer_the_newest_touches_nothing() {
        let dir = TempDir::new("stale");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let mut fake = Fake::start(&layout, &mut first, "other version");
        let second = layout.next_incarnation().unwrap();
        layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "sleeps.sh", times(HOUR, HOUR));
        let event = pool.events.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(event, ChildEvent::TakenOver);
        drop(pool.real);
        assert!(fake.alive());
        assert!(layout.socket(fake.id).exists());
    }

    #[test]
    fn a_stop_during_the_adoption_ends_the_children_found() {
        let (pool, mut fakes) = restart(&["answers", "silent"], HOUR);
        // The slot now waits for the silent one, or will be stopped on its way.
        let events = pool.stop();
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(fakes.iter_mut().all(Fake::killed));
    }

    /// A push of a child that has been idle for this long.
    fn push_idle(stream: &mut UnixStream, idle: Duration) {
        let stats = frame::encode_stats_push_payload(&frame::StatsPush {
            idle_ms: idle.as_millis() as u32,
            ..Default::default()
        });
        let push = frame::RustToTsMessageType::StatsPush;
        frame::write_rust_to_ts_frame(stream, push, &stats).unwrap();
    }

    /// Whether a `Drain` comes within `wait`; grants come all the time.
    fn drain_comes(stream: &mut UnixStream, wait: Duration) -> bool {
        let end = Instant::now() + wait;
        while Instant::now() < end {
            let frame = frame::read_ts_to_rust_frame(stream).unwrap();
            match frame.message_type {
                frame::TsToRustMessageType::Grant => {}
                frame::TsToRustMessageType::Drain => {
                    assert_eq!(frame.payload, DRAIN_REQUEST.to_be_bytes());
                    return true;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        false
    }

    fn answer_drain(stream: &mut UnixStream, status: frame::DrainStatus) {
        let answer = frame::encode_drain_result_payload(DRAIN_REQUEST, status);
        let result = frame::RustToTsMessageType::DrainResult;
        frame::write_rust_to_ts_frame(stream, result, &answer).unwrap();
    }

    const IDLE: Duration = Duration::from_millis(500);

    /// A ready child, and its connection after the pool has asked it to drain.
    fn asked_to_drain(script: &str) -> (Pool, UnixStream) {
        let (pool, mut stream) = ready_of(pool_with(
            script,
            PoolTimes {
                idle: IDLE,
                ..times(HOUR, HOUR)
            },
        ));
        // The wake that started it counts as use.
        std::thread::sleep(IDLE);
        push_idle(&mut stream, IDLE);
        assert!(drain_comes(&mut stream, TIMEOUT));
        (pool, stream)
    }

    /// Until its key has long been ready again; the child is idle all the time.
    fn leave_unanswered(pool: &Pool, stream: &mut UnixStream) {
        let asked = Instant::now();
        while asked.elapsed() < DRAIN_WAIT + IDLE * 4 {
            push_idle(stream, HOUR);
            assert!(!drain_comes(stream, TICK), "asked while an answer is owed");
        }
        // Nor killed.
        quiet(pool, Duration::from_millis(1));
    }

    fn quiet(pool: &Pool, wait: Duration) {
        let event = pool.events.recv_timeout(wait);
        assert_eq!(event, Err(RecvTimeoutError::Timeout));
    }

    #[test]
    fn the_idle_time_is_two_minutes() {
        assert_eq!(PoolTimes::default().idle, Duration::from_secs(120));
        let (pool, mut stream) = ready_pool();
        // Long idle, but woken just now.
        push_idle(&mut stream, HOUR);
        assert!(!drain_comes(&mut stream, TICK * 4));
        pool.stop();
    }

    #[test]
    fn a_drained_child_that_stays_is_killed_and_a_wake_meanwhile_starts_the_next() {
        let (pool, mut stream) = asked_to_drain("sleeps.sh");
        pool.wake();
        // Asked, not drained: it is never killed for being idle.
        quiet(&pool, EXIT_GRACE + TICK * 2);
        let grants = (0..4).map(|_| read_grant(&mut stream).unwrap().max_bytes);
        assert_eq!(grants.collect::<Vec<_>>(), [CEILING; 4]);

        answer_drain(&mut stream, frame::DrainStatus::Drained);
        let since = Instant::now();
        let drained = pool.events.recv_timeout(TIMEOUT);
        assert_eq!(drained, Ok(ChildEvent::Drained { id: FIRST }));
        let next = pool.layout.child_dir(ChildId {
            incarnation: 1,
            n: 2,
        });
        let gone = loop {
            // Read first: it may come between the two.
            let started = next.exists();
            match pool.events.recv_timeout(Duration::from_millis(1)) {
                Ok(ChildEvent::Gone(gone)) => break gone,
                Ok(other) => panic!("expected Gone, got {other:?}"),
                Err(_) => assert!(!started, "a second child for one key"),
            }
        };
        assert!(since.elapsed() >= EXIT_GRACE - TICK);
        let idle = left_over(FIRST, GoneCause::Idle, Culprit::False);
        assert_eq!(gone, idle);
        let deadline = Instant::now() + TIMEOUT;
        while !next.exists() {
            assert!(Instant::now() < deadline, "the wake was lost");
            std::thread::sleep(CONNECT_POLL);
        }
        pool.stop();
    }

    #[test]
    fn a_busy_child_stays_ready_and_a_wake_meanwhile_counts_as_use() {
        let (pool, mut stream) = asked_to_drain("sleeps.sh");
        pool.wake();
        let since = Instant::now();
        answer_drain(&mut stream, frame::DrainStatus::Busy);
        push_idle(&mut stream, IDLE);
        while !drain_comes(&mut stream, TICK) {
            push_idle(&mut stream, IDLE);
            assert!(since.elapsed() < TIMEOUT, "never asked again");
        }
        assert!(since.elapsed() >= IDLE - TICK / 5);
        // The wake is done with: it starts nothing after this end.
        answer_drain(&mut stream, frame::DrainStatus::Drained);
        std::fs::write(pool.layout.child_dir(FIRST).join("exit"), "").unwrap();
        drop(stream);
        let drained = pool.events.recv_timeout(TIMEOUT);
        assert_eq!(drained, Ok(ChildEvent::Drained { id: FIRST }));
        // The script exits with 4.
        let exited = GoneCause::Exited(ExitStatus::from_raw(4 << 8));
        assert_eq!(pool.gone().cause, exited);
        quiet(&pool, TICK);
        assert_eq!(pool.stop(), []);
    }

    #[test]
    fn a_drain_without_an_answer_leaves_the_key_ready_and_a_late_drained_counts() {
        // A wake during the wait makes no difference to what follows.
        std::thread::scope(|s| {
            for woken in [false, true] {
                s.spawn(move || {
                    let (pool, mut stream) = asked_to_drain("sleeps.sh");
                    if woken {
                        pool.wake();
                    }
                    leave_unanswered(&pool, &mut stream);
                    if woken {
                        // Served by the child that is ready.
                        pool.wake();
                    }
                    answer_drain(&mut stream, frame::DrainStatus::Drained);
                    let drained = pool.events.recv_timeout(TIMEOUT);
                    assert_eq!(drained, Ok(ChildEvent::Drained { id: FIRST }));
                    let idle = left_over(FIRST, GoneCause::Idle, Culprit::False);
                    assert_eq!(pool.gone(), idle);
                    quiet(&pool, TICK);
                    assert_eq!(pool.stop(), []);
                });
            }
        });
    }

    #[test]
    fn a_late_busy_does_not_answer_the_next_drain() {
        let (pool, mut stream) = asked_to_drain("sleeps.sh");
        leave_unanswered(&pool, &mut stream);
        answer_drain(&mut stream, frame::DrainStatus::Busy);
        // The idle time was over before that answer and does not start anew: this
        // one push is enough, however slow the machine is.
        push_idle(&mut stream, HOUR);
        assert!(drain_comes(&mut stream, TIMEOUT), "not asked again");
        pool.wake();
        answer_drain(&mut stream, frame::DrainStatus::Drained);
        let drained = pool.events.recv_timeout(TIMEOUT);
        assert_eq!(drained, Ok(ChildEvent::Drained { id: FIRST }));
        let idle = left_over(FIRST, GoneCause::Idle, Culprit::False);
        assert_eq!(pool.gone(), idle);
        wait_for(&pool.layout.child_dir(SECOND));
        pool.stop();
    }

    #[test]
    fn a_wake_on_a_ready_child_puts_the_idle_end_off() {
        let (pool, mut stream) = ready_of(pool_with(
            "sleeps.sh",
            PoolTimes {
                idle: Duration::from_secs(2),
                ..times(HOUR, HOUR)
            },
        ));
        std::thread::sleep(Duration::from_secs(1));
        pool.wake();
        let woken = Instant::now();
        while !drain_comes(&mut stream, TICK) {
            push_idle(&mut stream, HOUR);
            assert!(woken.elapsed() < TIMEOUT, "never asked");
        }
        assert!(woken.elapsed() >= Duration::from_secs(2));
        pool.stop();
    }

    #[test]
    fn a_crash_during_the_idle_end_stays_a_crash() {
        let (pool, stream) = asked_to_drain("sleeps.sh");
        std::fs::write(pool.layout.child_dir(FIRST).join("exit"), "").unwrap();
        let gone = pool.gone();
        let exited = GoneCause::Exited(ExitStatus::from_raw(4 << 8));
        assert_eq!((gone.cause, gone.retry_in), (exited, Some(Duration::ZERO)));
        drop(stream);
        pool.stop();
    }

    /// How a drained child counts that hung up, stayed, and once its idle end was
    /// settled ended like this, but before the supervisor's kill.
    fn ended_before_the_kill(end: impl FnOnce(i32, &Path)) -> ChildGone {
        let (pool, mut stream) = asked_to_drain("sleeps.sh");
        let path = pool.layout.child_dir(FIRST);
        let (process, _) = read_process(&path).unwrap();
        let pid = i32::try_from(process.pid()).unwrap();
        stand_still_later(&path, "over", "h");
        answer_drain(&mut stream, frame::DrainStatus::Drained);
        drop(stream);
        let drained = pool.events.recv_timeout(TIMEOUT);
        assert_eq!(drained, Ok(ChildEvent::Drained { id: FIRST }));
        let still = path.join("hang-up");
        wait_until("its idle end never came", || still.exists());
        end(pid, &path);
        wait_until_over(pid);
        std::fs::remove_file(&still).unwrap();
        let gone = pool.gone();
        pool.stop();
        gone
    }

    /// Lets the `sleeps.sh` child of this directory exit.
    fn exit_with(dir: &Path, code: &str) {
        let new = dir.join("exit.tmp");
        std::fs::write(&new, code).unwrap();
        std::fs::rename(new, dir.join("exit")).unwrap();
    }

    /// Leaves the child for the supervisor to reap.
    fn wait_until_over(pid: i32) {
        // SAFETY: all zeros is a valid siginfo, which the call may write to.
        let waited = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let flags = libc::WEXITED | libc::WNOWAIT;
            libc::waitid(libc::P_PID, pid as libc::id_t, &raw mut info, flags)
        };
        assert_eq!(waited, 0);
    }

    #[test]
    fn a_crash_after_the_idle_end_was_settled_stays_a_crash() {
        // The second as if from outside: the supervisor has sent none yet.
        for signal in [libc::SIGTERM, libc::SIGKILL] {
            // SAFETY: plain syscall; nobody has reaped the child.
            let gone = ended_before_the_kill(|pid, _| unsafe {
                assert_eq!(libc::kill(pid, signal), 0);
            });
            let cause = GoneCause::Exited(ExitStatus::from_raw(signal));
            let crashed = ChildGone {
                retry_in: Some(Duration::ZERO),
                ..left_over(FIRST, cause, Culprit::Unknown)
            };
            assert_eq!(gone, crashed);
        }
        let exit = |code: &'static str| ended_before_the_kill(move |_, path| exit_with(path, code));
        let failed = exit("3\n");
        let cause = GoneCause::Exited(ExitStatus::from_raw(3 << 8));
        assert_eq!(
            (failed.cause, failed.retry_in),
            (cause, Some(Duration::ZERO))
        );
        let idle = left_over(FIRST, GoneCause::Idle, Culprit::False);
        assert_eq!(exit("0\n"), idle);
    }

    #[test]
    fn only_a_failure_of_its_own_outran_the_kill() {
        let exited = |status| GoneCause::Exited(ExitStatus::from_raw(status));
        for (end, outran) in [
            (exited(libc::SIGSEGV), true),
            (exited(3 << 8), true),
            (exited(0), false),
            (exited(libc::SIGKILL), false),
            (GoneCause::ReapedElsewhere, false),
        ] {
            assert_eq!(outran_the_kill(&end), outran, "{end}");
        }
    }

    #[test]
    fn a_child_stuck_during_the_idle_end_is_aborted() {
        let (pool, stream) = asked_to_drain("aborts.sh");
        assert_eq!(pool.gone().cause, GoneCause::Hung(Hang::Silent));
        drop(stream);
        pool.stop();
    }

    #[test]
    fn a_key_that_failed_or_has_nothing_to_adopt_takes_no_room() {
        let dir = TempDir::new("room");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        child_dir_of(&layout, first.next_child().unwrap(), "dead");
        let (tx, events) = channel();
        let limits = PoolLimits { max_children: 1 };
        let (binary, times) = (script("exits.sh"), times(HOUR, HOUR));
        let pool = crate::Pool::start_with(layout, binary, limits, tx, times, machine).unwrap();
        for key in ["dead", "a", "b"] {
            if key != "dead" {
                let deadline = Instant::now() + TIMEOUT;
                while pool.wake(key) == Err(WakeError::Full) {
                    assert!(Instant::now() < deadline, "no room");
                }
            }
            let event = events.recv_timeout(TIMEOUT).unwrap();
            assert_eq!(event.key, key);
            assert!(matches!(event.event, ChildEvent::Gone(_)), "{event:?}");
        }
        // Waiting to start again, it does.
        let deadline = Instant::now() + TIMEOUT;
        while pool.wake("a") == Err(WakeError::Full) {
            assert!(Instant::now() < deadline, "no room");
        }
        assert_eq!(pool.wake("c"), Err(WakeError::Full));
    }

    #[test]
    fn after_a_takeover_a_wake_is_refused() {
        let (pool, _fakes) = restart(&["goes silent"], HOUR);
        pool.adopted();
        pool.layout.next_incarnation().unwrap();
        let event = pool.events.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(event, ChildEvent::TakenOver);
        assert_eq!(pool.real.wake("another key"), Err(WakeError::TakenOver));
    }

    #[test]
    fn many_can_hold_the_directory_lock_but_not_against_a_new_supervisor() {
        let dir = TempDir::new("shared");
        let layout = Layout::new(&dir.0);
        layout.next_incarnation().unwrap();
        let held = layout.try_lock_shared().unwrap();
        let (tx, done) = channel();
        let (second, next) = (tx.clone(), tx);
        let other = layout.clone();
        std::thread::spawn(move || second.send(other.try_lock_shared().unwrap().1));
        assert_eq!(done.recv_timeout(TIMEOUT), Ok(1));
        std::thread::spawn(move || next.send(layout.next_incarnation().unwrap().number()));
        let early = done.recv_timeout(TICK);
        assert_eq!(early, Err(RecvTimeoutError::Timeout));
        drop(held);
        assert_eq!(done.recv_timeout(TIMEOUT), Ok(2));
    }

    #[test]
    fn what_has_no_readable_key_is_ended_and_removed() {
        let dir = TempDir::new("keyless");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let mut live = Fake::start(&layout, &mut first, "answers");
        std::fs::remove_file(layout.key(live.id)).unwrap();
        let empty = first.next_child().unwrap();
        layout.create_child_dir(empty).unwrap();
        // This process listens itself: no child's, so it is left.
        let unjudged = first.next_child().unwrap();
        layout.create_child_dir(unjudged).unwrap();
        let _listener = UnixListener::bind(layout.socket(unjudged)).unwrap();

        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "sleeps.sh", times(HOUR, HOUR));
        assert!(live.killed());
        let deadline = Instant::now() + TIMEOUT;
        while layout.children().unwrap() != [unjudged] {
            assert!(Instant::now() < deadline, "not removed");
            std::thread::sleep(CONNECT_POLL);
        }
        drop(pool.real);
        assert!(layout.socket(unjudged).exists());
        assert_eq!(pool.events.iter().count(), 0);
    }

    /// Of 40 keys these cause trouble; the bounds hold on a slow machine because
    /// whoever waits for one of them waits an hour.
    const HEALTHY: usize = 35;

    fn healthy(n: usize) -> String {
        format!("answers-{n}")
    }

    #[test]
    fn a_key_that_keeps_crashing_waits_and_no_other_does() {
        let dir = TempDir::new("crashing");
        let exe = std::env::current_exe().unwrap();
        std::fs::write(dir.0.join("fake"), exe.to_str().unwrap()).unwrap();
        let (tx, events) = channel();
        let (layout, times) = (Layout::new(&dir.0), times(HOUR, HOUR));
        let pool =
            crate::Pool::start_with(layout, script("fake.sh"), LIMITS, tx, times, machine).unwrap();
        // Ready, then over: the wait after it.
        let crashes = |of: &str| {
            pool.wake(of).unwrap();
            let ready = events.recv_timeout(TIMEOUT).unwrap();
            assert!(matches!(ready.event, ChildEvent::Ready { .. }), "{ready:?}");
            let PoolEvent { key, event } = events.recv_timeout(TIMEOUT).unwrap();
            assert_eq!((ready.key.as_str(), key.as_str()), (of, of));
            match event {
                ChildEvent::Gone(gone) => gone.retry_in,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(crashes("exits-1"), Some(Duration::ZERO));
        assert_eq!(crashes("exits-1"), Some(HOUR));
        // Served only once the wait is over, so all that follows is of the other.
        pool.wake("exits-1").unwrap();
        assert_eq!(crashes("exits-2"), Some(Duration::ZERO));
        assert_eq!(crashes("exits-2"), Some(HOUR));
        drop(pool);
        assert_eq!(events.iter().count(), 0);
    }

    #[test]
    fn keys_in_trouble_do_not_hold_up_the_start_of_others() {
        let dir = TempDir::new("many");
        let exe = std::env::current_exe().unwrap();
        std::fs::write(dir.0.join("fake"), exe.to_str().unwrap()).unwrap();
        let (tx, events) = channel();
        let times = times(HOUR, Duration::from_millis(1));
        let layout = Layout::new(&dir.0);
        let pool =
            crate::Pool::start_with(layout, script("fake.sh"), LIMITS, tx, times, machine).unwrap();
        for key in ["silent-1", "silent-2", "exits-1", "exits-2", "freezes-1"] {
            pool.wake(key).unwrap();
        }
        for n in 0..HEALTHY {
            pool.wake(&healthy(n)).unwrap();
        }
        let deadline = Instant::now() + TIMEOUT;
        let (mut ready, mut frozen, mut crashes) = (Vec::new(), false, 0);
        while ready.len() < HEALTHY || !frozen || crashes < 6 {
            let left = deadline.saturating_duration_since(Instant::now());
            let PoolEvent { key, event } = events.recv_timeout(left).unwrap();
            match event {
                ChildEvent::Ready { .. } if key.starts_with("answers") => ready.push(key),
                ChildEvent::Ready { .. } => assert!(!key.starts_with("silent")),
                ChildEvent::Gone(gone) if key == "freezes-1" => {
                    let turn = matches!(gone.cause, GoneCause::Hung(Hang::Turn(_)));
                    assert!(turn, "{gone:?}");
                    frozen = true;
                }
                ChildEvent::Gone(_) if key.starts_with("exits") => {
                    crashes += 1;
                    pool.wake(&key).unwrap();
                }
                other => panic!("{key}: {other:?}"),
            }
        }
        ready.sort();
        ready.dedup();
        assert_eq!(ready.len(), HEALTHY);
        // All end at once.
        let since = Instant::now();
        drop(pool);
        assert!(since.elapsed() < TIMEOUT);
        let left = Layout::new(&dir.0).children().unwrap();
        assert_eq!(left, []);
    }

    #[test]
    fn keys_in_trouble_do_not_hold_up_the_adoption_of_others() {
        let dir = TempDir::new("manyold");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let mut fakes: Vec<Fake> = ["silent-1", "silent-2", "exits-1", "freezes-1"]
            .map(str::to_string)
            .into_iter()
            .chain((0..HEALTHY).map(healthy))
            .map(|key| {
                let mode = key.split('-').next().unwrap();
                Fake::start_of(&layout, &mut first, mode, &key)
            })
            .collect();
        for fake in &fakes {
            fake.wait_until_it_listens(&layout);
        }
        // Looks like a child still starting: it is waited for.
        let starting = first.next_child().unwrap();
        child_dir_of(&layout, starting, "starting");
        let lock = layout.take_lock(starting).unwrap();
        // This process listens itself, which cannot be judged.
        let unjudged = first.next_child().unwrap();
        child_dir_of(&layout, unjudged, "unjudged");
        let _listener = UnixListener::bind(layout.socket(unjudged)).unwrap();

        let (tx, events) = channel();
        let limits = PoolLimits { max_children: 2 };
        let (binary, times) = (script("exits.sh"), times(HOUR, HOUR));
        let pool =
            crate::Pool::start_with(layout.clone(), binary, limits, tx, times, machine).unwrap();
        // More were found than are allowed: all stay, and none is added.
        assert_eq!(pool.wake("new"), Err(WakeError::Full));
        assert_eq!(pool.wake(&healthy(0)), Ok(()));

        let deadline = Instant::now() + TIMEOUT;
        let (mut adopted, mut frozen) = (0, false);
        while adopted < HEALTHY || !frozen {
            let left = deadline.saturating_duration_since(Instant::now());
            let PoolEvent { key, event } = events.recv_timeout(left).unwrap();
            match event {
                ChildEvent::Adopted { .. } if key.starts_with("answers") => adopted += 1,
                ChildEvent::Adopted { .. } => assert!(key.starts_with("freezes"), "{key}"),
                ChildEvent::Gone(gone) if key.starts_with("freezes") => {
                    let turn = matches!(gone.cause, GoneCause::Hung(Hang::Turn(_)));
                    assert!(turn, "{gone:?}");
                    frozen = true;
                }
                ChildEvent::Gone(_) => assert!(key.starts_with("exits"), "{key}"),
                ChildEvent::Blocked { id } if key == "unjudged" => assert_eq!(id, unjudged),
                other => panic!("{key}: {other:?}"),
            }
        }
        // That look still went on, and it ends with the child.
        drop(lock);
        while events.recv_timeout(TIMEOUT).unwrap().key != "starting" {}
        drop(pool);
        for fake in &mut fakes {
            assert!(!fake.alive());
        }
        assert_eq!(layout.children().unwrap(), [unjudged]);
    }

    /// A process that listens nowhere, as the child of [`KEY`] from an earlier
    /// supervisor, with its lock if `locked`; `note` writes its `process` file.
    fn deaf(
        name: &str,
        locked: bool,
        note: impl FnOnce(&Layout, ChildId, Peer, Place),
    ) -> (TempDir, Layout, Killed, ChildId) {
        let dir = TempDir::new(name);
        let layout = Layout::new(&dir.0);
        let id = layout.next_incarnation().unwrap().next_child().unwrap();
        child_dir(&layout, id);
        let lock = Stdio::from(layout.take_lock(id).unwrap());
        File::create(layout.crash(id)).unwrap();
        let stdin = if locked { lock } else { Stdio::null() };
        let sleep = Command::new("sleep").arg("120").stdin(stdin).spawn();
        let process = Killed(sleep.unwrap());
        let peer = Peer::of_child(process.0.id()).unwrap().unwrap();
        note(&layout, id, peer, Place::here().unwrap());
        (dir, layout, process, id)
    }

    struct Killed(Child);

    impl Drop for Killed {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Long enough to look more than once.
    const SHORT: Duration = Duration::from_millis(300);

    #[test]
    fn an_old_process_that_never_listened_is_found_by_its_file_and_killed() {
        // Also if it let go of its lock.
        for locked in [true, false] {
            let (dir, layout, mut process, id) = deaf("deaf", locked, |layout, id, peer, here| {
                layout.write_process(id, &peer, &here).unwrap();
            });
            let second = layout.next_incarnation().unwrap();
            let since = Instant::now();
            let pool = pool_in(dir, second, "exits.sh", times(SHORT, HOUR));
            pool.wake();
            let gone = pool.gone();
            assert!(since.elapsed() >= SHORT, "it might have been starting");
            assert_eq!((gone.id, gone.retry_in), (id, None));
            assert!(matches!(gone.cause, GoneCause::Handshake(_)), "{gone:?}");
            assert_eq!(process.0.wait().unwrap().signal(), Some(libc::SIGKILL));
            assert_eq!(pool.gone().id.to_string(), "2.1");
            pool.stop();
        }
    }

    /// Only its lock shows that the old process lives.
    fn a_held_lock_blocks_the_key(name: &str, note: impl FnOnce(&Layout, ChildId, Peer, Place)) {
        let (dir, layout, mut process, id) = deaf(name, true, note);
        let (tx, events) = channel();
        let times = PoolTimes {
            look_again: Duration::ZERO,
            ..times(SHORT, HOUR)
        };
        let layout_of_pool = layout.clone();
        let pool = crate::Pool::start_with(
            layout_of_pool,
            script("exits.sh"),
            LIMITS,
            tx,
            times,
            machine,
        )
        .unwrap();
        let next = || {
            let event = events.recv_timeout(TIMEOUT).unwrap();
            (event.key, event.event)
        };
        let blocked = (KEY.to_string(), ChildEvent::Blocked { id });
        assert_eq!(next(), blocked);
        // Another key runs.
        pool.wake("another key").unwrap();
        let (key, event) = next();
        assert!(
            matches!(event, ChildEvent::Gone(gone) if key == "another key" && gone.id.incarnation == 2)
        );
        pool.wake(KEY).unwrap();
        assert_eq!(next(), blocked);
        assert!(layout.lock(id).exists());
        assert!(process.0.try_wait().unwrap().is_none(), "it got a signal");

        // Gone at last, and the next look shows it.
        drop(process);
        pool.wake(KEY).unwrap();
        for id in [id.to_string(), "2.2".to_string()] {
            let (key, event) = next();
            assert!(
                matches!(event, ChildEvent::Gone(gone) if key == KEY && gone.id.to_string() == id)
            );
        }
        drop(pool);
        assert_eq!(layout.children().unwrap(), []);
        drop(dir);
    }

    #[test]
    fn a_held_lock_blocks_the_key_without_a_process_file_or_with_one_from_another_boot() {
        a_held_lock_blocks_the_key("nofile", |_, _, _, _| {});
        a_held_lock_blocks_the_key("oldboot", |layout, id, peer, mut place| {
            place.boot = [b'0'; 36];
            layout.write_process(id, &peer, &place).unwrap();
        });
    }

    #[test]
    fn an_adopted_child_is_not_over_while_its_lock_is_held() {
        let (dir, layout, mut process, id) = deaf("leader", false, |_, _, _, _| {});
        let mut running = Running {
            end: Arc::default(),
            process: Process::Adopted(Peer::of_child(process.0.id()).unwrap().unwrap()),
            crash: None,
            activity: None,
            dir: ChildDir {
                path: layout.child_dir(id),
                keep: true,
            },
        };
        let lock = File::open(layout.lock(id)).unwrap();
        lock.lock().unwrap();
        process.0.kill().unwrap();
        process.0.wait().unwrap();
        assert_eq!(running.over(), None);
        assert!(running.kill(TICK, || {}).is_err());
        drop(lock);
        assert!(running.kill(TIMEOUT, || {}).is_ok());
        assert_eq!(running.over(), Some(GoneCause::ReapedElsewhere));
        drop(dir);
    }

    /// The process that the file names is gone; what runs under its pid is not it.
    fn another_process_is_not_signalled(
        name: &str,
        note: impl FnOnce(&Layout, ChildId, Peer, Place),
    ) {
        let (dir, layout, mut process, id) = deaf(name, false, note);
        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "exits.sh", times(HOUR, HOUR));
        pool.wake();
        let left = left_over(id, GoneCause::ReapedElsewhere, Culprit::Unknown);
        assert_eq!(pool.gone(), left);
        assert_eq!(pool.gone().id.to_string(), "2.1");
        pool.stop();
        assert!(process.0.try_wait().unwrap().is_none(), "it was killed");
    }

    #[test]
    fn a_process_from_another_boot_or_namespace_or_with_a_reused_pid_is_not_signalled() {
        another_process_is_not_signalled("boot", |layout, id, peer, mut place| {
            place.boot = [b'0'; 36];
            layout.write_process(id, &peer, &place).unwrap();
        });
        another_process_is_not_signalled("namespace", |layout, id, peer, mut place| {
            place.namespace += 1;
            layout.write_process(id, &peer, &place).unwrap();
        });
        another_process_is_not_signalled("reused", |layout, id, peer, place| {
            let earlier = Peer::from_parts(peer.pid(), peer.start() - 1).unwrap();
            layout.write_process(id, &earlier, &place).unwrap();
        });
    }

    #[test]
    fn a_socket_that_answers_is_believed_over_the_file() {
        let dir = TempDir::new("answers");
        let layout = Layout::new(&dir.0);
        let id = layout.next_incarnation().unwrap().next_child().unwrap();
        child_dir(&layout, id);
        // This process listens itself, which cannot be judged.
        let _listener = UnixListener::bind(layout.socket(id)).unwrap();
        let mut place = Place::here().unwrap();
        place.namespace += 1;
        let peer = Peer::from_parts(77, 1).unwrap();
        layout.write_process(id, &peer, &place).unwrap();
        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "exits.sh", times(HOUR, HOUR));
        assert_eq!(pool.blocked(), id);
        drop(pool.real);
        assert!(layout.socket(id).exists());
    }

    const LOOKS: &str = "ISO4_TEST_LOOKS";

    /// In a process of its own, whose log the test reads.
    #[test]
    fn a_blocked_key_is_logged_once_and_keeps_its_place() {
        if std::env::var_os(LOOKS).is_none() {
            let out = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "slot::tests::a_blocked_key_is_logged_once_and_keeps_its_place",
                ])
                .arg("--nocapture")
                .env(LOOKS, "")
                .output()
                .unwrap();
            let log = String::from_utf8(out.stderr).unwrap();
            assert!(out.status.success(), "{log}");
            assert_eq!(log.matches("[iso4-pool]").count(), 1, "{log}");
            assert_eq!(log.matches("may still run").count(), 1, "{log}");
            return;
        }
        let dir = TempDir::new("looks");
        let layout = Layout::new(&dir.0);
        let id = layout.next_incarnation().unwrap().next_child().unwrap();
        child_dir(&layout, id);
        let _listener = UnixListener::bind(layout.socket(id)).unwrap();
        let (tx, events) = channel();
        let limits = PoolLimits { max_children: 1 };
        let times = PoolTimes {
            look_again: IDLE,
            ..times(HOUR, HOUR)
        };
        let pool = crate::Pool::start_with(layout, script("exits.sh"), limits, tx, times, machine)
            .unwrap();
        let events = Events(events);
        for look in 0..3 {
            if look > 0 {
                std::thread::sleep(IDLE);
                assert_eq!(pool.wake(KEY), Ok(()));
            }
            let blocked = Ok(ChildEvent::Blocked { id });
            assert_eq!(events.recv_timeout(TIMEOUT), blocked);
            assert_eq!(pool.wake("another key"), Err(WakeError::Full));
        }
    }

    #[test]
    fn a_look_at_a_blocked_key_does_not_hold_up_the_start_and_adoption_of_others() {
        let dir = TempDir::new("look");
        let exe = std::env::current_exe().unwrap();
        std::fs::write(dir.0.join("fake"), exe.to_str().unwrap()).unwrap();
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let old = |n: usize| format!("answers-old-{n}");
        let fakes: Vec<Fake> = (0..HEALTHY)
            .map(|n| Fake::start_of(&layout, &mut first, "answers", &old(n)))
            .collect();
        for fake in &fakes {
            fake.wait_until_it_listens(&layout);
        }
        let blocked = "answers-blocked";
        let id = first.next_child().unwrap();
        child_dir_of(&layout, id, blocked);
        let lock = layout.take_lock(id).unwrap();
        // This process listens itself, which cannot be judged: blocked at once.
        let listener = UnixListener::bind(layout.socket(id)).unwrap();
        let (tx, events) = channel();
        let times = PoolTimes {
            look_again: Duration::ZERO,
            ..times(HOUR, HOUR)
        };
        let pool = crate::Pool::start_with(
            layout.clone(),
            script("fake.sh"),
            LIMITS,
            tx,
            times,
            machine,
        )
        .unwrap();
        let count = |adopted: bool| {
            let deadline = Instant::now() + TIMEOUT;
            for _ in 0..HEALTHY + usize::from(adopted) {
                let left = deadline.saturating_duration_since(Instant::now());
                let PoolEvent { key, event } = events.recv_timeout(left).unwrap();
                match event {
                    ChildEvent::Adopted { .. } if adopted => assert_ne!(key, blocked),
                    ChildEvent::Ready { .. } if !adopted => assert_ne!(key, blocked),
                    ChildEvent::Blocked { .. } if adopted => assert_eq!(key, blocked),
                    other => panic!("{key}: {other:?}"),
                }
            }
        };
        count(true);
        // The next look lasts: it may be starting.
        drop(listener);
        pool.wake(blocked).unwrap();
        for n in 0..HEALTHY {
            pool.wake(&healthy(n)).unwrap();
        }
        count(false);

        drop(lock);
        let gone = events.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(gone.event, ChildEvent::Gone(gone) if gone.id == id));
        let ready = events.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(ready.key, blocked);
        assert!(matches!(ready.event, ChildEvent::Ready { .. }));
    }

    #[test]
    fn a_key_file_that_cannot_be_read_for_now_fails_the_start_and_harms_nothing() {
        let dir = TempDir::new("passing");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let mut fake = Fake::start(&layout, &mut first, "answers");
        // A link to itself: neither missing nor another kind of file.
        let (path, away) = (layout.child_dir(fake.id), dir.0.join("away"));
        std::fs::rename(&path, &away).unwrap();
        std::os::unix::fs::symlink(&path, &path).unwrap();
        let start = || {
            let (tx, events) = channel();
            let (layout, times) = (layout.clone(), times(HOUR, HOUR));
            crate::Pool::start_with(layout, script("exits.sh"), LIMITS, tx, times, machine)
                .map(|pool| (pool, Events(events)))
        };
        let error = start().map(|_| ()).unwrap_err();
        assert!(error
            .to_string()
            .contains("cannot read the key of child 1.1"));
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&away, &path).unwrap();
        assert!(fake.alive());
        let (_pool, events) = start().unwrap();
        let adopted = events.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(adopted, ChildEvent::Adopted { id, .. } if id == fake.id));
    }

    #[test]
    fn a_start_that_fails_leaves_the_pool_that_runs_its_directory() {
        let (pool, _stream) = ready_pool_of("sleeps.sh", Duration::from_millis(1));
        // A link to itself in place of a child's directory: its key cannot be
        // read, by root neither.
        let unreadable = pool.layout.child_dir(ChildId {
            incarnation: 1,
            n: 99,
        });
        std::os::unix::fs::symlink(&unreadable, &unreadable).unwrap();
        let (tx, _events) = channel();
        let (layout, binary) = (pool.layout.clone(), script("exits.sh"));
        let second = crate::Pool::start(layout, binary, LIMITS, tx);
        assert!(second.is_err());
        std::fs::remove_file(&unreadable).unwrap();
        quiet(&pool, TICK * 2);
        // It ends its child itself, and starts the next.
        std::fs::write(pool.layout.child_dir(FIRST).join("exit"), "").unwrap();
        let exited = GoneCause::Exited(ExitStatus::from_raw(4 << 8));
        assert_eq!(pool.gone().cause, exited);
        pool.wake();
        wait_for(&pool.layout.child_dir(SECOND));
        pool.stop();
    }

    #[test]
    fn a_first_reading_that_hangs_keeps_nobody_from_the_directory() {
        let dir = TempDir::new("hangs");
        let layout = Layout::new(&dir.0);
        let (begun, begins) = channel();
        let (release, released) = channel::<()>();
        let memory = move || {
            let _ = begun.send(());
            let _ = released.recv();
            machine()
        };
        let (of_pool, (tx, _events)) = (layout.clone(), channel());
        let start = std::thread::spawn(move || {
            let (binary, times) = (script("sleeps.sh"), times(HOUR, HOUR));
            crate::Pool::start_with(of_pool, binary, LIMITS, tx, times, memory)
        });
        begins.recv_timeout(TIMEOUT).unwrap();
        let (taken, takes) = channel();
        let of_other = layout.clone();
        std::thread::spawn(move || taken.send(of_other.next_incarnation().unwrap().number()));
        let other = takes.recv_timeout(Duration::from_secs(5));
        drop(release);
        let pool = start.join().unwrap();
        assert_eq!(other, Ok(1));
        drop(pool.unwrap());
        assert_eq!(layout.next_incarnation().unwrap().number(), 3);
    }

    /// Runs the test `name` alone in a process of its own with `variable` set.
    fn alone(name: &str, variable: &str, value: &Path) -> Killed {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", &format!("slot::tests::{name}"), "--nocapture"])
            .env(variable, value)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        Killed(command.spawn().unwrap())
    }

    const UNREAD: &str = "ISO4_TEST_UNREAD";

    #[test]
    fn a_stderr_that_nobody_reads_holds_up_neither_a_key_nor_a_stop() {
        let Some(dir) = std::env::var_os(UNREAD).map(PathBuf::from) else {
            let dir = TempDir::new("unread");
            let name = "a_stderr_that_nobody_reads_holds_up_neither_a_key_nor_a_stop";
            let mut process = alone(name, UNREAD, &dir.0);
            wait_for(&dir.0.join("logged"));
            // Read only now. Every line is there or counted.
            let (mut there, mut dropped) = (0, 0);
            for line in BufReader::new(process.0.stderr.take().unwrap()).lines() {
                let line = line.unwrap();
                there += usize::from(line.contains("] line "));
                if let Some((_, n)) = line.split_once("dropped here: ") {
                    dropped += n.parse::<usize>().unwrap();
                }
                if line.ends_with("] the last line") {
                    File::create(dir.0.join("read")).unwrap();
                }
            }
            assert!(process.0.wait().unwrap().success());
            assert!(there > 0 && dropped > 0, "{there} and {dropped}");
            assert!(there + dropped >= 3000, "{there} and {dropped}");
            return;
        };
        // SAFETY: plain syscall on this process's own descriptor.
        let flags = unsafe { libc::fcntl(2, libc::F_GETFL) };
        // SAFETY: as above.
        unsafe { libc::fcntl(2, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        while io::stderr().write(b".").is_ok() {}
        // SAFETY: as above.
        unsafe { libc::fcntl(2, libc::F_SETFL, flags) };
        // Full: whoever writes a line now waits.
        let pool = pool("exits.sh", HOUR, Duration::from_millis(1));
        for _ in 0..3 {
            pool.gone();
            pool.wake();
        }
        drop(pool);
        for n in 0..3000 {
            log(format_args!("line {n}"));
        }
        File::create(dir.join("logged")).unwrap();
        let deadline = Instant::now() + TIMEOUT;
        while !dir.join("read").exists() {
            assert!(Instant::now() < deadline, "nothing gets through");
            log(format_args!("the last line"));
            std::thread::sleep(CONNECT_POLL);
        }
    }

    const LOGGED: &str = "ISO4_TEST_LOGGED";

    /// The crash records that `test` leaves in the log. It runs in the test
    /// `name`, started again alone; there this returns `None`.
    fn records_of(name: &str, test: impl FnOnce()) -> Option<Vec<String>> {
        if let Some(dir) = std::env::var_os(LOGGED).map(PathBuf::from) {
            test();
            log(format_args!("the last line"));
            // Lines still waiting at the end of the process are lost.
            wait_for(&dir.join("read"));
            return None;
        }
        let dir = TempDir::new("logged");
        let mut process = alone(name, LOGGED, &dir.0);
        let mut records = Vec::new();
        for line in BufReader::new(process.0.stderr.take().unwrap()).lines() {
            let line = line.unwrap();
            if let Some(record) = line.strip_prefix("[iso4-pool] crash-record ") {
                records.push(record.to_string());
            }
            if line.ends_with("] the last line") {
                File::create(dir.0.join("read")).unwrap();
            }
        }
        assert!(process.0.wait().unwrap().success());
        Some(records)
    }

    /// Stops the pool while its ready child is held between two looks, after
    /// `end` was done to it; returns what the pool still sent.
    fn stopped_after(end: impl FnOnce(i32, &Path)) -> Vec<ChildEvent> {
        let (pool, mut stream) = ready_pool();
        let path = pool.layout.child_dir(FIRST);
        let (process, _) = read_process(&path).unwrap();
        let pid = i32::try_from(process.pid()).unwrap();
        stand_still_later(&path, "watch", "h");
        let still = path.join("hang-up");
        wait_until("its thread never looked", || still.exists());
        end(pid, &path);
        let stop = std::thread::spawn(move || pool.stop());
        // The stop closes this connection once the thread can see it.
        let deadline = Instant::now() + TIMEOUT;
        while push(&mut stream, &[]).is_ok() {
            assert!(Instant::now() < deadline, "the stop never came");
            std::thread::sleep(CONNECT_POLL);
        }
        std::fs::remove_file(&still).unwrap();
        stop.join().unwrap()
    }

    #[test]
    fn a_crash_before_a_stop_leaves_a_record_and_the_stop_stays_a_stop() {
        let stopped = |culprit| {
            let gone = left_over(FIRST, GoneCause::Stopped, culprit);
            [ChildEvent::Gone(gone)]
        };
        let name = "a_crash_before_a_stop_leaves_a_record_and_the_stop_stays_a_stop";
        let records = records_of(name, || {
            // Ended by the supervisor's kill, and by itself without an error.
            assert_eq!(stopped_after(|_, _| {}), stopped(Culprit::False));
            let exit = |code: &'static str| {
                stopped_after(move |pid, path| {
                    exit_with(path, code);
                    wait_until_over(pid);
                })
            };
            assert_eq!(exit("0\n"), stopped(Culprit::False));
            assert_eq!(exit("3\n"), stopped(Culprit::Unknown));
            // As if from outside: the supervisor has sent none yet.
            let killed = stopped_after(|pid, _| {
                // SAFETY: plain syscall; nobody has reaped the child.
                assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
                wait_until_over(pid);
            });
            assert_eq!(killed, stopped(Culprit::Unknown));
        });
        let Some(records) = records else { return };
        assert_eq!(records.len(), 2, "{records:?}");
        for (record, end) in records.iter().zip([
            "\"reason\":\"exit\",\"exitCode\":3,\"signal\":null,",
            "\"reason\":\"signal\",\"exitCode\":null,\"signal\":9,",
        ]) {
            assert!(record.contains(end), "{record}");
            assert!(record.contains("\"culprit\":\"unknown\""), "{record}");
        }
    }

    #[test]
    fn only_an_old_directory_that_had_a_child_leaves_a_record() {
        let name = "only_an_old_directory_that_had_a_child_leaves_a_record";
        let records = records_of(name, || {
            let dir = TempDir::new("traces");
            let layout = Layout::new(&dir.0);
            let mut first = layout.next_incarnation().unwrap();
            // As the supervisor leaves them before the start: with a key only, and
            // with all it creates. The last has a note that is not a whole one.
            let ids = [(); 6].map(|()| first.next_child().unwrap());
            for id in ids {
                child_dir(&layout, id);
            }
            for id in &ids[1..] {
                drop(layout.take_lock(*id).unwrap());
                File::create(layout.crash(*id)).unwrap();
            }
            // What only a started child leaves.
            drop(UnixListener::bind(layout.socket(ids[2])).unwrap());
            std::fs::write(layout.crash(ids[3]), "a line").unwrap();
            let mut child = Command::new("true").spawn().unwrap();
            let peer = Peer::of_child(child.id()).unwrap();
            child.wait().unwrap();
            // It may have ended before it was asked; any that is gone will do.
            let peer = peer.unwrap_or_else(|| Peer::from_parts(child.id(), 1).unwrap());
            let here = Place::here().unwrap();
            layout.write_process(ids[4], &peer, &here).unwrap();
            std::fs::write(layout.process(ids[5]), "part").unwrap();
            let second = layout.next_incarnation().unwrap();
            let pool = pool_in(dir, second, "exits.sh", times(HOUR, HOUR));
            for id in ids.iter().rev() {
                assert_eq!(pool.gone().id, *id);
            }
            assert_eq!(pool.stop(), []);
        });
        let Some(records) = records else { return };
        assert_eq!(records.len(), 3, "{records:?}");
        for (record, id) in records.iter().zip(["1.5", "1.4", "1.3"]) {
            assert!(record.contains(&format!("\"child\":\"{id}\"")), "{record}");
            assert!(record.contains("\"reason\":\"unknown\""), "{record}");
        }
    }

    #[test]
    fn a_death_is_recorded_once_though_its_directory_cannot_be_removed() {
        use std::os::unix::fs::PermissionsExt as _;
        // SAFETY: plain syscall. Nothing is kept from root.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let name = "a_death_is_recorded_once_though_its_directory_cannot_be_removed";
        let records = records_of(name, || {
            let dir = TempDir::new("stays");
            let layout = Layout::new(&dir.0);
            let id = layout.next_incarnation().unwrap().next_child().unwrap();
            let path = child_dir(&layout, id);
            drop(UnixListener::bind(layout.socket(id)).unwrap());
            let closed = path.join("closed");
            std::fs::create_dir(&closed).unwrap();
            std::fs::write(closed.join("file"), "").unwrap();
            let mode = |mode| {
                let mode = std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(&closed, mode).unwrap();
            };
            mode(0);
            let second = layout.next_incarnation().unwrap();
            let pool = pool_in(dir, second, "exits.sh", times(HOUR, HOUR));
            assert_eq!(pool.gone().id, id);
            let Pool { real, dir, .. } = pool;
            drop(real);
            assert!(path.exists());
            let third = layout.next_incarnation().unwrap();
            let pool = pool_in(dir, third, "exits.sh", times(HOUR, HOUR));
            drop(pool.real);
            assert_eq!(pool.events.iter().count(), 0);
            assert!(path.exists());
            mode(0o700);
        });
        let Some(records) = records else { return };
        assert_eq!(records.len(), 1, "{records:?}");
    }

    fn wait_for(path: &Path) {
        let deadline = Instant::now() + TIMEOUT;
        while !path.exists() {
            assert!(Instant::now() < deadline, "no {}", path.display());
            std::thread::sleep(CONNECT_POLL);
        }
    }

    #[cfg(target_os = "linux")]
    const NO_THREADS: &str = "ISO4_TEST_NO_THREADS";

    /// Leaves this process no room for the stack of another thread during `f`.
    #[cfg(target_os = "linux")]
    fn without_threads<T>(f: impl FnOnce() -> T) -> T {
        let pages = std::fs::read_to_string("/proc/self/statm").unwrap();
        let pages: u64 = pages.split(' ').next().unwrap().parse().unwrap();
        // SAFETY: plain syscall.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is valid for the call.
        let got = unsafe { libc::getrlimit(libc::RLIMIT_AS, &raw mut limit) };
        let low = libc::rlimit {
            rlim_cur: pages * page + 1024 * 1024,
            ..limit
        };
        // SAFETY: `low` is valid for the call.
        let lowered = unsafe { libc::setrlimit(libc::RLIMIT_AS, &raw const low) };
        let result = f();
        // SAFETY: `limit` is valid for the call.
        let raised = unsafe { libc::setrlimit(libc::RLIMIT_AS, &raw const limit) };
        assert_eq!([got, lowered, raised], [0; 3]);
        result
    }

    /// In a process of its own, whose memory the test limits.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_key_that_gets_no_thread_says_so_and_runs_later() {
        if std::env::var_os(NO_THREADS).is_none() {
            let name = "a_key_that_gets_no_thread_says_so_and_runs_later";
            let mut process = alone(name, NO_THREADS, Path::new(""));
            let mut log = String::new();
            let mut stderr = process.0.stderr.take().unwrap();
            stderr.read_to_string(&mut log).unwrap();
            assert!(process.0.wait().unwrap().success(), "{log}");
            return;
        }
        let dir = TempDir::new("nothread");
        let layout = Layout::new(&dir.0);
        let id = layout.next_incarnation().unwrap().next_child().unwrap();
        child_dir(&layout, id);
        let (tx, events) = channel();
        let limits = PoolLimits { max_children: 2 };
        let (binary, times) = (script("exits.sh"), times(HOUR, HOUR));
        // Without its own thread the pool does not start and takes no incarnation.
        let (none, unstarted) = (channel().0, layout.clone());
        let failed = without_threads(|| {
            crate::Pool::start_with(unstarted, binary.clone(), limits, none, times, machine)
        });
        assert!(failed.is_err());
        let incarnation = layout.next_incarnation().unwrap();
        assert_eq!(incarnation.number(), 2);
        // The second reading shows that the thread of the pool runs.
        let (reads, read) = channel();
        let mut first = true;
        let memory = move || {
            reads.send(()).unwrap();
            match std::mem::take(&mut first) {
                true => Err(io::Error::other("a test")),
                false => machine(),
            }
        };
        let shared = Arc::new(Memory::default());
        let reader = Reader::start(Arc::clone(&shared), memory).unwrap();
        let prepared =
            crate::Pool::prepare(incarnation, layout, binary, limits, tx, times, shared).unwrap();
        for _ in 0..2 {
            read.recv_timeout(TIMEOUT).unwrap();
        }
        wait_until("a reading", || prepared.has_room());
        let (pool, wakes) = without_threads(|| {
            let pool = crate::Pool::begin(prepared, reader);
            let wakes = [KEY, "another key", "another key"].map(|key| pool.wake(key));
            (pool, wakes)
        });
        assert_eq!(wakes[0], Err(WakeError::Blocked));
        for wake in &wakes[1..] {
            assert!(matches!(wake, Err(WakeError::NoThread(_))), "{wake:?}");
        }
        let next = || {
            let event = events.recv_timeout(TIMEOUT).unwrap();
            (event.key, event.event)
        };
        assert_eq!(next(), (KEY.to_string(), ChildEvent::Blocked { id }));
        // Nothing was looked at yet, so there is nothing to wait for.
        pool.wake(KEY).unwrap();
        for id in [id.to_string(), "2.1".to_string()] {
            let (key, event) = next();
            assert_eq!(key, KEY);
            assert!(matches!(event, ChildEvent::Gone(gone) if gone.id.to_string() == id));
        }
        pool.wake("another key").unwrap();
        let (key, event) = next();
        assert_eq!(key, "another key");
        assert!(matches!(event, ChildEvent::Gone(gone) if gone.id.to_string() == "2.2"));
    }
}
