//! One child per key: started on demand, ended when idle. What every key's
//! thread shares.

use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt;
use std::fs::File;
use std::io;
use std::net::Shutdown;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::layout::{check_key, is_absent, read_process, ChildId, Incarnation, Layout};
use crate::log::log;
use crate::memory::{Memory, Reader};
use crate::peer::{HostProcess, Noted, Place};
use crate::slot::{ChildEvent, Keeper, Old, Watched};
use crate::ContainerMemory;

const BACKOFF_FIRST: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// This long without a crash, the next one counts as the first again. A key
/// without a child is forgotten this long after the wait of its last failure.
const QUIET_PERIOD: Duration = Duration::from_secs(10 * 60);
/// So many keys without a child have their last failure remembered.
const MAX_FAILURES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolLimits {
    /// How many keys may have a child at once. Above it a new key is refused.
    pub max_children: usize,
}

/// The program of the children and what it gets on its command line.
#[derive(Debug, Clone)]
pub struct ChildProgram {
    /// The path of `iso4-v8`.
    pub path: PathBuf,
    /// Both lines of a child's own memory limit; without one it takes its default.
    pub warm_budget_bytes: Option<u64>,
    pub host_reserve_bytes: Option<u64>,
    /// The children end by themselves once this process is gone.
    pub host: Option<HostProcess>,
    /// Leave no thread to the host: for a pool with one child that has it to
    /// itself.
    pub all_cores: bool,
    /// Whether they lock themselves; without it the environment of this process
    /// says so.
    pub os_sandbox: Option<bool>,
}

impl From<PathBuf> for ChildProgram {
    fn from(path: PathBuf) -> Self {
        Self {
            path,
            warm_budget_bytes: None,
            host_reserve_bytes: None,
            host: None,
            all_cores: false,
            os_sandbox: None,
        }
    }
}

/// What tests shorten.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct PoolTimes {
    /// A child without a run for this long is ended.
    pub idle: Duration,
    /// From the spawn to the `Hello`, or from the connect to the prefix list.
    pub handshake: Duration,
    /// The wait after the first failed start and after the second crash.
    pub first_wait: Duration,
    /// After a look at a blocked key, wakes are refused for this long.
    pub look_again: Duration,
}

impl Default for PoolTimes {
    fn default() -> Self {
        Self {
            idle: Duration::from_secs(120),
            handshake: Duration::from_secs(10),
            first_wait: BACKOFF_FIRST,
            look_again: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolEvent {
    /// Empty for the child without a key.
    pub key: String,
    pub event: ChildEvent,
}

/// Why a [`Pool::wake`] starts nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeError {
    /// Empty, over [`iso4_wire::frame::MAX_KEY_BYTES`] or with a zero byte.
    BadKey(String),
    /// [`PoolLimits::max_children`] other keys have a child.
    Full,
    /// The container has no free memory for another child, or none is known: the
    /// last good reading is over 10 s old. Sent only for a key without a child.
    NoMemory,
    /// An old process of this key may still run and could not be ended, so no
    /// other starts. Sent for 5 s after the last look; a later wake looks again,
    /// unless the system gives the pool no thread for that.
    Blocked,
    /// The system gives the pool no thread for this key, for this reason.
    NoThread(String),
    /// A supervisor with a higher incarnation owns the pool directory.
    TakenOver,
}

impl fmt::Display for WakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadKey(problem) => f.write_str(problem),
            Self::Full => f.write_str("the pool has its maximum of children"),
            Self::NoMemory => f.write_str("the container has no free memory for another child"),
            Self::Blocked => {
                f.write_str("an old process of this key may still run, so no other starts")
            }
            Self::NoThread(e) => write!(f, "no thread for this key: {e}"),
            Self::TakenOver => f.write_str("a newer supervisor took the pool over"),
        }
    }
}

impl std::error::Error for WakeError {}

