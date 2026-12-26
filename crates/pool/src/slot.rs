//! The child of one key, kept running: adoption or spawn, supervisor handshake, exit,
//! respawn.

use std::convert::Infallible;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write as _};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use iso4_types::DESCRIPTOR_TOKEN_LEN;
use iso4_wire::frame;

use crate::hang::{Hang, HangDetector, TICK};
use crate::layout::{check_key, open_file, ChildId, Incarnation, Layout};
use crate::peer::{self, Peer, KILL_WAIT};

const BACKOFF_FIRST: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// A child ready for this long starts the backoff over.
const QUIET_PERIOD: Duration = Duration::from_secs(10 * 60);
/// From the spawn to the `Hello`, or from the connect to the prefix list.
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(10);
/// The longest frame of a ready child: a `StatsPush` with thousands of turns.
const PUSH_MAX_LENGTH: u32 = 64 * 1024;
/// A dying child closes its connection shortly before it can be reaped, and
/// writes its crash line after SIGABRT.
const EXIT_GRACE: Duration = Duration::from_secs(2);
/// The bound of the child's own crash line (`crates/server/src/crash.rs`).
const CRASH_MAX_BYTES: u64 = 1024;
/// A socket that refuses this long has no listener: far longer
/// than a starting child takes from its bind to its listen.
const DEAD_AFTER: Duration = Duration::from_secs(1);
const CONNECT_POLL: Duration = Duration::from_millis(5);
/// How long a child may start isolates without another grant; one goes out
/// every [`TICK`].
const LEASE: Duration = Duration::from_secs(10);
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
    /// The handshake is done and the memory ceiling in force; the child serves
    /// on [`Layout::socket`]. `pid` is for logs: once the child is reaped it
    /// may name another process.
    Ready { id: ChildId, pid: u32 },
    /// Like `Ready`, for a child an earlier supervisor started, with the
    /// prefixes it holds.
    Adopted {
        id: ChildId,
        pid: u32,
        prefixes: Vec<frame::HeldPrefix>,
    },
    /// The process is reaped and its directory removed (a failed removal is
    /// logged). Also sent for a child that never was ready and for what an
    /// earlier supervisor left. A process that could not be ended is only logged.
    Gone(ChildGone),
    /// A supervisor with a higher incarnation owns the pool directory. The slot
    /// has ended; it killed and removed nothing.
    TakenOver,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildGone {
    pub id: ChildId,
    pub cause: GoneCause,
    pub culprit: Culprit,
    pub crash: CrashFile,
    /// The wait before the next child starts; `None` after a stop and for a
    /// child that was found at the start and not adopted.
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
    /// Its status is unknown: an earlier supervisor started it, or something
    /// else in this process reaped it.
    ReapedElsewhere,
    /// No valid `Hello` in time; killed. The text may be the child's own:
    /// escape it before showing it.
    Handshake(String),
    /// The connection closed or broke after `Ready` but the process stayed;
    /// killed.
    ConnectionLost,
    /// It got stuck; ended with SIGABRT, then SIGKILL if it stayed.
    Hung(Hang),
    /// The slot was dropped; killed.
    Stopped,
    /// Found next to the child that was adopted at the start; killed.
    Surplus,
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
            Self::Stopped => f.write_str("stopped"),
            Self::Surplus => f.write_str("surplus after a restart, killed"),
        }
    }
}

/// Keeps the child of one key running until dropped, first a live one that an
/// earlier supervisor left in the pool directory. This process must not ignore SIGCHLD
/// or wait for children it did not start. The drop kills the child, reaps it
/// and removes its directory before it returns; dropping only the receiver of
/// the events stops nothing. Once another supervisor took the directory over,
/// the drop leaves the child alone.
#[derive(Debug)]
pub struct ChildSlot {
    /// Dropped to stop the thread.
    stop: Option<Sender<Infallible>>,
    thread: Option<JoinHandle<()>>,
}