/// Keeps at most one child per key. This process must not ignore SIGCHLD or
/// wait for children it did not start. The drop kills all children at once,
/// reaps them and removes their directories before it returns; what blocks a key
/// is tried once more and left if that fails. Dropping only
/// the receiver of the events stops nothing. Once another supervisor took the
/// directory over, the drop leaves the children alone.
pub struct Pool {
    shared: Arc<Shared>,
    /// Its drop ends the thread, after the children.
    _reader: Reader,
}

impl Pool {
    /// Takes the next incarnation of the pool directory and adopts the children
    /// that earlier ones left there, also more than `max_children`. It waits for
    /// none of them: the events tell. `program` is what they run. While the
    /// container's memory cannot be read the pool runs, but no child gets room.
    pub fn start(
        layout: Layout,
        program: impl Into<ChildProgram>,
        limits: PoolLimits,
        events: Sender<PoolEvent>,
    ) -> io::Result<Self> {
        let (times, memory) = (PoolTimes::default(), ContainerMemory::of_this_process);
        Self::start_with(layout, program, limits, events, times, memory)
    }

    /// `memory` is called until it gives a reader.
    #[doc(hidden)]
    pub fn start_with(
        layout: Layout,
        program: impl Into<ChildProgram>,
        limits: PoolLimits,
        events: Sender<PoolEvent>,
        times: PoolTimes,
        memory: impl FnMut() -> io::Result<ContainerMemory> + Send + 'static,
    ) -> io::Result<Self> {
        // Before the lock on the directory: a reading may hang.
        let shared = Arc::new(Memory::default());
        let reader = Reader::start(Arc::clone(&shared), memory)?;
        let directory = layout.clone();
        let prepared = directory.next_incarnation_after(|incarnation| {
            Self::prepare(incarnation, layout, program, limits, events, times, shared)
        })?;
        Ok(Self::begin(prepared, reader))
    }

    /// Every step under the lock that can fail. It only reads the directory,
    /// which may still be another supervisor's.
    pub(crate) fn prepare(
        incarnation: Incarnation,
        layout: Layout,
        program: impl Into<ChildProgram>,
        limits: PoolLimits,
        events: Sender<PoolEvent>,
        times: PoolTimes,
        memory: Arc<Memory>,
    ) -> io::Result<Prepared> {
        let number = incarnation.number();
        // An incarnation too high for the wire would fail every spawn.
        let first = ChildId {
            incarnation: number,
            n: 1,
        };
        first.to_wire()?;
        let mut keys: HashMap<String, Vec<ChildId>> = HashMap::new();
        let mut keyless = Vec::new();
        let earlier = |id: &ChildId| id.incarnation < number;
        for id in layout.children()?.into_iter().filter(earlier) {
            match layout.read_key(id) {
                Ok(key) => keys.entry(key).or_default().push(id),
                Err(e) if is_absent(&e) => keyless.push(id),
                // It may pass, and the child be a healthy one.
                Err(e) => {
                    let text = format!("cannot read the key of child {id}: {e}");
                    return Err(io::Error::new(e.kind(), text));
                }
            }
        }
        let shared = Shared {
            memory,
            ..Shared::new(incarnation, layout, program, limits, events, times)?
        };
        // All before the first thread: a child found counts from the start.
        for (key, earlier) in keys {
            for id in &earlier {
                // One that cannot be read is looked at by its key's thread.
                let noted = read_process(&shared.layout.child_dir(*id));
                let judged = noted.map(|(peer, place)| peer.judge(&place, &shared.place));
                if let Ok(Noted::Lives(process)) = judged {
                    shared.memory.found(*id, process);
                }
            }
            let entry = Entry {
                phase: Phase::Adopting,
                old: earlier.into_iter().map(Old::new).collect(),
                ..shared.new_entry()
            };
            shared.state().keys.insert(key, entry);
        }
        Ok(Prepared { shared, keyless })
    }

    /// Starts the threads of a pool that owns its directory.
    pub(crate) fn begin(prepared: Prepared, reader: Reader) -> Self {
        let Prepared { shared, keyless } = prepared;
        let found: Vec<String> = shared.state().keys.keys().cloned().collect();
        let pool = Self {
            shared: Arc::new(shared),
            _reader: reader,
        };
        for key in found {
            let mut state = pool.shared.state();
            let State { keys, workers, .. } = &mut *state;
            let Err(e) = pool.start_thread(workers, &key) else {
                continue;
            };
            let entry = keys.get_mut(&key);
            // Not looked at, so the next wake does.
            let first = entry.and_then(|entry| {
                entry.phase = Phase::Blocked;
                entry.old.first().map(Old::id)
            });
            drop(state);
            log(format_args!("cannot look at an earlier child yet: {e}"));
            if let Some(id) = first {
                let event = ChildEvent::Blocked { id };
                let _ = pool.shared.events.send(PoolEvent { key, event });
            }
        }
        if !keyless.is_empty() {
            let shared = Arc::clone(&pool.shared);
            let clean = move |stop, watched| {
                Keeper::new(shared, String::new(), stop, watched).clean(keyless);
            };
            let started = start_worker(&mut pool.shared.state().workers, clean);
            if let Err(e) = started {
                log(format_args!("directories without a key are left: {e}"));
            }
        }
        pool
    }

    /// Its number among the supervisors that owned the pool directory.
    pub fn incarnation(&self) -> u64 {
        self.shared.incarnation
    }

    /// The runs in flight, as the children last reported them.
    pub fn running(&self) -> u64 {
        self.shared.memory.running()
    }

    /// Makes sure this key has a child or gets one. While its child is ready
    /// this counts as use: no idle end begins within the idle time after it.
    /// While its child ends, or an earlier one is looked for, the wake is noted
    /// and the next child starts once the old one is gone. After a failure the
    /// next one starts no sooner than [`ChildGone::retry_in`] says. A wake is
    /// used up by the start it caused: if [`ChildEvent::Gone`] or
    /// [`ChildEvent::Blocked`] comes instead of [`ChildEvent::Ready`], wake again.
    pub fn wake(&self, key: &str) -> Result<(), WakeError> {
        check_key(key).map_err(|e| WakeError::BadKey(e.to_string()))?;
        self.wake_any(key)
    }

    /// As [`Pool::wake`] for the child that is started without a key. It counts
    /// in `max_children` and has no idle end.
    pub fn wake_without_key(&self) -> Result<(), WakeError> {
        self.wake_any("")
    }

    fn wake_any(&self, key: &str) -> Result<(), WakeError> {
        let mut state = self.shared.state();
        if state.taken_over {
            return Err(WakeError::TakenOver);
        }
        let state = &mut *state;
        // A phase that needs a thread is set only once there is one.
        match state.keys.get_mut(key) {
            Some(entry) if entry.phase == Phase::Blocked => {
                let looked = entry.looked.map(|at| at.elapsed());
                if looked.is_some_and(|ago| ago < self.shared.times.look_again) {
                    return Err(WakeError::Blocked);
                }
                if let Err(e) = self.start_thread(&mut state.workers, key) {
                    log(format_args!("an old process is not looked at again: {e}"));
                    return Err(WakeError::Blocked);
                }
                entry.phase = Phase::Adopting;
                entry.wake();
            }
            Some(entry) if entry.phase != Phase::Absent => entry.wake(),
            _ => {
                let children = state.keys.values().filter(|e| e.phase != Phase::Absent);
                if children.count() >= self.shared.limits.max_children {
                    return Err(WakeError::Full);
                }
                if !self.shared.memory.has_room() {
                    return Err(WakeError::NoMemory);
                }
                state.forget_old_failures();
                self.start_thread(&mut state.workers, key)
                    .map_err(|e| WakeError::NoThread(e.to_string()))?;
                let new = self.shared.new_entry();
                state.keys.entry(key.to_string()).or_insert(new).phase = Phase::Starting;
            }
        }
        Ok(())
    }