impl ChildSlot {
    /// `binary` is the path of `iso4-v8`. Every child gets the next id of
    /// `incarnation`. The child starts no isolate whose cap would take its own
    /// resident memory over `fixed_ceiling_bytes`. The slot sends that number
    /// unchanged: it looks at no other child and at no limit of the machine.
    /// An empty `key`, one over [`frame::MAX_KEY_BYTES`] and one with a zero
    /// byte are errors.
    pub fn start(
        layout: Layout,
        incarnation: Incarnation,
        binary: PathBuf,
        key: String,
        fixed_ceiling_bytes: u64,
        events: Sender<ChildEvent>,
    ) -> io::Result<Self> {
        check_key(&key)?;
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
            key,
            fixed_ceiling_bytes,
            events,
            HANDSHAKE_DEADLINE,
            backoff,
        )
    }

    #[expect(clippy::too_many_arguments, reason = "`start` plus what tests shorten")]
    fn start_with(
        layout: Layout,
        incarnation: Incarnation,
        binary: PathBuf,
        key: String,
        fixed_ceiling_bytes: u64,
        events: Sender<ChildEvent>,
        handshake_deadline: Duration,
        backoff: Backoff,
    ) -> io::Result<Self> {
        let (stop, stopped) = std::sync::mpsc::channel();
        let keeper = Keeper {
            layout,
            incarnation,
            binary,
            key,
            fixed_ceiling_bytes,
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

/// A child and its directory; the drop ends both, unless it was released.
struct Running {
    process: Process,
    /// Held from before the spawn or from the adoption: the child could put
    /// anything at the path later.
    crash: Option<File>,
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

impl Drop for ChildDir {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

impl Running {
    fn pid(&self) -> u32 {
        match &self.process {
            Process::Own(child) => child.id(),
            Process::Adopted(peer) => peer.pid(),
        }
    }

    /// Why the process is gone; `None` while it runs.
    fn over(&mut self) -> Option<GoneCause> {
        match &mut self.process {
            Process::Own(child) => match child.try_wait() {
                Ok(status) => status.map(GoneCause::Exited),
                Err(_) => Some(GoneCause::ReapedElsewhere),
            },
            Process::Adopted(peer) => peer.is_gone().then_some(GoneCause::ReapedElsewhere),
        }
    }

    /// Leaves the process and its directory alone.
    fn release(mut self) {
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

    /// False if the process could not be ended; its directory then stays.
    fn kill(&mut self) -> bool {
        // Never after the child is reaped: the pid may be another process's.
        if !self.dir.keep && self.over().is_none() {
            match &mut self.process {
                Process::Own(child) => {
                    let _ = child.kill();
                    // Not `wait`: a process stuck in the kernel outlives SIGKILL.
                    let deadline = Instant::now() + KILL_WAIT;
                    while matches!(child.try_wait(), Ok(None)) {
                        if Instant::now() >= deadline {
                            self.dir.keep = true;
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                Process::Adopted(peer) => self.dir.keep = !peer.kill(),
            }
        }
        !self.dir.keep
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.kill();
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

/// How long ago the child was started: its crash file is created just before.
/// Zero if the clock went back.
fn crash_age(crash: &File) -> Duration {
    let written = crash.metadata().and_then(|m| m.modified()).ok();
    written.and_then(|t| t.elapsed().ok()).unwrap_or_default()
}

/// How [`Keeper::finish`] left a child.
enum Finish {
    Gone(CrashFile),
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
    Live(Running, UnixStream),
    /// No process listens; the directory is removed.
    Dead(CrashFile),
    /// Neither to be adopted nor to be killed safely.
    Unknown(io::Error),
    TakenOver,
}

/// A ready child: its supervisor connection, and its prefixes if adopted.
struct Connected {
    stream: UnixStream,
    prefixes: Option<Vec<frame::HeldPrefix>>,
}

/// The slot's thread.
struct Keeper {
    layout: Layout,
    incarnation: Incarnation,
    binary: PathBuf,
    /// Never logged.
    key: String,
    fixed_ceiling_bytes: u64,
    events: Sender<ChildEvent>,
    handshake_deadline: Duration,
    backoff: Backoff,
    stop: Receiver<Infallible>,
}

impl Keeper {
    fn run(mut self) {
        if self.keep_running().is_none() {
            let _ = self.events.send(ChildEvent::TakenOver);
            log(format_args!(
                "a newer supervisor took over from incarnation {}",
                self.incarnation.number()
            ));
        }
    }

    /// Returns after a stop; `None` once another supervisor took over.
    fn keep_running(&mut self) -> Option<()> {
        let mut adopted = self.adopt()?;
        if adopted.is_none() && self.stopped_within(Duration::ZERO) {
            return Some(());
        }
        loop {
            let (id, cause, ready_for, finish) = match adopted.take() {
                Some((id, mut running, connected)) => {
                    // Looking at the others may have outlasted the first grant.
                    let deadline = Instant::now() + self.handshake_deadline;
                    let agreed = self.agree(&mut running, connected.stream, deadline);
                    let (cause, ready_for) = match agreed {
                        Ok(connected) => self.watch(id, &mut running, connected),
                        // Calls reached it under the earlier supervisor.
                        Err(cause) => (cause, Duration::ZERO),
                    };
                    let finish = self.finish(running, &cause);
                    (id, cause, Some(ready_for), finish)
                }
                None => {
                    let id = match self.incarnation.next_child() {
                        Ok(id) => id,
                        Err(e) => {
                            log(format_args!("no further child: {e}"));
                            return Some(());
                        }
                    };
                    // Held over the spawn: a successor finds this child or stops it here.
                    let spawned = match self.claim() {
                        Claim::Ours(_lock) => self.spawn(id),
                        Claim::TakenOver => return None,
                        Claim::Unknown(e) => Err(e),
                    };
                    match spawned {
                        Ok(mut running) => {
                            let (cause, ready_for) = match self.handshake(id, &mut running) {
                                Ok(connected) => {
                                    let (cause, ready_for) =
                                        self.watch(id, &mut running, connected);
                                    (cause, Some(ready_for))
                                }
                                Err(cause) => (cause, None),
                            };
                            let finish = self.finish(running, &cause);
                            (id, cause, ready_for, finish)
                        }
                        Err(e) => {
                            let finish = Finish::Gone(CrashFile::Missing);
                            (id, GoneCause::Spawn(e.to_string()), None, finish)
                        }
                    }
                }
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
            self.report(id, cause, culprit, retry_in, finish)?;
            match retry_in {
                Some(wait) if !self.stopped_within(wait) => {}
                _ => return Some(()),
            }
        }
    }

    /// Sends and logs how a child ended; `None` if another supervisor took over.
    fn report(
        &self,
        id: ChildId,
        cause: GoneCause,
        culprit: Culprit,
        retry_in: Option<Duration>,
        finish: Finish,
    ) -> Option<()> {
        let dir = self.layout.child_dir(id);
        let crash = match finish {
            Finish::Gone(crash) => crash,
            Finish::Left(why) => {
                log(format_args!(
                    "child {id} ({cause}) could not be ended and may still run: {why}; {} is left",
                    dir.display()
                ));
                return Some(());
            }
            Finish::TakenOver => return None,
        };
        let left = match crash {
            CrashFile::Untrusted(_) => "it left a crash line",
            CrashFile::Empty => "its crash file is empty",
            CrashFile::Missing => "it has no crash file",
        };
        let line = match retry_in {
            Some(wait) => format!("child {id} is gone: {cause}; {left}; next start in {wait:?}"),
            None => format!("child {id} is gone: {cause}; {left}"),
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
        for dir in [dir, self.layout.dead_dir(id)] {
            if dir.exists() {
                log(format_args!("cannot remove {}", dir.display()));
            }
        }
        Some(())
    }

    /// Keeps the pool directory from changing hands while the value lives.
    fn claim(&self) -> Claim {
        match self.layout.lock() {
            Ok((_, newest)) if newest > self.incarnation.number() => Claim::TakenOver,
            Ok((lock, newest)) if newest == self.incarnation.number() => Claim::Ours(Some(lock)),
            Ok((_, newest)) => Claim::Unknown(io::Error::other(format!(
                "the pool directory records incarnation {newest}, not {}",
                self.incarnation.number()
            ))),
            Err(_) if self.layout.is_gone() => Claim::Ours(None),
            Err(e) => Claim::Unknown(e),
        }
    }

    /// The claim to end this child, or why it is left alone.
    fn claim_child(&self, running: &mut Running) -> Result<Claim, Finish> {
        let deadline = Instant::now() + EXIT_GRACE;
        loop {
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

    /// Ends the child and removes its directory, unless another supervisor
    /// took over: then neither is this one's any more.
    fn finish(&self, mut running: Running, cause: &GoneCause) -> Finish {
        let mut claim = self.claim_child(&mut running);
        if claim.is_ok() && matches!(cause, GoneCause::Hung(_)) {
            running.abort();
            // Not held while waiting: a next supervisor needs it to start.
            drop(claim);
            let deadline = Instant::now() + EXIT_GRACE;
            while running.over().is_none()
                && Instant::now() < deadline
                && !self.stopped_within(CONNECT_POLL)
            {}
            claim = self.claim_child(&mut running);
        }
        let _claim = match claim {
            Ok(claim) => claim,
            Err(finish) => {
                running.release();
                return finish;
            }
        };
        let finish = if running.kill() {
            Finish::Gone(read_crash(running.crash.as_ref()))
        } else {
            Finish::Left("it did not end or its pid is not readable".to_string())
        };
        // Before the claim ends.
        drop(running);
        finish
    }

    /// Takes over what an earlier supervisor left of this slot's key: adopts the
    /// newest child that completes the handshake and ends the others. Children
    /// of other keys, going by their key files, are not touched.
    fn adopt(&self) -> Option<Option<(ChildId, Running, Connected)>> {
        let ids = match self.layout.children() {
            Ok(ids) => ids,
            Err(e) => {
                log(format_args!("cannot look for earlier children: {e}"));
                return Some(None);
            }
        };
        let mut adopted = None;
        let mut others = Vec::new();
        let earlier = |id: &ChildId| id.incarnation < self.incarnation.number();
        for id in ids.into_iter().rev().filter(earlier) {
            match self.layout.read_key(id) {
                Ok(key) if key == self.key => {}
                Ok(_) => continue,
                Err(e) => {
                    log(format_args!(
                        "the key of child {id} is not readable, {} is left: {e}",
                        self.layout.child_dir(id).display()
                    ));
                    continue;
                }
            }
            let found = self.reach(id);
            // It may have ended while this one was looked at.
            let ended = |(_, running, _): &mut (_, Running, _)| running.over();
            if let Some(cause) = adopted.as_mut().and_then(ended) {
                others.extend(adopted.take().map(|(id, running, _)| (id, running, cause)));
            }
            match found {
                Found::Live(mut running, stream) if adopted.is_none() => {
                    match self.take_over(id, &mut running, stream) {
                        Ok(connected) => adopted = Some((id, running, connected)),
                        Err(cause) => others.push((id, running, cause)),
                    }
                }
                Found::Live(running, _) => others.push((id, running, GoneCause::Surplus)),
                Found::Dead(crash) => {
                    let (cause, finish) = (GoneCause::ReapedElsewhere, Finish::Gone(crash));
                    self.report(id, cause, Culprit::Unknown, None, finish)?;
                }
                Found::Unknown(e) => log(format_args!(
                    "child {id} cannot be adopted or ended, {} is left: {e}",
                    self.layout.child_dir(id).display()
                )),
                Found::TakenOver => {
                    let held = adopted.map(|(_, running, _)| running);
                    for running in others.into_iter().map(|(_, r, _)| r).chain(held) {
                        running.release();
                    }
                    return None;
                }
            }
        }
        let mut taken_over = false;
        for (id, mut running, cause) in others {
            let cause = match running.over() {
                Some(cause) => cause,
                None if adopted.is_some() => GoneCause::Surplus,
                None => cause,
            };
            // Calls reached it under the earlier supervisor.
            let culprit = match cause {
                GoneCause::Surplus | GoneCause::Stopped => Culprit::False,
                _ => Culprit::Unknown,
            };
            let finish = self.finish(running, &cause);
            taken_over |= self.report(id, cause, culprit, None, finish).is_none();
        }
        if taken_over {
            if let Some((_, running, _)) = adopted {
                running.release();
            }
            return None;
        }
        Some(adopted)
    }

    /// Connects to an earlier supervisor's child, or removes what a dead one left.
    fn reach(&self, id: ChildId) -> Found {
        let crash = open_file(&self.layout.crash(id)).ok();
        let mut dir = ChildDir {
            path: self.layout.child_dir(id),
            keep: false,
        };
        let started = Instant::now();
        let mut refused_since = None;
        loop {
            let connected = peer::connect(&self.layout.socket(id))
                .and_then(|stream| Ok((Peer::of(&stream)?, stream)));
            let mut error = match connected {
                Ok((peer, stream)) => {
                    let running = Running {
                        process: Process::Adopted(peer),
                        crash,
                        dir,
                    };
                    return Found::Live(running, stream);
                }
                Err(e) => e,
            };
            // Over the removal: the directory may be a newer supervisor's.
            let claim = match self.claim() {
                Claim::TakenOver => {
                    dir.keep = true;
                    return Found::TakenOver;
                }
                Claim::Unknown(e) => {
                    dir.keep = true;
                    return Found::Unknown(e);
                }
                ours => ours,
            };
            let mut give_up = started.elapsed() >= self.handshake_deadline;
            let mut dead = false;
            match error.kind() {
                io::ErrorKind::ConnectionRefused => {
                    let since = *refused_since.get_or_insert_with(Instant::now);
                    dead = since.elapsed() >= DEAD_AFTER;
                }
                // A child still starting may even now bind. The directory goes only
                // once that is impossible: the bind then fails and the child exits.
                io::ErrorKind::NotFound => {
                    let age = crash.as_ref().map(crash_age);
                    let wait = if self.stopped_within(Duration::ZERO) {
                        DEAD_AFTER
                    } else {
                        self.handshake_deadline
                    };
                    // No crash file: no child was started.
                    if age.is_none_or(|age| age >= self.handshake_deadline)
                        || started.elapsed() >= wait
                    {
                        let never_bound = std::fs::read_dir(&dir.path).is_ok_and(|mut d| {
                            d.all(|e| {
                                e.is_ok_and(|e| {
                                    ["crash", "key"].map(Into::into).contains(&e.file_name())
                                })
                            })
                        });
                        let blocked = never_bound.then(|| self.layout.block_socket(id));
                        // Bound just now: connect to it after all.
                        give_up = !self.layout.socket(id).exists();
                        match blocked {
                            Some(Ok(())) => {
                                give_up = true;
                                let aside = self.layout.dead_dir(id);
                                if let Err(e) = std::fs::rename(&dir.path, &aside) {
                                    let mut text = format!("moving it aside failed: {e}");
                                    // Left there, it keeps a starting child from binding.
                                    if let Err(e) = std::fs::remove_file(self.layout.socket(id)) {
                                        text +=
                                            &format!("; removing its blocked socket failed: {e}");
                                    }
                                    error = io::Error::other(text);
                                } else {
                                    dead = true;
                                    dir.path = aside;
                                }
                            }
                            Some(Err(e)) if e.kind() != io::ErrorKind::AlreadyExists => {
                                error =
                                    io::Error::other(format!("blocking its socket failed: {e}"));
                            }
                            _ => {}
                        }
                    }
                }
                // Its queue is full, or it closed the connection at once: alive.
                io::ErrorKind::WouldBlock | io::ErrorKind::ConnectionReset => {
                    refused_since = None;
                    give_up |= self.stopped_within(Duration::ZERO);
                }
                _ => give_up = true,
            }
            if dead {
                // Before the claim ends.
                drop(dir);
                return Found::Dead(read_crash(crash.as_ref()));
            }
            if give_up {
                dir.keep = true;
                return Found::Unknown(error);
            }
            drop(claim);
            std::thread::sleep(CONNECT_POLL);
        }
    }

    /// The handshake with an earlier supervisor's child, and what it holds.
    fn take_over(
        &self,
        id: ChildId,
        running: &mut Running,
        stream: UnixStream,
    ) -> Result<Connected, GoneCause> {
        let deadline = Instant::now() + self.handshake_deadline;
        self.authenticate(id, running, &stream, deadline)?;
        self.agree(running, stream, deadline)
    }

    /// Puts a grant in force and asks what the child holds. The child handles
    /// frames in order: its answer shows that it has the grant.
    fn agree(
        &self,
        running: &mut Running,
        stream: UnixStream,
        deadline: Instant,
    ) -> Result<Connected, GoneCause> {
        // So half the lease is left once the child is reported.
        let deadline = deadline.min(Instant::now() + LEASE / 2);
        if (&stream).write_all(&self.grant_frame()).is_err() {
            return Err(self.closed(running, Some(deadline)));
        }
        let list = frame::TsToRustMessageType::ListPrefixes;
        let request_id = 1u32;
        if frame::write_ts_to_rust_frame(&mut &stream, list, &request_id.to_be_bytes()).is_err() {
            return Err(self.closed(running, Some(deadline)));
        }
        loop {
            let limit = frame::DEFAULT_MAX_FRAME_LENGTH;
            let answer = self.read_frame(running, &stream, deadline, limit)?;
            // A `StatsPush` comes first, and more may follow.
            if answer.message_type == frame::RustToTsMessageType::StatsPush as u8 {
                continue;
            }
            if answer.message_type != frame::RustToTsMessageType::ListPrefixesResult as u8 {
                return Err(GoneCause::Handshake(format!(
                    "expected ListPrefixesResult, got message type {:#04x}",
                    answer.message_type
                )));
            }
            let (answered, prefixes) = frame::parse_list_prefixes_result_payload(&answer.payload)
                .map_err(|e| GoneCause::Handshake(e.to_string()))?;
            if answered != request_id {
                let text = format!("request {answered} answered, not {request_id}");
                return Err(GoneCause::Handshake(text));
            }
            return Ok(Connected {
                stream,
                prefixes: Some(prefixes),
            });
        }
    }

    #[expect(clippy::expect_used, reason = "the message states the invariant")]
    fn grant_frame(&self) -> Vec<u8> {
        let payload = frame::encode_grant_payload(frame::Grant {
            max_bytes: self.fixed_ceiling_bytes,
            lease_ms: LEASE.as_millis() as u32,
        });
        let mut out = Vec::new();
        let grant = frame::TsToRustMessageType::Grant;
        frame::write_ts_to_rust_frame(&mut out, grant, &payload)
            .expect("a grant is short and a Vec takes every write");
        out
    }

    /// Sends a grant. One that finds the child's buffer full is left out, so a
    /// child that reads nothing cannot hold this thread; the next tick has another.
    fn grant(&self, mut stream: &UnixStream) {
        let grant = self.grant_frame();
        let _ = stream.set_write_timeout(Some(READ_POLL));
        if stream.write(&grant).is_ok_and(|n| n < grant.len()) {
            // Half a frame is out: nothing readable can follow.
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    /// Reports the child ready, then returns why it is over and how long it
    /// was ready.
    fn watch(
        &self,
        id: ChildId,
        running: &mut Running,
        connected: Connected,
    ) -> (GoneCause, Duration) {
        let ready = Instant::now();
        let pid = running.pid();
        let _ = self.events.send(match connected.prefixes {
            Some(prefixes) => ChildEvent::Adopted { id, pid, prefixes },
            None => ChildEvent::Ready { id, pid },
        });
        let mut detector = HangDetector::new(ready);
        let mut next_grant = ready + TICK;
        let cause = loop {
            let mut wait = Wait::Push(&mut detector, &mut next_grant);
            let stream = &connected.stream;
            let push = match self.next_frame(running, stream, &mut wait, PUSH_MAX_LENGTH) {
                // Anything else is no sign of life.
                Ok(Ok(f)) if f.message_type == frame::RustToTsMessageType::StatsPush as u8 => {
                    frame::parse_stats_push_payload(&f.payload).ok()
                }
                Ok(Ok(_)) => None,
                // Where the next frame starts is unknown now.
                Ok(Err(_)) => break GoneCause::ConnectionLost,
                Err(cause) => break cause,
            };
            let hang = push.and_then(|p| detector.push(Instant::now(), &p.turns));
            if let Some(hang) = hang {
                break GoneCause::Hung(hang);
            }
        };
        (cause, ready.elapsed())
    }

    fn spawn(&self, id: ChildId) -> io::Result<Running> {
        let wire_id = id.to_wire()?;
        let dir = ChildDir {
            path: self.layout.create_child_dir(id)?,
            keep: false,
        };
        // Before the crash file: without that one, no child was started.
        self.layout.write_key(id, &self.key)?;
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
            .arg("--tick-ms")
            .arg(TICK.as_millis().to_string())
            .arg("--key")
            .arg(&self.key)
            .env_clear()
            .envs(std::env::vars_os().filter(|(name, _)| name.to_str().is_some_and(is_child_env)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()?;
        Ok(Running {
            process: Process::Own(child),
            crash: Some(crash),
            dir,
        })
    }

    /// Connects once the child listens and authenticates as its supervisor.
    fn handshake(&self, id: ChildId, running: &mut Running) -> Result<Connected, GoneCause> {
        let deadline = Instant::now() + self.handshake_deadline;
        let stream = self.connect(&self.layout.socket(id), running, deadline)?;
        self.authenticate(id, running, &stream, deadline)?;
        let connected = self.agree(running, stream, deadline)?;
        Ok(Connected {
            prefixes: None,
            ..connected
        })
    }

    fn authenticate(
        &self,
        id: ChildId,
        running: &mut Running,
        stream: &UnixStream,
        deadline: Instant,
    ) -> Result<(), GoneCause> {
        let failed = |e: io::Error| GoneCause::Handshake(e.to_string());
        stream.set_read_timeout(Some(READ_POLL)).map_err(failed)?;
        let mut descriptor_token = vec![0; DESCRIPTOR_TOKEN_LEN];
        File::open("/dev/urandom")
            .and_then(|mut random| random.read_exact(&mut descriptor_token))
            .map_err(failed)?;
        let auth = frame::encode_authenticate_payload(&frame::AuthenticatePayload {
            version: frame::VERSION.to_string(),
            role: frame::PeerRole::Supervisor,
            incarnation: Some(self.incarnation.number()),
            // Not compared for a supervisor.
            probe: Vec::new(),
            descriptor_token,
        });
        let authenticate = frame::TsToRustMessageType::Authenticate;
        if frame::write_ts_to_rust_frame(&mut &*stream, authenticate, &auth).is_err() {
            return Err(self.closed(running, Some(deadline)));
        }
        let answer = self.read_frame(running, stream, deadline, frame::AUTH_MAX_FRAME_LENGTH)?;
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
        if hello.child.key.as_ref() != Some(&self.key) {
            let text = "the child does not name the key it was started with";
            return Err(GoneCause::Handshake(text.to_string()));
        }
        Ok(())
    }

    fn read_frame(
        &self,
        running: &mut Running,
        stream: &UnixStream,
        deadline: Instant,
        limit: u32,
    ) -> Result<frame::Frame, GoneCause> {
        self.next_frame(running, stream, &mut Wait::Handshake(deadline), limit)?
            .map_err(|e| GoneCause::Handshake(e.to_string()))
    }

    /// The next frame, or why its bytes are none; `Err` once the child is over.
    fn next_frame(
        &self,
        running: &mut Running,
        stream: &UnixStream,
        wait: &mut Wait<'_>,
        limit: u32,
    ) -> Result<io::Result<frame::Frame>, GoneCause> {
        let mut reader = FrameReader {
            keeper: self,
            stream,
            running,
            wait,
            cause: None,
        };
        let frame = frame::read_frame_with_limit(&mut reader, limit);
        match reader.cause {
            Some(cause) => Err(cause),
            None => Ok(frame),
        }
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
        wait: &mut Wait<'_>,
    ) -> Result<usize, GoneCause> {
        use io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
        loop {
            if let Some(cause) = self.ended(running) {
                return Err(cause);
            }
            let now = Instant::now();
            match wait {
                Wait::Handshake(deadline) if now >= *deadline => {
                    return Err(GoneCause::Handshake("no answer in time".to_string()));
                }
                Wait::Handshake(_) => {}
                Wait::Push(detector, next_grant) => {
                    if let Some(hang) = detector.check(now) {
                        return Err(GoneCause::Hung(hang));
                    }
                    if now >= **next_grant {
                        self.grant(stream);
                        **next_grant = now + TICK;
                    }
                }
            }
            match stream.read(buf) {
                Err(e) if matches!(e.kind(), WouldBlock | TimedOut | Interrupted) => {}
                Ok(0) | Err(_) => {
                    let handshake = match wait {
                        Wait::Handshake(deadline) => Some(*deadline),
                        Wait::Push(..) => None,
                    };
                    return Err(self.closed(running, handshake));
                }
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
            Some(_) => GoneCause::Handshake("closed during the handshake".to_string()),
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

/// What ends a read from a child that is not over.
enum Wait<'a> {
    /// This deadline.
    Handshake(Instant),
    /// The child being stuck. A grant goes out whenever this time is reached.
    Push(&'a mut HangDetector, &'a mut Instant),
}

/// [`Keeper::read`] as a `Read` for the frame codec; keeps the cause.
struct FrameReader<'a, 'w> {
    keeper: &'a Keeper,
    stream: &'a UnixStream,
    running: &'a mut Running,
    wait: &'a mut Wait<'w>,
    cause: Option<GoneCause>,
}

impl Read for FrameReader<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.keeper
            .read(self.stream, self.running, buf, self.wait)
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
    use iso4_wire::frame::TurnAge;
    use std::os::unix::net::UnixListener;
    use std::os::unix::process::ExitStatusExt as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::channel;

    const TIMEOUT: Duration = Duration::from_secs(30);
    const HOUR: Duration = Duration::from_secs(3600);
    const CEILING: u64 = 123_456_789;
    const KEY: &str = "a key";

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
        let incarnation = Layout::new(&dir.0).next_incarnation().unwrap();
        pool_in(dir, incarnation, script, handshake_deadline, first_wait)
    }

    fn pool_in(
        dir: TempDir,
        incarnation: Incarnation,
        script: &str,
        handshake_deadline: Duration,
        first_wait: Duration,
    ) -> Pool {
        let layout = Layout::new(&dir.0);
        let (tx, events) = channel();
        let slot = ChildSlot::start_with(
            layout.clone(),
            incarnation,
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("testdata")
                .join(script),
            KEY.to_string(),
            CEILING,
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
        say_hello_with_key(stream, status, id, message, Some(KEY));
    }

    fn say_hello_with_key(
        stream: &mut UnixStream,
        status: frame::HelloStatus,
        id: u64,
        message: &str,
        key: Option<&str>,
    ) {
        let facts = frame::ChildFacts {
            id,
            kind: frame::ChildKind::None,
            key: key.map(str::to_string),
        };
        let hello = frame::encode_hello_payload(status, &facts, &[], message);
        frame::write_rust_to_ts_frame(stream, frame::RustToTsMessageType::Hello, &hello).unwrap();
    }

    fn read_grant(stream: &mut UnixStream) -> frame::Grant {
        let grant = frame::read_ts_to_rust_frame(stream).unwrap();
        assert_eq!(grant.message_type, frame::TsToRustMessageType::Grant);
        frame::parse_grant_payload(&grant.payload).unwrap()
    }

    /// Reads the first grant and the request after it; returns the request's payload.
    fn read_grant_then_list(stream: &mut UnixStream) -> Vec<u8> {
        let grant = frame::Grant {
            max_bytes: CEILING,
            lease_ms: 10_000,
        };
        assert_eq!(read_grant(stream), grant);
        let list = frame::read_ts_to_rust_frame(stream).unwrap();
        assert_eq!(list.message_type, frame::TsToRustMessageType::ListPrefixes);
        list.payload
    }

    /// Answers a `ListPrefixes` with one held prefix.
    fn answer_list(stream: &mut UnixStream, mut answer: Vec<u8>) {
        answer.extend([1, 0, 0, 0, 0, 1, 0, 0, 0, 1, b'p']);
        answer.extend([7; 16]);
        answer.extend([0, 0, 0, 0, 64, 0, 0, 0, 87]);
        let result = frame::RustToTsMessageType::ListPrefixesResult;
        frame::write_rust_to_ts_frame(stream, result, &answer).unwrap();
    }

    #[test]
    fn a_child_that_reads_nothing_does_not_hold_up_its_grants() {
        let dir = TempDir::new("full");
        let layout = Layout::new(&dir.0);
        let keeper = Keeper {
            incarnation: layout.next_incarnation().unwrap(),
            layout,
            binary: PathBuf::new(),
            key: KEY.to_string(),
            fixed_ceiling_bytes: CEILING,
            events: channel().0,
            handshake_deadline: HOUR,
            backoff: Backoff { next: HOUR },
            stop: channel().1,
        };
        let (stream, mut child) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        let mut sent = 0;
        while (&stream).write_all(&keeper.grant_frame()).is_ok() {
            sent += 1;
        }
        stream.set_nonblocking(false).unwrap();
        let (tx, done) = channel();
        std::thread::spawn(move || {
            keeper.grant(&stream);
            let _ = tx.send(());
        });
        assert_eq!(done.recv_timeout(TIMEOUT), Ok(()));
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
        );
        read_grant_then_list(&mut stream);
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
            assert_eq!(read_grant(&mut stream).max_bytes, CEILING);
        }
        assert!(since.elapsed() >= TICK * 6 && since.elapsed() < TICK * 8 + LEASE / 2);
        pool.stop();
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
            say_hello(&mut stream, status, id, "refused");
            let gone = pool.gone();
            assert!(matches!(gone.cause, GoneCause::Handshake(_)), "{gone:?}");
            pool.stop();
        }
    }

    /// A `sleeps.sh` child made ready by the test, and its connection.
    fn ready_pool() -> (Pool, UnixStream) {
        ready_pool_of("sleeps.sh", HOUR)
    }

    fn ready_pool_of(script: &str, first_wait: Duration) -> (Pool, UnixStream) {
        let pool = pool(script, HOUR, first_wait);
        let (mut stream, _) = pool.accept();
        let id = FIRST.to_wire().unwrap();
        say_hello(&mut stream, frame::HelloStatus::Ok, id, "");
        let list = read_grant_then_list(&mut stream);
        // Read, but not yet answered: the grant may not be in force.
        let early = pool.events.recv_timeout(Duration::from_millis(100));
        assert_eq!(early, Err(RecvTimeoutError::Timeout));
        answer_list(&mut stream, list);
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
        let (pool, mut stream) = ready_pool_of("aborts.sh", Duration::from_millis(1));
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
        assert_eq!(gone.retry_in, Some(Duration::from_millis(1)));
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
            process: Process::Own(Command::new("true").spawn().unwrap()),
            crash: None,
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
    fn an_incarnation_too_high_for_the_wire_is_refused_at_the_start() {
        let dir = TempDir::new("high");
        std::fs::write(dir.0.join("incarnation"), format!("{}\n", u32::MAX)).unwrap();
        let layout = Layout::new(&dir.0);
        let incarnation = layout.next_incarnation().unwrap();
        let (tx, _events) = channel();
        let key = KEY.to_string();
        assert!(ChildSlot::start(layout, incarnation, PathBuf::new(), key, CEILING, tx).is_err());
    }

    #[test]
    fn a_key_no_child_can_be_started_with_is_refused_at_the_start() {
        let dir = TempDir::new("refused");
        let layout = Layout::new(&dir.0);
        let start = |key: &str| {
            let incarnation = layout.next_incarnation().unwrap();
            let (layout, key) = (layout.clone(), key.to_string());
            ChildSlot::start(
                layout,
                incarnation,
                PathBuf::new(),
                key,
                CEILING,
                channel().0,
            )
        };
        let longest = "k".repeat(frame::MAX_KEY_BYTES);
        for key in ["", "a\0b", &format!("{longest}k")] {
            let err = start(key).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
        assert!(start(&longest).is_ok());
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
            say_hello_with_key(&mut stream, frame::HelloStatus::Ok, id, "", key);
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
    }

    #[test]
    fn a_stop_during_the_backoff_starts_no_further_child() {
        let pool = pool("exits.sh", HOUR, HOUR);
        assert_eq!(pool.gone().retry_in, Some(HOUR));
        assert_eq!(pool.stop(), []);
    }

    const FAKE_ID: &str = "ISO4_TEST_FAKE_ID";
    const FAKE_SOCKET: &str = "ISO4_TEST_FAKE_SOCKET";
    const FAKE_MODE: &str = "ISO4_TEST_FAKE_MODE";

    /// Not a test: the process of a [`Fake`], in this binary.
    #[test]
    fn fake_child() {
        let Some(socket) = std::env::var_os(FAKE_SOCKET).map(PathBuf::from) else {
            return;
        };
        let id = std::env::var(FAKE_ID).unwrap().parse().unwrap();
        let mode = std::env::var(FAKE_MODE).unwrap();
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
        let (mut stream, _) = listener.accept().unwrap();
        // A closed connection must not end the process: a real child stays too.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            frame::read_ts_to_rust_frame(&mut stream).unwrap();
            match mode.as_str() {
                "silent" => {}
                "other version" => {
                    let status = frame::HelloStatus::VersionMismatch;
                    say_hello(&mut stream, status, id, "another version");
                }
                "other key" | "no key" => {
                    let key = (mode == "other key").then_some("another key");
                    let status = frame::HelloStatus::Ok;
                    say_hello_with_key(&mut stream, status, id, "", key);
                }
                _ => {
                    say_hello(&mut stream, frame::HelloStatus::Ok, id, "");
                    let mut answer = read_grant_then_list(&mut stream);
                    // A push may come before the answer.
                    let push = frame::RustToTsMessageType::StatsPush;
                    frame::write_rust_to_ts_frame(&mut stream, push, &[0; 9]).unwrap();
                    if mode == "other request" {
                        answer[3] += 1;
                    }
                    answer_list(&mut stream, answer);
                    // Asked again once the other children were looked at.
                    if !matches!(mode.as_str(), "exits" | "answers once") {
                        let list = read_grant_then_list(&mut stream);
                        answer_list(&mut stream, list);
                    }
                }
            }
        }));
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
            "answers" | "freezes" => {
                let start = Instant::now();
                loop {
                    let turn = TurnAge {
                        age_ms: start.elapsed().as_millis() as u32,
                        wall_cap_ms: 100,
                    };
                    let turns = if mode == "freezes" { &[turn][..] } else { &[] };
                    let _ = push(&mut stream, turns);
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

    /// The directory of a child of an earlier supervisor, with its key file.
    fn child_dir(layout: &Layout, id: ChildId) -> PathBuf {
        let dir = layout.create_child_dir(id).unwrap();
        layout.write_key(id, KEY).unwrap();
        dir
    }

    /// A live child of an earlier supervisor, in its own directory.
    struct Fake {
        id: ChildId,
        process: Child,
    }

    impl Fake {
        fn start(layout: &Layout, incarnation: &mut Incarnation, mode: &str) -> Self {
            let id = incarnation.next_child().unwrap();
            child_dir(layout, id);
            File::create(layout.crash(id)).unwrap();
            let process = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "slot::tests::fake_child"])
                .env(FAKE_ID, id.to_wire().unwrap().to_string())
                .env(FAKE_SOCKET, layout.socket(id))
                .env(FAKE_MODE, mode)
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let fake = Self { id, process };
            let deadline = Instant::now() + TIMEOUT;
            while !layout.socket(id).exists() {
                assert!(Instant::now() < deadline, "the fake child never listened");
                std::thread::sleep(CONNECT_POLL);
            }
            fake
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
            let _ = self.process.wait();
        }
    }

    /// Starts a slot over a directory where children of incarnation 1 run, one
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
        let pool = pool_in(dir, second, "sleeps.sh", handshake_deadline, HOUR);
        (pool, fakes)
    }

    impl Pool {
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
        assert_eq!(gone.retry_in, Some(HOUR));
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
        for (n, text) in [
            (1, "VersionMismatch: another version"),
            (0, "no answer in time"),
        ] {
            let cause = GoneCause::Handshake(text.to_string());
            assert_eq!(pool.gone(), left_over(fakes[n].id, cause, Culprit::Unknown));
            assert!(fakes[n].killed());
        }
        // The new child never listens, and its wait is the first one.
        let gone = pool.gone();
        assert_eq!(gone.id.to_string(), "2.1");
        assert_eq!(gone.retry_in, Some(HOUR));
        pool.stop();
    }

    #[test]
    fn a_child_whose_process_cannot_be_confirmed_is_left_alone() {
        // Found before the adopted child, or next to it as surplus.
        for unconfirmed_first in [false, true] {
            let dir = TempDir::new("unconfirmed");
            let layout = Layout::new(&dir.0);
            let mut first = layout.next_incarnation().unwrap();
            // This process listens itself, so its own pid comes back.
            let listen = |first: &mut Incarnation| {
                let id = first.next_child().unwrap();
                child_dir(&layout, id);
                (id, UnixListener::bind(layout.socket(id)).unwrap())
            };
            let mut unconfirmed = unconfirmed_first.then(|| listen(&mut first));
            let mut fake = Fake::start(&layout, &mut first, "answers");
            let (id, _listener) = unconfirmed.take().unwrap_or_else(|| listen(&mut first));
            let second = layout.next_incarnation().unwrap();
            let pool = pool_in(dir, second, "sleeps.sh", HOUR, HOUR);
            assert_eq!(pool.adopted().0, fake.id);
            assert!(fake.alive());
            drop(pool.slot);
            assert!(layout.socket(id).exists());
            let sent: Vec<ChildEvent> = pool.events.iter().collect();
            assert!(
                matches!(&sent[..], [ChildEvent::Gone(gone)] if gone.id == fake.id),
                "{sent:?}"
            );
        }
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
    fn an_older_child_is_adopted_if_the_chosen_one_ends_meanwhile() {
        let dir = TempDir::new("ends");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let older = Fake::start(&layout, &mut first, "answers");
        // Looks like a child still starting: the slot waits for its socket.
        let starting = first.next_child().unwrap();
        child_dir(&layout, starting);
        File::create(layout.crash(starting)).unwrap();
        let newest = Fake::start(&layout, &mut first, "exits");
        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "sleeps.sh", Duration::from_secs(3), HOUR);
        assert_eq!(pool.gone().id, starting);
        let gone = pool.gone();
        assert_eq!(gone.id, newest.id);
        assert_eq!(gone.cause, GoneCause::ReapedElsewhere);
        assert_eq!(pool.adopted().0, older.id);
        pool.stop();
    }

    #[test]
    fn a_directory_with_an_unexpected_file_stays_whole() {
        let dir = TempDir::new("unexpected");
        let layout = Layout::new(&dir.0);
        let id = layout.next_incarnation().unwrap().next_child().unwrap();
        let path = child_dir(&layout, id);
        std::fs::write(path.join("other"), "").unwrap();
        File::create(layout.crash(id))
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "exits.sh", HOUR, HOUR);
        assert_eq!(pool.gone().id.to_string(), "2.1");
        assert!(path.join("other").exists() && layout.crash(id).exists());
    }

    #[test]
    fn a_directory_that_cannot_be_moved_aside_stays_whole() {
        let dir = TempDir::new("keepskey");
        let layout = Layout::new(&dir.0);
        let id = layout.next_incarnation().unwrap().next_child().unwrap();
        child_dir(&layout, id);
        File::create(layout.crash(id))
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        // Not empty, so the rename fails.
        std::fs::create_dir_all(layout.dead_dir(id).join("other")).unwrap();
        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "exits.sh", HOUR, HOUR);
        assert_eq!(pool.gone().id.to_string(), "2.1");
        assert_eq!(layout.read_key(id).unwrap(), KEY);
        assert!(layout.crash(id).exists());
        assert!(!layout.socket(id).exists(), "a starting child cannot bind");
    }

    #[test]
    fn children_of_another_key_or_without_a_key_file_are_left_alone() {
        let dir = TempDir::new("otherkey");
        let layout = Layout::new(&dir.0);
        let mut first = layout.next_incarnation().unwrap();
        let mut own = Fake::start(&layout, &mut first, "answers");
        let rekey = |id: ChildId, key: Option<&str>| {
            std::fs::remove_file(layout.key(id)).unwrap();
            if let Some(key) = key {
                layout.write_key(id, key).unwrap();
            }
        };
        let mut others = [Some("another key"), None].map(|key| {
            let fake = Fake::start(&layout, &mut first, "answers");
            rekey(fake.id, key);
            fake
        });
        // A dead one, which would be removed if it had this key.
        let dead = first.next_child().unwrap();
        child_dir(&layout, dead);
        rekey(dead, Some("another key"));

        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "exits.sh", HOUR, HOUR);
        assert_eq!(pool.adopted().0, own.id);
        drop(pool.slot);
        assert!(own.killed());
        let sent: Vec<ChildEvent> = pool.events.iter().collect();
        assert!(
            matches!(&sent[..], [ChildEvent::Gone(gone)] if gone.id == own.id),
            "{sent:?}"
        );
        assert!(layout.child_dir(dead).exists());
        for fake in &mut others {
            assert!(fake.alive());
            // It serves its first connection only: nobody connected before.
            let mut stream = UnixStream::connect(layout.socket(fake.id)).unwrap();
            stream.set_read_timeout(Some(TIMEOUT)).unwrap();
            let authenticate = frame::TsToRustMessageType::Authenticate;
            frame::write_ts_to_rust_frame(&mut stream, authenticate, &[]).unwrap();
            let hello = frame::read_rust_to_ts_frame(&mut stream).unwrap();
            assert_eq!(hello.message_type, frame::RustToTsMessageType::Hello);
        }
    }

    #[test]
    fn a_stuck_adopted_child_is_aborted_then_killed() {
        let stuck = |mode: &str| {
            let (pool, fakes) = restart(&[mode], HOUR);
            assert_eq!(pool.adopted().0, fakes[0].id);
            let gone = pool.gone();
            assert_eq!(gone.retry_in, Some(HOUR));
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
        drop(pool.slot);
        assert!(fakes[0].alive());
        assert!(pool.layout.socket(id).exists());
        assert_eq!(pool.events.iter().count(), 0);
    }

    #[test]
    fn a_stuck_child_gets_no_signal_while_the_owner_cannot_be_read() {
        let (pool, mut fakes) = restart(&["goes silent"], HOUR);
        pool.adopted();
        std::fs::remove_file(pool.dir.0.join("incarnation")).unwrap();
        // Until it is stuck and the slot has given up on the owner.
        std::thread::sleep(Duration::from_secs(6) + EXIT_GRACE);
        assert!(fakes[0].alive());
        drop(pool.slot);
        assert!(fakes[0].alive());
        assert_eq!(pool.events.iter().count(), 0);
    }

    #[test]
    fn nothing_is_killed_while_the_incarnation_file_is_missing() {
        let (pool, mut fakes) = restart(&["answers"], HOUR);
        pool.adopted();
        std::fs::remove_file(pool.dir.0.join("incarnation")).unwrap();
        drop(pool.slot);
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
        let pool = pool_in(dir, second, "sleeps.sh", HOUR, HOUR);
        std::thread::sleep(DEAD_AFTER * 3 / 2);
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
        drop(pool.slot);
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
        // never started.
        std::fs::write(layout.crash(ids[0]), "early").unwrap();
        let early = File::options()
            .write(true)
            .open(layout.crash(ids[0]))
            .unwrap();
        early
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        drop(UnixListener::bind(layout.socket(ids[1])).unwrap());
        std::os::unix::fs::symlink("/dev/zero", layout.crash(ids[2])).unwrap();
        let second = layout.next_incarnation().unwrap();
        let pool = pool_in(dir, second, "exits.sh", HOUR, HOUR);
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
        let pool = pool_in(dir, second, "sleeps.sh", HOUR, HOUR);
        let event = pool.events.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(event, ChildEvent::TakenOver);
        drop(pool.slot);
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
}