    /// Under the state's lock, so the thread sees the phase set after this.
    fn start_thread(&self, workers: &mut Vec<Worker>, key: &str) -> io::Result<()> {
        let (shared, key) = (Arc::clone(&self.shared), key.to_string());
        start_worker(workers, move |stop, watched| {
            Keeper::new(shared, key, stop, watched).run();
        })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // One last try to end what blocks a key, and one more for the keys that
        // were being looked at when the stop came.
        for _ in 0..2 {
            let mut state = self.shared.state();
            for key in state.blocked_keys() {
                if let Err(e) = self.start_thread(&mut state.workers, &key) {
                    log(format_args!("an old process is not looked at again: {e}"));
                }
            }
            // All are told before the first is waited for, and the new ones before
            // they get the state.
            let workers = std::mem::take(&mut state.workers);
            let threads: Vec<_> = workers.into_iter().map(Worker::tell).collect();
            drop(state);
            for thread in threads {
                let _ = thread.join();
            }
        }
    }
}

#[cfg(test)]
impl Pool {
    pub(crate) fn has_room(&self) -> bool {
        self.shared.memory.has_room()
    }

    /// The children a full container cannot end now.
    #[cfg(target_os = "linux")]
    pub(crate) fn away(&self) -> Vec<ChildId> {
        self.shared.memory.away()
    }

    /// Used only where a process's memory can be read.
    #[cfg(target_os = "linux")]
    pub(crate) fn has_child(&self, key: &str) -> bool {
        let state = self.shared.state();
        let entry = state.keys.get(key);
        entry.is_some_and(|entry| entry.phase != Phase::Absent)
    }
}

/// A pool without the threads of its keys yet.
pub(crate) struct Prepared {
    shared: Shared,
    /// The children found without a readable key.
    keyless: Vec<ChildId>,
}

#[cfg(test)]
impl Prepared {
    pub(crate) fn has_room(&self) -> bool {
        self.shared.memory.has_room()
    }
}

/// What the threads of all keys use.
pub(crate) struct Shared {
    pub(crate) layout: Layout,
    pub(crate) incarnation: u64,
    pub(crate) program: ChildProgram,
    /// Each child's `--cores`; without it a child uses all.
    pub(crate) cores: Option<usize>,
    pub(crate) limits: PoolLimits,
    pub(crate) times: PoolTimes,
    pub(crate) events: Sender<PoolEvent>,
    pub(crate) memory: Arc<Memory>,
    /// Written next to the pid of each child.
    pub(crate) place: Place,
    /// Open from the start: a handshake must not fail for want of a descriptor.
    pub(crate) random: File,
    /// Held over the start of a thread, but never over I/O, the start of a
    /// process or a wait.
    state: Mutex<State>,
}

struct State {
    incarnation: Incarnation,
    taken_over: bool,
    keys: HashMap<String, Entry>,
    workers: Vec<Worker>,
}

struct Worker {
    /// Dropped to stop the thread.
    stop: Sender<Infallible>,
    watched: Watched,
    thread: JoinHandle<()>,
}

impl Worker {
    /// Stops the thread, at once if it waits for a ready child.
    fn tell(self) -> JoinHandle<()> {
        drop(self.stop);
        let watched = self.watched.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(stream) = watched.upgrade() {
            let _ = stream.shutdown(Shutdown::Read);
        }
        self.thread
    }
}

/// A key with a child, or one that failed lately.
struct Entry {
    phase: Phase,
    /// A child is wanted once this one is gone.
    woken: bool,
    /// The last wake that this child serves, or when it last left a `Drain`
    /// unanswered: no idle end begins within the idle time after it.
    used: Option<Instant>,
    /// Counts the starts that failed in a row.
    starts: Backoff,
    /// Counts the children that ended after they were ready.
    crashes: Backoff,
    /// Processes that may still run and are not this key's child: those of
    /// earlier incarnations, and those that could not be ended.
    old: Vec<Old>,
    /// When the last look left them there.
    looked: Option<Instant>,
}

/// Every phase but `Absent` and `Blocked` has a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// No child.
    Absent,
    /// The old processes are looked at.
    Adopting,
    /// One of them may still run: no child starts. It counts as a child.
    Blocked,
    /// From the wake, through the wait after a failure, to ready.
    Starting,
    Ready,
    /// Asked to drain, or over and not yet reaped.
    Ending,
}

impl Entry {
    fn wake(&mut self) {
        match self.phase {
            Phase::Ready => self.used = Some(Instant::now()),
            Phase::Adopting | Phase::Ending => self.woken = true,
            Phase::Starting | Phase::Absent | Phase::Blocked => {}
        }
    }

    /// Notes a failure; returns the wait before the next start. `first_wait` is
    /// [`PoolTimes::first_wait`].
    fn failed(&mut self, was_ready: bool, first_wait: Duration, now: Instant) -> Duration {
        if was_ready {
            return self.crashes.wait_after_crash(first_wait, now);
        }
        self.starts.wait_after(now).max(self.crashes.left(now))
    }

    fn failed_lately(&self, now: Instant) -> bool {
        self.starts.is_running(now) || self.crashes.is_running(now)
    }

    fn last_failure(&self) -> Option<Instant> {
        let at = |backoff: &Backoff| backoff.failed.map(|(at, _)| at);
        at(&self.starts).max(at(&self.crashes))
    }

    fn wait_left(&self, now: Instant) -> Duration {
        self.starts.left(now).max(self.crashes.left(now))
    }
}

impl State {
    /// None once another supervisor has the directory: they are its own now.
    fn blocked_keys(&self) -> Vec<String> {
        let blocked = |entry: &Entry| entry.phase == Phase::Blocked && !self.taken_over;
        let keys = self.keys.iter().filter(|(_, entry)| blocked(entry));
        keys.map(|(key, _)| key.clone()).collect()
    }

    /// Drops the keys that have no child and did not fail lately, then those
    /// that failed first if there are more than [`MAX_FAILURES`].
    fn forget_old_failures(&mut self) {
        let now = Instant::now();
        self.keys
            .retain(|_, entry| entry.phase != Phase::Absent || entry.failed_lately(now));
        let absent = |entry: &Entry| entry.phase == Phase::Absent;
        while self.keys.values().filter(|entry| absent(entry)).count() > MAX_FAILURES {
            let failed = self.keys.iter().filter(|(_, entry)| absent(entry));
            let oldest = failed.min_by_key(|(_, entry)| entry.last_failure());
            let Some(key) = oldest.map(|(key, _)| key.clone()) else {
                return;
            };
            self.keys.remove(&key);
        }
    }
}

impl Shared {
    pub(crate) fn new(
        incarnation: Incarnation,
        layout: Layout,
        program: impl Into<ChildProgram>,
        limits: PoolLimits,
        events: Sender<PoolEvent>,
        times: PoolTimes,
    ) -> io::Result<Self> {
        let program = program.into();
        // Counts the container's CPU quota and the affinity mask on Linux.
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        Ok(Self {
            layout,
            incarnation: incarnation.number(),
            cores: (!program.all_cores).then(|| child_cores(threads)),
            program,
            limits,
            times,
            events,
            memory: Arc::default(),
            place: Place::here()?,
            random: File::open("/dev/urandom")?,
            state: Mutex::new(State {
                incarnation,
                taken_over: false,
                keys: HashMap::new(),
                workers: Vec::new(),
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn new_entry(&self) -> Entry {
        Entry {
            phase: Phase::Absent,
            woken: false,
            used: None,
            starts: Backoff::new(self.times.first_wait),
            crashes: Backoff::new(self.times.first_wait),
            old: Vec::new(),
            looked: None,
        }
    }

    fn with<T>(&self, key: &str, f: impl FnOnce(&mut Entry) -> T) -> T {
        let new = self.new_entry();
        f(self.state().keys.entry(key.to_string()).or_insert(new))
    }

    pub(crate) fn next_child(&self) -> io::Result<ChildId> {
        self.state().incarnation.next_child()
    }

    pub(crate) fn take_old(&self, key: &str) -> Vec<Old> {
        self.with(key, |entry| std::mem::take(&mut entry.old))
    }

    /// A look left `old` there: no child starts, and a wake noted is used up.
    pub(crate) fn block(&self, key: &str, old: Vec<Old>) {
        self.with(key, |entry| {
            entry.phase = Phase::Blocked;
            entry.old = old;
            entry.looked = Some(Instant::now());
            entry.woken = false;
        });
    }

    /// What is left of the wait after the last failure.
    pub(crate) fn wait_left(&self, key: &str) -> Duration {
        self.with(key, |entry| entry.wait_left(Instant::now()))
    }

    /// The child is ready; `started` if a wake started it.
    pub(crate) fn ready(&self, key: &str, started: bool) {
        self.with(key, |entry| {
            entry.phase = Phase::Ready;
            entry.used = (started || entry.woken).then(Instant::now);
            entry.starts = Backoff::new(self.times.first_wait);
            entry.woken = false;
        });
    }

    /// Begins an idle end, unless a wake came within the idle time.
    pub(crate) fn begin_idle_end(&self, key: &str) -> bool {
        self.with(key, |entry| {
            let idle = entry.used.is_none_or(|u| u.elapsed() >= self.times.idle);
            if idle {
                entry.phase = Phase::Ending;
            }
            idle
        })
    }

    /// The child stays after all; a wake noted meanwhile counts as use, and so
    /// does it if the child left the `Drain` unanswered.
    pub(crate) fn cancel_idle_end(&self, key: &str, unanswered: bool) {
        self.with(key, |entry| {
            entry.phase = Phase::Ready;
            if std::mem::take(&mut entry.woken) || unanswered {
                entry.used = Some(Instant::now());
            }
        });
    }

    pub(crate) fn ending(&self, key: &str) {
        self.with(key, |entry| entry.phase = Phase::Ending);
    }

    /// Notes a failure; returns the wait before the next start.
    pub(crate) fn failed(&self, key: &str, was_ready: bool) -> Duration {
        let first_wait = self.times.first_wait;
        self.with(key, |entry| {
            entry.failed(was_ready, first_wait, Instant::now())
        })
    }

    /// The child is gone: true if a wake was noted, and the caller goes on.
    /// Otherwise the key has no thread from here on.
    pub(crate) fn start_again(&self, key: &str) -> bool {
        let again = self.with(key, |entry| {
            let again = std::mem::take(&mut entry.woken);
            entry.phase = if again {
                Phase::Starting
            } else {
                Phase::Absent
            };
            again
        });
        if !again {
            self.state().forget_old_failures();
        }
        again
    }

    /// No child can be started: the key has none and no thread from here on.
    pub(crate) fn give_up(&self, key: &str) {
        self.with(key, |entry| {
            entry.phase = Phase::Absent;
            entry.woken = false;
        });
    }

    pub(crate) fn taken_over(&self) {
        self.state().taken_over = true;
    }
}

fn start_worker(
    workers: &mut Vec<Worker>,
    work: impl FnOnce(Receiver<Infallible>, Watched) + Send + 'static,
) -> io::Result<()> {
    let (stop, stopped) = channel();
    let watched = Watched::default();
    let thread = std::thread::Builder::new()
        .name("iso4-child".to_string())
        .spawn({
            let watched = Arc::clone(&watched);
            move || work(stopped, watched)
        })?;
    workers.retain(|w| !w.thread.is_finished());
    workers.push(Worker {
        stop,
        watched,
        thread,
    });
    Ok(())
}

/// One thread stays for the host.
fn child_cores(threads: usize) -> usize {
    threads.saturating_sub(1).max(1)
}

#[derive(Debug)]
struct Backoff {
    next: Duration,
    /// When the last failure was, and the wait after it.
    failed: Option<(Instant, Duration)>,
}

impl Backoff {
    fn new(first: Duration) -> Self {
        Self {
            next: first,
            failed: None,
        }
    }

    fn wait_after(&mut self, now: Instant) -> Duration {
        let wait = self.next;
        self.next = (wait * 2).min(BACKOFF_MAX);
        self.failed = Some((now, wait));
        wait
    }

    /// None after the first crash, then as [`Backoff::wait_after`] from `first` on.
    fn wait_after_crash(&mut self, first: Duration, now: Instant) -> Duration {
        let since = self.failed.map(|(at, _)| now.saturating_duration_since(at));
        if since.is_some_and(|since| since < QUIET_PERIOD) {
            return self.wait_after(now);
        }
        self.next = first;
        self.failed = Some((now, Duration::ZERO));
        Duration::ZERO
    }

    fn left(&self, now: Instant) -> Duration {
        self.failed
            .map(|(at, wait)| wait.saturating_sub(now.saturating_duration_since(at)))
            .unwrap_or_default()
    }

    /// False once the last failure no longer counts.
    fn is_running(&self, now: Instant) -> bool {
        self.failed
            .is_some_and(|(at, wait)| now.saturating_duration_since(at) < wait + QUIET_PERIOD)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(name: &str) -> (Shared, crate::layout::tests::TempDir) {
        let dir = crate::layout::tests::TempDir::new(name);
        let layout = Layout::new(&dir.0);
        let incarnation = layout.next_incarnation().unwrap();
        let limits = PoolLimits { max_children: 1 };
        let (binary, times) = (PathBuf::new(), PoolTimes::default());
        let shared = Shared::new(incarnation, layout, binary, limits, channel().0, times).unwrap();
        (shared, dir)
    }

    /// A key at a time the test sets.
    struct Timed {
        entry: Entry,
        now: Instant,
    }

    impl Timed {
        fn new(shared: &Shared) -> Self {
            Self {
                entry: shared.new_entry(),
                now: Instant::now(),
            }
        }

        /// The wait in ms after a failure `later` than the last one.
        fn fails(&mut self, was_ready: bool, later: Duration) -> u128 {
            self.now += later;
            let wait = self.entry.failed(was_ready, BACKOFF_FIRST, self.now);
            assert_eq!(self.entry.wait_left(self.now), wait);
            wait.as_millis()
        }
    }

    const SECOND: Duration = Duration::from_secs(1);
    /// Longer than any wait.
    const MINUTE: Duration = Duration::from_secs(60);

    #[test]
    fn the_first_crash_has_no_wait_and_the_next_ones_double_it_to_its_cap() {
        let (shared, _dir) = shared("crashes");
        let mut key = Timed::new(&shared);
        let waits: Vec<u128> = (0..10).map(|_| key.fails(true, MINUTE)).collect();
        assert_eq!(
            waits,
            [0, 250, 500, 1000, 2000, 4000, 8000, 16000, 30000, 30000]
        );
        let left = |later| key.entry.wait_left(key.now + later);
        assert_eq!(left(SECOND), BACKOFF_MAX - SECOND);
        assert_eq!(left(BACKOFF_MAX), Duration::ZERO);
    }

    #[test]
    fn ten_minutes_without_a_crash_start_its_wait_over() {
        let (shared, _dir) = shared("quiet");
        let mut key = Timed::new(&shared);
        let short = QUIET_PERIOD - Duration::from_millis(1);
        let waits = [SECOND, SECOND, short, QUIET_PERIOD, SECOND];
        assert_eq!(
            waits.map(|later| key.fails(true, later)),
            [0, 250, 500, 0, 250]
        );
        // A failed start is no crash: it neither keeps the count nor ends it.
        key.fails(false, MINUTE);
        assert_eq!(key.fails(true, MINUTE), 500);
        key.fails(false, MINUTE);
        assert_eq!(key.fails(true, QUIET_PERIOD - MINUTE), 0);
    }

    #[test]
    fn a_failed_start_waits_from_the_first_time_on() {
        let (shared, _dir) = shared("starts");
        let mut key = Timed::new(&shared);
        let waits: Vec<u128> = (0..9).map(|_| key.fails(false, MINUTE)).collect();
        assert_eq!(
            waits,
            [250, 500, 1000, 2000, 4000, 8000, 16000, 30000, 30000]
        );
        // Also after a first crash, and what is left of a crash's wait counts.
        let mut key = Timed::new(&shared);
        assert_eq!(key.fails(true, SECOND), 0);
        assert_eq!(key.fails(false, SECOND), 250);
        let crashes = [SECOND; 4].map(|later| key.fails(true, later));
        assert_eq!(crashes, [250, 500, 1000, 2000]);
        assert_eq!(key.fails(false, Duration::from_millis(100)), 1900);
    }

    #[test]
    fn a_crash_still_counts_while_its_key_has_no_child() {
        let (shared, _dir) = shared("absent");
        assert_eq!(shared.failed("key", true), Duration::ZERO);
        assert!(!shared.start_again("key"));
        shared.ready("key", true);
        assert_eq!(shared.failed("key", true), BACKOFF_FIRST);
    }

    #[test]
    fn a_start_that_works_starts_only_the_wait_of_failed_starts_over() {
        let (shared, _dir) = shared("waits");
        let failed = |was_ready| shared.failed("key", was_ready);
        assert_eq!([false; 3].map(failed), [1, 2, 4].map(|n| BACKOFF_FIRST * n));
        shared.ready("key", true);
        assert_eq!(
            [true; 3].map(failed),
            [Duration::ZERO, BACKOFF_FIRST, BACKOFF_FIRST * 2]
        );
        // What is left of the wait after the crash still counts.
        assert!(failed(false) > BACKOFF_FIRST);
        shared.ready("key", true);
        assert_eq!(failed(true), BACKOFF_FIRST * 4);
        assert!(shared.wait_left("key") > BACKOFF_FIRST * 3);
        // No other key waits for this one.
        assert_eq!(shared.wait_left("another key"), Duration::ZERO);
        assert_eq!(shared.failed("another key", true), Duration::ZERO);
    }

    #[test]
    fn a_child_leaves_one_thread_free_if_there_is_more_than_one() {
        assert_eq!([1, 2, 3, 8].map(child_cores), [1, 1, 2, 7]);
    }

    #[test]
    fn the_oldest_failure_is_forgotten_above_the_bound() {
        let (shared, _dir) = shared("failures");
        // This one has a child: it is not among them.
        shared.ready("ready", true);
        let start = Instant::now();
        for n in 0..MAX_FAILURES + 2 {
            let key = n.to_string();
            shared.failed(&key, false);
            // Two readings of the clock can be equal.
            let at = start + Duration::from_millis(n as u64);
            shared.with(&key, |entry| {
                entry.starts.failed = Some((at, BACKOFF_FIRST));
            });
            assert!(!shared.start_again(&key));
            assert_eq!(
                shared.state().keys.len(),
                1 + (n + 1).min(MAX_FAILURES),
                "{n}"
            );
        }
        let state = shared.state();
        let known = |n: usize| state.keys.contains_key(&n.to_string());
        assert_eq!(
            [0, 1, 2, MAX_FAILURES + 1].map(known),
            [false, false, true, true]
        );
        assert!(state.keys.contains_key("ready"));
    }
}
