//! The core loops: `cores` threads share one ready queue of one-off runs
//! and warm instances. A thread takes the next one, locks its isolate, runs
//! one turn and parks it until an event, a deadline or a closed channel
//! wakes it.
#![expect(
    clippy::expect_used,
    reason = "not yet reworked: expect() still stands in for returned errors"
)]

use std::cell::{OnceCell, RefCell};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use crate::v8::instance::WarmBody;
use crate::v8::runloop::{end_error, OneoffRun, RoutedEvent, RunEvent, Step};
use crate::v8::{CallJob, RunError};

/// Fresh runs (one-offs, new warm instances, calls joining or reusing an
/// instance) that may wait for their first turn before new ones are refused
/// with `ERR_CAPACITY_CPU`, unless `EngineOptions::max_waiting` sets another.
pub const MAX_WAITING: usize = 1024;

/// Fresh runs are refused once the line's oldest entry arrived this long ago.
pub const FULL_AFTER: Duration = Duration::from_millis(20);

/// A loop thread's turn in progress: when it began, and the bound of the
/// guard armed in it (`None` before the first arm).
type Stamp = Mutex<Option<(Instant, Option<Instant>)>>;

thread_local! {
    /// This loop thread's stamp; unset on other threads.
    static STAMP: OnceCell<Arc<Stamp>> = const { OnceCell::new() };
}

/// A loop thread in a turn. Idle threads have none.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnStamp {
    pub started: Instant,
    /// The armed guard's wall deadline minus `started`. A CPU-only turn takes
    /// its CPU cap, at least `HANG_FLOOR`; a cleared guard adds `HANG_FLOOR`
    /// from the clear; a turn not yet armed takes `HANG_FLOOR`.
    pub wall_cap: Duration,
}

/// The least cap of a turn without a wall deadline.
const HANG_FLOOR: Duration = Duration::from_secs(10);

/// The least time between two returns of freed memory to the OS.
const TRIM_EVERY: Duration = Duration::from_millis(250);

/// The loop threads and their shared queue. Never shut down: the threads
/// hold it for the process's life.
pub struct Loops {
    state: Mutex<State>,
    /// Loop threads wait here for a ready run.
    ready: Condvar,
    /// The timer thread waits here for an earlier deadline.
    timer: Condvar,
    max_waiting: usize,
    full_after: Duration,
    /// One per loop thread.
    stamps: Vec<Arc<Stamp>>,
    /// An isolate was disposed and the memory not yet trimmed.
    trim_pending: AtomicBool,
    /// Set under `state`: the threads return.
    stop: AtomicBool,
    #[cfg(test)]
    trims: AtomicUsize,
}

/// What a loop thread takes a turn for.
enum Ready {
    Oneoff(Box<OneoffRun>),
    Warm(Arc<WarmUnit>),
}

struct State {
    /// Every waiting turn, served by arrival of what it serves, then by
    /// sequence; `true` marks a one-off that holds a first-turn place (warm
    /// jobs hold theirs).
    line: BTreeMap<(Instant, u64), (Ready, bool)>,
    seq: u64,
    /// Places held in `line` plus outstanding tickets.
    waiting: usize,
    /// Loop threads blocked waiting for work.
    idle: usize,
    parked: HashMap<u64, Parked>,
    /// Idle warm instances' next deadlines by unit id.
    timed: HashMap<u64, (Instant, Weak<WarmUnit>)>,
    /// Parked deadlines by run token or unit id; an entry is live only while
    /// it equals its run's `Parked::at` or its unit's `timed` entry.
    deadlines: BinaryHeap<Reverse<(Instant, u64)>>,
}

struct Parked {
    run: Box<OneoffRun>,
    at: Option<Instant>,
}

impl State {
    /// Stand `ready` in the line by the arrival `at` of what it serves.
    fn push(&mut self, at: Instant, ready: Ready, held: bool) {
        self.seq += 1;
        self.line.insert((at, self.seq), (ready, held));
    }
}

/// A place counted as waiting for a first turn; dropping it unsubmitted
/// frees the place.
pub struct Ticket {
    /// `None` once submitted: the queued run holds the place then.
    loops: Option<Arc<Loops>>,
}

impl Ticket {
    /// Queue the run for its first turn; it keeps the place until a loop
    /// takes it.
    pub fn submit(mut self, mut run: OneoffRun) {
        let loops = self.loops.take().expect("a ticket is submitted once");
        run.wake_on(&loops);
        let mut st = loops.lock();
        // Under the lock: a later abort finds the run queued.
        if let Some(error) = run.ending() {
            st.waiting -= 1;
            drop(st);
            run.answer(error);
            return;
        }
        st.push(Instant::now(), Ready::Oneoff(Box::new(run)), true);
        loops.ready.notify_one();
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if let Some(loops) = &self.loops {
            loops.lock().waiting -= 1;
        }
    }
}

/// The cap of an isolate being started; dropping it uncounts the bytes.
pub struct Starting {
    counter: Arc<AtomicU64>,
    bytes: u64,
}

impl Starting {
    pub fn new(counter: &Arc<AtomicU64>, bytes: u64) -> Self {
        counter.fetch_add(bytes, Ordering::Relaxed);
        Self {
            counter: Arc::clone(counter),
            bytes,
        }
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        self.counter.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

impl Loops {
    /// Put a warm instance on the loops. It holds no first-turn place: each
    /// job it is sent carries its own.
    pub fn warm(self: &Arc<Self>, body: impl FnOnce(WarmEvents) -> WarmBody) -> RunEventSender {
        let loops = Arc::clone(self);
        let (tx, rx) = crossbeam_channel::unbounded();
        let events = WarmEvents::new(rx);
        let unit = Arc::new(WarmUnit {
            id: crate::v8::alloc_run_token(),
            state: AtomicU8::new(IDLE),
            loops,
            body: Mutex::new(Some(body(events))),
            closed: OnceLock::new(),
            sweep: AtomicBool::new(false),
        });
        RunEventSender {
            tx,
            close: Arc::new(WarmClose(unit)),
        }
    }
}

/// The process's loops: `cores` threads, started once after V8. `Err` when
/// a thread could not be spawned; the next call tries again.
pub fn global() -> Result<Arc<Loops>, String> {
    static LOOPS: OnceLock<Arc<Loops>> = OnceLock::new();
    static STARTING: Mutex<()> = Mutex::new(());
    if let Some(loops) = LOOPS.get() {
        return Ok(Arc::clone(loops));
    }
    let _starting = STARTING.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(loops) = LOOPS.get() {
        return Ok(Arc::clone(loops));
    }
    crate::v8::init_platform();
    let loops = Loops::start(crate::v8::core_count(), crate::v8::max_waiting())?;
    Ok(Arc::clone(LOOPS.get_or_init(|| loops)))
}

impl Loops {
    /// Start `threads` loop threads and the timer thread. Start V8 first, and
    /// call this on the thread that started it or one that thread created
    /// afterwards: a thread inherits V8's memory protection key rights
    /// (x86_64 PKU) from its creator. Refused on a thread without them. On a
    /// failed spawn, threads already started return.
    pub fn start(threads: usize, max_waiting: usize) -> Result<Arc<Self>, String> {
        // Tests (this crate's, and others' through `testing`) contend for the
        // machine's cores: only the age test refuses by age.
        let full_after = if crate::native::unprotected() {
            Duration::MAX
        } else {
            FULL_AFTER
        };
        Self::start_with(threads, max_waiting, full_after)
    }

    fn start_with(
        threads: usize,
        max_waiting: usize,
        full_after: Duration,
    ) -> Result<Arc<Self>, String> {
        let v8_rights = V8_PKRU.load(Ordering::Relaxed);
        if let Some(here) = pkru().filter(|_| v8_rights != u32::MAX) {
            // An access-disable bit here that V8's thread does not have.
            if here & !v8_rights & 0x5555_5555 != 0 {
                return Err(
                    "core loops must start on the thread that started V8 or one it \
                     created afterwards: this thread lacks V8's memory protection key"
                        .to_string(),
                );
            }
        }
        let loops = Arc::new(Self {
            state: Mutex::new(State {
                line: BTreeMap::new(),
                seq: 0,
                waiting: 0,
                idle: 0,
                parked: HashMap::new(),
                timed: HashMap::new(),
                deadlines: BinaryHeap::new(),
            }),
            ready: Condvar::new(),
            timer: Condvar::new(),
            max_waiting,
            full_after,
            stamps: (0..threads.max(1))
                .map(|_| Arc::new(Mutex::new(None)))
                .collect(),
            trim_pending: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            #[cfg(test)]
            trims: AtomicUsize::new(0),
        });
        for (i, stamp) in loops.stamps.iter().enumerate() {
            let me = Arc::clone(&loops);
            let stamp = Arc::clone(stamp);
            if let Err(e) = std::thread::Builder::new()
                .name(format!("iso4-core-{i}"))
                .spawn(move || me.serve(stamp))
            {
                loops.stop();
                return Err(format!("could not spawn a core loop thread: {e}"));
            }
        }
        let me = Arc::clone(&loops);
        if let Err(e) = std::thread::Builder::new()
            .name("iso4-core-timer".to_string())
            .spawn(move || me.time())
        {
            loops.stop();
            return Err(format!("could not spawn the core timer thread: {e}"));
        }
        Ok(loops)
    }

    /// Make every thread of loops that never served return.
    fn stop(&self) {
        let st = self.lock();
        self.stop.store(true, Ordering::SeqCst);
        drop(st);
        self.ready.notify_all();
        self.timer.notify_all();
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Count one more fresh run waiting for its first turn. `Err` says why
    /// the cores are full: the line's oldest entry, of any kind, arrived over
    /// `full_after` ago, or `max_waiting` fresh runs wait.
    pub fn reserve(self: &Arc<Self>) -> Result<Ticket, String> {
        let mut st = self.lock();
        if let Some(((oldest, _), _)) = st.line.first_key_value() {
            if oldest.elapsed() > self.full_after {
                return Err(format!(
                    "the oldest waiting turn has waited over {}ms for a CPU; nothing \
                     ran, retry when load falls",
                    self.full_after.as_millis()
                ));
            }
        }
        if st.waiting >= self.max_waiting {
            return Err(format!(
                "{} runs already wait for a CPU; nothing ran, retry when load falls",
                self.max_waiting
            ));
        }
        st.waiting += 1;
        Ok(Ticket {
            loops: Some(Arc::clone(self)),
        })
    }

    /// A loop thread waits for work that no line entry will take first.
    pub fn core_free(&self) -> bool {
        let st = self.lock();
        st.idle > st.line.len()
    }

    /// Requeue `token` if it is parked; a run that is queued or in a turn
    /// sees the news when it next parks.
    fn wake(&self, token: u64) {
        let mut st = self.lock();
        if let Some(mut p) = st.parked.remove(&token) {
            st.push(p.run.arrival(p.at), Ready::Oneoff(p.run), false);
            self.ready.notify_one();
        }
    }

    /// A Terminate or a lost connection for `token`: a queued or parked run
    /// leaves its queue and is answered now, without a core; a run in a turn
    /// is answered when it parks.
    fn end_run(&self, token: u64) {
        let (mut run, error) = {
            let mut st = self.lock();
            let st = &mut *st;
            if let Some(p) = st.parked.get_mut(&token) {
                let Some(error) = p.run.ending() else {
                    // Grace: the abort is a turn.
                    let mut p = st.parked.remove(&token).expect("found above");
                    st.push(p.run.arrival(p.at), Ready::Oneoff(p.run), false);
                    self.ready.notify_one();
                    return;
                };
                (st.parked.remove(&token).expect("found above").run, error)
            } else if let Some((key, error)) = st.line.iter_mut().find_map(|(key, e)| {
                oneoff_of(&mut e.0, token).and_then(|run| run.ending().map(|error| (*key, error)))
            }) {
                let (ready, held) = st.line.remove(&key).expect("found above");
                if held {
                    st.waiting -= 1;
                }
                let Ready::Oneoff(run) = ready else {
                    unreachable!("found as a one-off")
                };
                (run, error)
            } else {
                return;
            }
        };
        // Outside the lock: the answer goes out on the run's link.
        if run.answer(error) {
            let mut st = self.lock();
            st.push(run.arrival(None), Ready::Oneoff(run), false);
            self.ready.notify_one();
        }
    }

    fn park(&self, mut run: Box<OneoffRun>, at: Option<Instant>) {
        let mut st = self.lock();
        // Under the lock: a later abort finds the run parked.
        if let Some(error) = run.ending() {
            drop(st);
            if run.answer(error) {
                // On a loop thread already: tear it down here.
                run.turn();
            }
            return;
        }
        // Under the lock: a send or close after this check finds the run parked.
        if run.has_news() || at.is_some_and(|at| at <= Instant::now()) {
            st.push(run.arrival(at), Ready::Oneoff(run), false);
            self.ready.notify_one();
            return;
        }
        let token = run.token();
        if let Some(at) = at {
            self.add_deadline(&mut st, at, token);
        }
        st.parked.insert(token, Parked { run, at });
    }

    fn add_deadline(&self, st: &mut State, at: Instant, key: u64) {
        // Past twice the live keys plus 1024 entries, keep one entry per live
        // key: the heap stays O(live keys), compaction amortized O(1).
        if st.deadlines.len() > 2 * (st.parked.len() + st.timed.len()) + 1024 {
            let State {
                deadlines,
                parked,
                timed,
                ..
            } = st;
            let mut kept = HashSet::new();
            deadlines.retain(|&Reverse((at, t))| {
                (parked.get(&t).is_some_and(|p| p.at == Some(at))
                    || timed.get(&t).is_some_and(|w| w.0 == at))
                    && kept.insert(t)
            });
        }
        let earlier = st.deadlines.peek().is_none_or(|Reverse((e, _))| at < *e);
        st.deadlines.push(Reverse((at, key)));
        if earlier {
            self.timer.notify_one();
        }
    }

    /// Queue a warm instance that went Queued by the arrival `at` of what
    /// its next turn serves. Its jobs hold their own places.
    fn enqueue(&self, st: &mut State, unit: Arc<WarmUnit>, at: Instant) {
        st.timed.remove(&unit.id);
        st.push(at, Ready::Warm(unit), false);
        self.ready.notify_one();
    }

    /// Queue a unit straight from its turn for another one.
    fn requeue(&self, st: &mut State, unit: Arc<WarmUnit>, at: Instant) {
        unit.state.store(QUEUED, Ordering::SeqCst);
        self.enqueue(st, unit, at);
    }

    /// The loop threads in a turn now.
    pub fn turn_stamps(&self) -> Vec<TurnStamp> {
        self.stamps
            .iter()
            .filter_map(|s| *s.lock().unwrap_or_else(|p| p.into_inner()))
            .map(|(started, deadline)| TurnStamp {
                started,
                wall_cap: deadline.map_or(HANG_FLOOR, |d| d.saturating_duration_since(started)),
            })
            .collect()
    }

    fn serve(self: Arc<Self>, stamp: Arc<Stamp>) {
        STAMP.with(|s| s.set(Arc::clone(&stamp)).ok());
        loop {
            let ready = {
                let mut st = self.lock();
                loop {
                    if self.stop.load(Ordering::SeqCst) {
                        return;
                    }
                    if let Some((_, (ready, held))) = st.line.pop_first() {
                        if held {
                            st.waiting -= 1;
                        }
                        break Some(ready);
                    }
                    // Idle with a trim pending: wake when it is due.
                    st = match self.trim_due() {
                        Some(due) => {
                            let wait = due.saturating_duration_since(Instant::now());
                            if wait.is_zero() {
                                break None;
                            }
                            st.idle += 1;
                            self.ready
                                .wait_timeout(st, wait)
                                .unwrap_or_else(|p| p.into_inner())
                                .0
                        }
                        None => {
                            st.idle += 1;
                            self.ready.wait(st).unwrap_or_else(|p| p.into_inner())
                        }
                    };
                    st.idle -= 1;
                }
            };
            let Some(ready) = ready else {
                self.trim_if_due();
                continue;
            };
            *stamp.lock().unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), None));
            match ready {
                Ready::Oneoff(mut run) => match run.turn() {
                    Step::Park(at) => self.park(run, at),
                    Step::Done => drop(run),
                },
                Ready::Warm(unit) => self.warm_turn(unit),
            }
            *stamp.lock().unwrap_or_else(|p| p.into_inner()) = None;
            self.trim_if_due();
        }
    }

    /// One turn of a warm instance, then requeue it, park it Idle with its
    /// next deadline, or dispose of it.
    fn warm_turn(&self, unit: Arc<WarmUnit>) {
        debug_assert_eq!(unit.state.load(Ordering::SeqCst), QUEUED);
        unit.state.store(RUNNING, Ordering::SeqCst);
        let mut slot = unit.body.lock().unwrap_or_else(|p| p.into_inner());
        let body = slot.as_mut().expect("a queued unit has its body");
        // A send that found the body in use left its sweep to this turn.
        if unit.sweep.swap(false, Ordering::SeqCst) {
            body.sweep_ended();
        }
        let step = body.turn();
        // A send that found the body in this turn left its sweep: answer
        // now, before a Done drops the jobs it ends.
        if unit.sweep.swap(false, Ordering::SeqCst) {
            body.sweep_ended();
        }
        if body.take_disposal() {
            self.trim_pending.store(true, Ordering::SeqCst);
        }
        let at = match step {
            Step::Done => {
                let mut body = slot.take();
                // A sweep left since the last swap; a later one falls to the drop (Internal).
                if unit.sweep.swap(false, Ordering::SeqCst) {
                    if let Some(body) = body.as_mut() {
                        body.sweep_ended();
                    }
                }
                unit.state.store(DONE, Ordering::SeqCst);
                drop(slot);
                let had_isolate = body.as_ref().is_some_and(WarmBody::had_isolate);
                // Disposes the isolate, outside every lock.
                drop(body);
                if had_isolate {
                    self.trim_pending.store(true, Ordering::SeqCst);
                }
                return;
            }
            Step::Park(at) => at,
        };
        // The earliest of its next message, its close and its due deadline.
        let next = |body: &WarmBody| {
            let now = Instant::now();
            [
                body.next_at(),
                unit.closed.get().copied(),
                at.filter(|&at| at <= now),
            ]
            .into_iter()
            .flatten()
            .min()
        };
        let arrival = next(body);
        // Under `slot` (one loop thread per body): the turn may have locked
        // the state too, never the other way round.
        let mut st = self.lock();
        if let Some(arrival) = arrival {
            self.requeue(&mut st, Arc::clone(&unit), arrival);
            return;
        }
        // A send or close since the peek left NEWS.
        if unit
            .state
            .compare_exchange(RUNNING, IDLE, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            let arrival = next(body).unwrap_or_else(Instant::now);
            self.requeue(&mut st, Arc::clone(&unit), arrival);
            return;
        }
        if let Some(at) = at {
            st.timed.insert(unit.id, (at, Arc::downgrade(&unit)));
            self.add_deadline(&mut st, at, unit.id);
        }
    }

    /// When this loop's pending trim is due; `None` when none is pending.
    fn trim_due(&self) -> Option<Instant> {
        if !self.trim_pending.load(Ordering::SeqCst) {
            return None;
        }
        let last = *TRIMMED_AT.lock().unwrap_or_else(|p| p.into_inner());
        Some(last.map_or_else(Instant::now, |t| t + TRIM_EVERY))
    }

    /// Trim if a disposal is pending and the process has not trimmed within
    /// `TRIM_EVERY`; a later turn or idle wake retries. Call outside every lock.
    fn trim_if_due(&self) {
        if !self.trim_pending.load(Ordering::SeqCst) {
            return;
        }
        let now = Instant::now();
        {
            let mut at = TRIMMED_AT.lock().unwrap_or_else(|p| p.into_inner());
            if at.is_some_and(|t| now < t + TRIM_EVERY) {
                return;
            }
            *at = Some(now);
            // Cleared before the trim: a disposal after this sets it again.
            self.trim_pending.store(false, Ordering::SeqCst);
        }
        trim_malloc_arenas();
        #[cfg(test)]
        self.trims.fetch_add(1, Ordering::SeqCst);
    }

    fn time(self: Arc<Self>) {
        let mut st = self.lock();
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return;
            }
            let now = Instant::now();
            // Dropped once the lock is released: one may be the last reference.
            let mut not_queued = Vec::new();
            while let Some(&Reverse((at, key))) = st.deadlines.peek() {
                if at > now {
                    break;
                }
                st.deadlines.pop();
                if st.parked.get(&key).is_some_and(|p| p.at == Some(at)) {
                    let mut p = st.parked.remove(&key).expect("checked above");
                    st.push(p.run.arrival(p.at), Ready::Oneoff(p.run), false);
                    self.ready.notify_one();
                } else if st.timed.get(&key).is_some_and(|w| w.0 == at) {
                    let (_, unit) = st.timed.remove(&key).expect("checked above");
                    if let Some(unit) = unit.upgrade() {
                        if unit.mark_queued() {
                            self.enqueue(&mut st, unit, at);
                        } else {
                            not_queued.push(unit);
                        }
                    }
                }
            }
            if !not_queued.is_empty() {
                drop(st);
                drop(not_queued);
                st = self.lock();
            }
            st = match st.deadlines.peek() {
                Some(&Reverse((at, _))) => {
                    let wait = at.saturating_duration_since(Instant::now());
                    self.timer
                        .wait_timeout(st, wait)
                        .unwrap_or_else(|p| p.into_inner())
                        .0
                }
                None => self.timer.wait(st).unwrap_or_else(|p| p.into_inner()),
            };
        }
    }
}

/// Record the bound of a guard armed on this thread into its turn stamp: the
/// wall deadline, else the CPU cap, never under `HANG_FLOOR`.
/// A no-op off the loop threads.
pub(super) fn stamp_arm(wall_deadline: Option<Instant>, cpu_cap_ms: u32, now: Instant) {
    let cpu_only = || now + Duration::from_millis(u64::from(cpu_cap_ms)).max(HANG_FLOOR);
    let deadline = wall_deadline.unwrap_or_else(cpu_only);
    with_stamp(|d| *d = Some(deadline));
}

/// The guard on this thread was cleared: the rest of the turn (teardown,
/// output) gets at least `HANG_FLOOR` from now.
pub(super) fn stamp_cleared() {
    let later = Instant::now() + HANG_FLOOR;
    with_stamp(|d| *d = Some(d.map_or(later, |old| old.max(later))));
}

fn with_stamp(f: impl FnOnce(&mut Option<Instant>)) {
    STAMP.with(|s| {
        if let Some(stamp) = s.get() {
            if let Some((_, d)) = stamp.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
                f(d);
            }
        }
    });
}

/// The PKRU of the thread that started V8; `u32::MAX` before that or without PKU.
static V8_PKRU: AtomicU32 = AtomicU32::new(u32::MAX);

/// Record this thread, which just started V8, as the one with V8's key rights.
pub(super) fn note_v8_thread() {
    if let Some(rights) = pkru() {
        V8_PKRU.store(rights, Ordering::Relaxed);
    }
}

/// This thread's protection key rights; `None` without OS support (OSPKE).
pub(crate) fn pkru() -> Option<u32> {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::{__cpuid_count, __get_cpuid_max};
        // CPUID leaf 7, ECX bit 4: the OS enabled protection keys.
        #[allow(
            unused_unsafe,
            reason = "the cpuid intrinsics are safe on newer toolchains"
        )]
        // SAFETY: every x86_64 CPU has CPUID, which only reads registers; leaf 7
        // is read only when the highest leaf covers it.
        let ospke = unsafe { __get_cpuid_max(0) }.0 >= 7
            && unsafe { __cpuid_count(7, 0) }.ecx & (1 << 4) != 0;
        if !ospke {
            return None;
        }
        let rights: u32;
        // SAFETY: RDPKRU with ECX = 0 only reads PKRU; OSPKE is checked above.
        unsafe {
            std::arch::asm!("rdpkru", in("ecx") 0, out("eax") rights, out("edx") _,
                options(nomem, nostack, preserves_flags));
        }
        Some(rights)
    }
    #[cfg(not(target_arch = "x86_64"))]
    None
}

/// The one-off run `token` in a queue entry.
fn oneoff_of(ready: &mut Ready, token: u64) -> Option<&mut OneoffRun> {
    match ready {
        Ready::Oneoff(run) if run.token() == token => Some(run),
        _ => None,
    }
}

/// When the process last returned freed memory to the OS.
static TRIMMED_AT: Mutex<Option<Instant>> = Mutex::new(None);

/// Return free malloc arenas to the OS so the RSS meter — the signal
/// every watermark acts on — sees a disposal.
fn trim_malloc_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: no arguments to get wrong, and glibc takes the arena locks
    // itself. Its one precondition is the call site: never from a signal
    // handler or a malloc hook. This is a loop thread after a turn.
    unsafe {
        libc::malloc_trim(0);
    }
}

// ── A warm instance on the loops ────────────────────────────────────────────

/// Waiting for a message or deadline; nothing queued.
const IDLE: u8 = 0;
/// In a queue for a turn.
const QUEUED: u8 = 1;
/// In a turn.
const RUNNING: u8 = 2;
/// In a turn, and a message came meanwhile.
const NEWS: u8 = 3;
/// Disposed.
const DONE: u8 = 4;

/// A warm instance as one schedulable unit, however many runs it serves.
/// Its state admits one loop thread at a time to its body.
struct WarmUnit {
    /// Its key on the deadline heap, from the run-token space.
    id: u64,
    state: AtomicU8,
    loops: Arc<Loops>,
    /// `None` once disposed.
    body: Mutex<Option<WarmBody>>,
    /// When the last sender went.
    closed: OnceLock<Instant>,
    /// A Terminate or a lost connection came: a job it ends may still wait
    /// in the channel.
    sweep: AtomicBool,
}

impl WarmUnit {
    /// Idle → Queued; a unit in a turn is marked to take another.
    fn mark_queued(&self) -> bool {
        let mut s = self.state.load(Ordering::SeqCst);
        loop {
            let next = match s {
                IDLE => QUEUED,
                RUNNING => NEWS,
                _ => return false,
            };
            match self
                .state
                .compare_exchange(s, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return next == QUEUED,
                Err(now) => s = now,
            }
        }
    }

    /// The waker's message, or the close, arrived at `at` at the head of an
    /// empty channel.
    fn wake(self: &Arc<Self>, at: Instant) {
        if self.mark_queued() {
            // An earlier sender may have lost the wake to this one: queue by the head.
            let at = match self.body.try_lock() {
                Ok(slot) => slot
                    .as_ref()
                    .and_then(WarmBody::next_at)
                    .map_or(at, |head| head.min(at)),
                Err(_) => at,
            };
            let mut st = self.loops.lock();
            self.loops.enqueue(&mut st, Arc::clone(self), at);
        }
    }
}

/// Marks the channel closed and wakes the unit when the last sender drops.
struct WarmClose(Arc<WarmUnit>);

impl Drop for WarmClose {
    fn drop(&mut self) {
        let at = *self.0.closed.get_or_init(Instant::now);
        self.0.wake(at);
    }
}

/// A warm instance's one ordered channel: jobs, all of its runs' events and
/// the registry's Retire, so per-run ordering is channel FIFO. A send wakes
/// the instance, and so does dropping the last clone.
#[derive(Clone)]
pub struct RunEventSender {
    // Before `close`: the channel is disconnected when the last wake fires.
    tx: crossbeam_channel::Sender<RoutedEvent>,
    close: Arc<WarmClose>,
}

impl RunEventSender {
    /// `Err` gives the event back once the instance is gone.
    pub fn send(
        &self,
        event: RoutedEvent,
    ) -> Result<(), crossbeam_channel::SendError<RoutedEvent>> {
        let at = event.at;
        let ends = end_error(&event.event).is_some();
        self.tx.send(event)?;
        let unit = &self.close.0;
        if ends {
            unit.sweep.store(true, Ordering::SeqCst);
            // Not in a turn: answer a job it ends now; else the next turn does.
            if let Ok(mut slot) = unit.body.try_lock() {
                if unit.sweep.swap(false, Ordering::SeqCst) {
                    if let Some(body) = slot.as_mut() {
                        body.sweep_ended();
                    }
                }
            }
        }
        unit.wake(at);
        Ok(())
    }

    /// The instance is in a turn or waits in the line for one.
    pub fn running_js(&self) -> bool {
        matches!(
            self.close.0.state.load(Ordering::SeqCst),
            QUEUED | RUNNING | NEWS
        )
    }

    /// Test seam: mark an unstarted instance as waiting for a turn, or not.
    #[cfg(test)]
    pub fn set_queued_for_test(&self, on: bool) {
        let (from, to) = if on { (IDLE, QUEUED) } else { (QUEUED, IDLE) };
        let _ = self
            .close
            .0
            .state
            .compare_exchange(from, to, Ordering::SeqCst, Ordering::SeqCst);
    }

    /// No message waits, in the channel or taken out early.
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        // Held, no turn moves a message between the channel and the head.
        let slot = self.close.0.body.lock().unwrap_or_else(|p| p.into_inner());
        self.tx.is_empty() && slot.as_ref().is_none_or(WarmBody::taken_none)
    }
}

/// A warm instance's end of its channel.
pub struct WarmEvents {
    rx: crossbeam_channel::Receiver<RoutedEvent>,
    /// Messages taken early, in order: to queue the unit's next turn by
    /// arrival, or by a sweep.
    head: RefCell<VecDeque<RoutedEvent>>,
}

impl WarmEvents {
    pub(super) fn new(rx: crossbeam_channel::Receiver<RoutedEvent>) -> Self {
        Self {
            rx,
            head: RefCell::new(VecDeque::new()),
        }
    }

    /// No message was taken out early.
    #[cfg(test)]
    pub(super) fn head_is_empty(&self) -> bool {
        self.head.borrow().is_empty()
    }

    pub(super) fn try_recv(&self) -> Result<RoutedEvent, crossbeam_channel::TryRecvError> {
        match self.head.borrow_mut().pop_front() {
            Some(routed) => Ok(routed),
            None => self.rx.try_recv(),
        }
    }

    /// When the next message arrived; `None` when none waits.
    pub(super) fn next_at(&self) -> Option<Instant> {
        let mut head = self.head.borrow_mut();
        if head.is_empty() {
            head.extend(self.rx.try_recv().ok());
        }
        head.front().map(|r| r.at)
    }

    /// For each Terminate or lost connection waiting for a run `live` accepts:
    /// drop that run's earlier messages, keep the end message, and return
    /// it with its error, its arrival and `arrival` of the first earlier
    /// message.
    pub(super) fn take_before_end<A>(
        &self,
        live: impl Fn(u64) -> bool,
        arrival: impl Fn(&RoutedEvent) -> A,
    ) -> Vec<(u64, RunError, Instant, Option<A>)> {
        let mut head = self.head.borrow_mut();
        head.extend(self.rx.try_iter());
        let mut ended = Vec::new();
        let mut tokens = HashSet::new();
        let mut firsts = HashMap::new();
        for routed in head.iter() {
            match end_error(&routed.event) {
                Some(error) => {
                    if !tokens.contains(&routed.token) && live(routed.token) {
                        tokens.insert(routed.token);
                        let first = firsts.get(&routed.token).copied().map(&arrival);
                        ended.push((routed.token, error, routed.at, first));
                    }
                }
                None => {
                    firsts.entry(routed.token).or_insert(routed);
                }
            }
        }
        if !ended.is_empty() {
            let mut reached = HashSet::new();
            head.retain(|routed| {
                if !tokens.contains(&routed.token) || reached.contains(&routed.token) {
                    return true;
                }
                let end = end_error(&routed.event).is_some();
                if end {
                    reached.insert(routed.token);
                }
                end
            });
        }
        ended
    }

    /// Take out every waiting job a later Terminate or lost connection
    /// ends, with that message and its error.
    pub(super) fn take_ended(&self) -> Vec<(Box<CallJob>, RunError)> {
        let mut head = self.head.borrow_mut();
        head.extend(self.rx.try_iter());
        let mut queued = HashSet::new();
        let mut ended = HashMap::new();
        for routed in head.iter() {
            if matches!(routed.event, RunEvent::Job(_)) {
                queued.insert(routed.token);
            } else if queued.contains(&routed.token) {
                if let Some(error) = end_error(&routed.event) {
                    ended.entry(routed.token).or_insert(error);
                }
            }
        }
        if ended.is_empty() {
            return Vec::new();
        }
        let mut jobs = Vec::new();
        let mut kept = VecDeque::with_capacity(head.len());
        for routed in head.drain(..) {
            match routed.event {
                RunEvent::Job(job) if ended.contains_key(&routed.token) => {
                    jobs.push((job, routed.token));
                }
                // The job's other messages go with it.
                RunEvent::Host(_) if ended.contains_key(&routed.token) => {}
                event => kept.push_back(RoutedEvent { event, ..routed }),
            }
        }
        *head = kept;
        jobs.into_iter()
            .map(|(job, token)| (job, ended.remove(&token).expect("collected above")))
            .collect()
    }
}

// ── A one-off run's event channel ───────────────────────────────────────────

/// Where the senders of one run's channel find the run once it is queued.
#[derive(Default)]
struct WakeCell {
    target: OnceLock<(Weak<Loops>, u64)>,
    /// When the last sender went.
    closed_at: OnceLock<Instant>,
    /// A Terminate or a lost connection was sent.
    ended: AtomicBool,
}

impl WakeCell {
    fn wake(&self) {
        if let Some((loops, token)) = self.target.get() {
            if let Some(loops) = loops.upgrade() {
                loops.wake(*token);
            }
        }
    }

    fn end(&self) {
        if let Some((loops, token)) = self.target.get() {
            if let Some(loops) = loops.upgrade() {
                loops.end_run(*token);
            }
        }
    }
}

/// Marks the channel closed and wakes the run when the last sender drops.
struct CloseOnDrop(Arc<WakeCell>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.closed_at.set(Instant::now()).ok();
        self.0.wake();
    }
}

/// A one-off run's event sender: a send wakes the run if it is parked, and
/// so does dropping the last clone.
#[derive(Clone)]
pub struct OneoffSender {
    // Before `close`: the channel is disconnected when the last wake fires.
    tx: crossbeam_channel::Sender<RoutedEvent>,
    close: Arc<CloseOnDrop>,
}

impl OneoffSender {
    pub fn send(&self, event: RoutedEvent) {
        let ends = end_error(&event.event).is_some();
        if self.tx.send(event).is_ok() {
            if ends {
                self.close.0.ended.store(true, Ordering::SeqCst);
                self.close.0.end();
            } else {
                self.close.0.wake();
            }
        }
    }
}

/// The run's end of its event channel.
#[derive(Clone)]
pub struct OneoffReceiver {
    pub(super) rx: crossbeam_channel::Receiver<RoutedEvent>,
    cell: Arc<WakeCell>,
}

impl OneoffReceiver {
    /// An event is queued or every sender is gone.
    pub(super) fn has_news(&self) -> bool {
        !self.rx.is_empty() || self.cell.closed_at.get().is_some()
    }

    /// A Terminate or a lost connection was sent on the channel.
    pub(super) fn ended(&self) -> bool {
        self.cell.ended.load(Ordering::SeqCst)
    }

    /// When the last sender went, if it has.
    pub(super) fn closed_at(&self) -> Option<Instant> {
        self.cell.closed_at.get().copied()
    }

    /// Wake `token` on `loops` from now on.
    pub(super) fn wake_on(&self, loops: &Arc<Loops>, token: u64) {
        self.cell.target.set((Arc::downgrade(loops), token)).ok();
    }
}

/// A fresh channel for one one-off run.
pub fn oneoff_channel() -> (OneoffSender, OneoffReceiver) {
    let (tx, rx) = crossbeam_channel::unbounded();
    let cell = Arc::new(WakeCell::default());
    (
        OneoffSender {
            tx,
            close: Arc::new(CloseOnDrop(Arc::clone(&cell))),
        },
        OneoffReceiver { rx, cell },
    )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU32;
    use std::time::Duration;

    use super::*;
    use crate::link::{Inbound, NoopObserver, Observer, Outbound};
    use crate::testval::TestValue as WireValue;
    use crate::types::{HostGlobalDef, TerminateMode};
    use crate::v8::testsupport::{
        again_if, bridge_resp_ok, get_default, get_field, stamped_link, test_io, until_in_order,
        Attempt, Ended as Checked, Held, MayEnd, TestHost, Wait,
    };
    use crate::v8::{
        init_platform, FailureOutput, GraceReport, GraceStatus, Limits, OneoffRun, Output,
        RunError, RunIo,
    };

    type Ended = (Result<Output, FailureOutput>, Option<u64>, Instant);

    const WAIT: Duration = Duration::from_secs(30);

    impl Loops {
        /// Stops loops of a test's own once their only instance is marked as done.
        pub(crate) fn stop_after(&self, instance: RunEventSender) {
            let start = Instant::now();
            while instance.close.0.state.load(Ordering::SeqCst) != DONE {
                if gave_up(start) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            self.stop();
        }

        /// Stops the one loop of a test's own that has only ended runs left.
        /// A last run goes behind them: once it ends, the core has also torn
        /// down those that were answered without it.
        pub(crate) fn stop_idle(self: &Arc<Self>) {
            let start = Instant::now();
            let ticket = loop {
                match self.reserve() {
                    Ok(ticket) => break ticket,
                    Err(_) if gave_up(start) => return,
                    Err(_) => std::thread::sleep(Duration::from_millis(1)),
                }
            };
            let last = submit_on(ticket, "", limits(5_000), RunIo::None);
            let ended = loop {
                match last.try_recv() {
                    Ok((result, ..)) => break result,
                    Err(_) if gave_up(start) => return,
                    Err(_) => std::thread::sleep(Duration::from_millis(1)),
                }
            };
            self.stop();
            assert!(
                ended.is_ok() || std::thread::panicking(),
                "the last run failed"
            );
        }
    }

    /// Whether to leave the loops running: a failed test may have left a run
    /// that never ends. Otherwise they must get free.
    fn gave_up(start: Instant) -> bool {
        let failed = std::thread::panicking();
        assert!(
            failed || start.elapsed() < WAIT,
            "the core did not get free"
        );
        failed && start.elapsed() > Duration::from_secs(5)
    }

    fn loops(threads: usize, max_waiting: usize) -> Arc<Loops> {
        init_platform();
        Loops::start(threads, max_waiting).expect("start core loops")
    }

    fn limits(cpu_time_ms: u32) -> Limits {
        Limits {
            cpu_time_ms,
            wall_time_ms: 20_000,
            ..Default::default()
        }
    }

    /// Queue `code` on `loops` with the bridge global `myTool` when `io` is a
    /// channel; the receiver gets its end.
    fn submit(
        loops: &Arc<Loops>,
        code: &str,
        limits: Limits,
        io: RunIo,
    ) -> crossbeam_channel::Receiver<Ended> {
        let ticket = loops.reserve().expect("room for one more run");
        submit_on(ticket, code, limits, io)
    }

    fn submit_on(
        ticket: Ticket,
        code: &str,
        limits: Limits,
        io: RunIo,
    ) -> crossbeam_channel::Receiver<Ended> {
        submit_observed(ticket, code, limits, io, Arc::new(NoopObserver))
    }

    fn submit_observed(
        ticket: Ticket,
        code: &str,
        limits: Limits,
        io: RunIo,
        observer: Arc<dyn Observer>,
    ) -> crossbeam_channel::Receiver<Ended> {
        let globals = match io {
            RunIo::None => Vec::new(),
            _ => vec![HostGlobalDef::bridge("myTool")],
        };
        let (tx, rx) = crossbeam_channel::bounded(1);
        ticket.submit(OneoffRun::new(
            code.to_string(),
            "<iso4>".to_string(),
            limits,
            globals,
            Vec::new(),
            io,
            0,
            Arc::new(AtomicU32::new(0)),
            None,
            None,
            observer,
            None,
            None,
            Box::new(move |result, memory, _| {
                tx.send((result, memory, Instant::now())).ok();
                None
            }),
        ));
        rx
    }

    /// A run with its own host end.
    fn submit_io(
        loops: &Arc<Loops>,
        code: &str,
        limits: Limits,
    ) -> (crossbeam_channel::Receiver<Ended>, TestHost) {
        let (io, host) = test_io();
        let ticket = loops.reserve().expect("room for one more run");
        let done = submit_observed(ticket, code, limits, io, host.observer());
        (done, host)
    }

    fn called_with(args: &[u8], what: &str) -> bool {
        crate::testval::from_blob(args) == WireValue::Array(vec![WireValue::String(what.into())])
    }

    fn call_id(host: &TestHost) -> u32 {
        match host.recv() {
            Outbound::BridgeCall { call_id, .. } => call_id,
            other => panic!("expected a BridgeCall, got {other:?}"),
        }
    }

    fn ok(ended: Ended) -> Output {
        ended
            .0
            .unwrap_or_else(|f| panic!("expected success, got {:?}", f.error))
    }

    /// Holds a core from the moment its BridgeCall arrives until its CPU limit.
    const HOG: &str = "myTool(); for (;;) {}";

    fn start_hog(loops: &Arc<Loops>, cpu_time_ms: u32) -> crossbeam_channel::Receiver<Ended> {
        let (done, host) = submit_io(loops, HOG, limits(cpu_time_ms));
        call_id(&host);
        // Closing the host end changes nothing: the CPU kill ends the run.
        drop(host);
        done
    }

    /// A [`HOG`] that tells when it held its core.
    struct Hog {
        done: crossbeam_channel::Receiver<Ended>,
        host: TestHost,
        began: Instant,
    }

    /// Only for a hang: on half a processor that four tests share, 2600 ms of
    /// CPU take over 20 s.
    const HOG_WALL: Duration = Duration::from_secs(60);

    impl Hog {
        fn start(loops: &Arc<Loops>, cpu_time_ms: u32) -> Hog {
            let mut l = limits(cpu_time_ms);
            l.wall_time_ms = HOG_WALL.as_millis() as u32;
            let (done, host) = submit_io(loops, HOG, l);
            call_id(&host);
            let began = host.sent_at(0);
            Hog { done, host, began }
        }

        fn end(&self) -> Held {
            let ended = cpu_killed(self.done.recv_timeout(HOG_WALL + WAIT));
            let more = self.host.recv_timeout(Duration::ZERO);
            assert!(more.is_none(), "the hog calls once: {more:?}");
            Held {
                began: self.began,
                ended,
            }
        }
    }

    /// An abort is answered at `ended` without a core, from its sending on;
    /// `queued` is read once it is sent.
    fn answered(
        sent: Instant,
        queued: Instant,
        turn: Instant,
        from: Instant,
        ended: Checked,
    ) -> Wait {
        Wait {
            turn,
            queued,
            from,
            to: sent,
            resumed: sent,
            ended,
        }
    }

    /// The run goes on once the hog gives the core back.
    fn waited(held: &Held, turn: Instant, queued: Instant, from: Instant, ended: Checked) -> Wait {
        Wait {
            turn,
            queued,
            from,
            to: held.ended,
            resumed: held.ended,
            ended: ended.soon_after(held.ended),
        }
    }

    /// A wall limit of 1000 ms cannot be reached before this.
    fn boundary(submitted: Instant) -> Instant {
        submitted + Duration::from_millis(1_000)
    }

    fn expect_cpu_kill(done: &crossbeam_channel::Receiver<Ended>) -> Instant {
        cpu_killed(done.recv_timeout(WAIT))
    }

    fn cpu_killed(ended: Result<Ended, crossbeam_channel::RecvTimeoutError>) -> Instant {
        let (result, _, at) = ended.expect("the hog ends at its CPU limit");
        let failure = result.expect_err("the hog cannot succeed");
        assert!(
            matches!(failure.error, RunError::CpuTimeout),
            "{:?}",
            failure.error
        );
        at
    }

    #[test]
    fn at_most_cores_runs_compute_at_once() {
        let loops = loops(2, MAX_WAITING);
        let hogs = [start_hog(&loops, 300), start_hog(&loops, 300)];
        let short = submit(&loops, "export default 7", limits(5_000), RunIo::None);
        let ended = short.recv_timeout(WAIT).expect("the short run ends");
        let first_hog_end = hogs.iter().map(expect_cpu_kill).min().unwrap();
        assert!(
            ended.2 >= first_hog_end,
            "a third run computed beside two hogs on two cores"
        );
        assert_eq!(get_default(&ok(ended)).as_deref(), Some("7"));
    }

    #[test]
    fn a_parked_run_lets_another_run_compute() {
        let loops = loops(1, MAX_WAITING);
        let (parked, host) = submit_io(&loops, "export default await myTool()", limits(5_000));
        let id = call_id(&host);
        let compute = submit(
            &loops,
            "let n = 0; for (let i = 0; i < 100000; i++) n += i; export default n",
            limits(5_000),
            RunIo::None,
        );
        let out = ok(compute
            .recv_timeout(WAIT)
            .expect("the parked run kept the core"));
        assert_eq!(get_default(&out).as_deref(), Some("4999950000"));
        host.send(bridge_resp_ok(id, &WireValue::Number(42.0)));
        let out = ok(parked.recv_timeout(WAIT).unwrap());
        assert_eq!(get_default(&out).as_deref(), Some("42"));
    }

    #[test]
    fn nested_host_calls_do_not_deadlock_on_one_core() {
        // outer → host → middle run → host → inner run, all on one core.
        let loops = loops(1, MAX_WAITING);
        let (outer, outer_host) =
            submit_io(&loops, "export default (await myTool()) + 1", limits(5_000));
        let outer_call = call_id(&outer_host);
        let (middle, middle_host) = submit_io(
            &loops,
            "export default (await myTool()) * 10",
            limits(5_000),
        );
        let middle_call = call_id(&middle_host);
        let inner = submit(&loops, "export default 4", limits(5_000), RunIo::None);
        let out = ok(inner.recv_timeout(WAIT).expect("inner run starved"));
        assert_eq!(get_default(&out).as_deref(), Some("4"));
        middle_host.send(bridge_resp_ok(middle_call, &WireValue::Number(4.0)));
        let out = ok(middle.recv_timeout(WAIT).expect("middle run starved"));
        assert_eq!(get_default(&out).as_deref(), Some("40"));
        outer_host.send(bridge_resp_ok(outer_call, &WireValue::Number(40.0)));
        let out = ok(outer.recv_timeout(WAIT).expect("outer run starved"));
        assert_eq!(get_default(&out).as_deref(), Some("41"));
    }

    #[test]
    fn a_core_wait_after_a_source_close_is_not_wall_time() {
        let loops = loops(1, MAX_WAITING);
        let (parked, host) = submit_io(&loops, "export default await myTool()", limits(5_000));
        call_id(&host);
        let hog = start_hog(&loops, 500);
        drop(host);
        expect_cpu_kill(&hog);
        let failure = parked.recv_timeout(WAIT).unwrap().0.unwrap_err();
        assert!(
            matches!(failure.error, RunError::Internal(_)),
            "{:?}",
            failure.error
        );
        assert!(
            failure.duration_ms - failure.wall_time_ms >= 450.0,
            "the core wait was counted: wall {} ms, duration {} ms",
            failure.wall_time_ms,
            failure.duration_ms
        );
    }

    #[test]
    fn a_core_wait_after_a_reply_is_not_wall_time() {
        let loops = loops(1, MAX_WAITING);
        let (parked, host) = submit_io(&loops, "export default await myTool()", limits(5_000));
        let id = call_id(&host);
        let hog = start_hog(&loops, 500);
        host.send(bridge_resp_ok(id, &WireValue::Number(1.0)));
        expect_cpu_kill(&hog);
        let out = ok(parked.recv_timeout(WAIT).unwrap());
        assert!(
            out.duration_ms - out.wall_time_ms >= 450.0,
            "the core wait was counted: wall {} ms, duration {} ms",
            out.wall_time_ms,
            out.duration_ms
        );
    }

    #[test]
    fn a_timer_due_after_the_wall_boundary_does_not_fire_after_a_core_wait() {
        let loops = loops(1, MAX_WAITING);
        let mut l = limits(5_000);
        l.wall_time_ms = 200;
        let (run, host) = submit_io(
            &loops,
            "await new Promise(r => setTimeout(() => { myTool('fired'); r(); }, 300)); \
             export default 1",
            l,
        );
        let hog = start_hog(&loops, 450);
        expect_cpu_kill(&hog);
        let failure = run.recv_timeout(WAIT).unwrap().0.unwrap_err();
        assert!(
            matches!(failure.error, RunError::WallTimeout),
            "{:?}",
            failure.error
        );
        assert!(
            (failure.wall_time_ms - 200.0).abs() < 20.0,
            "wall {} ms",
            failure.wall_time_ms
        );
        assert!(
            host.recv_timeout(Duration::from_millis(50)).is_none(),
            "the timer fired past the wall"
        );
    }

    #[test]
    fn a_wall_boundary_inside_a_core_wait_ends_the_run_before_a_later_timer() {
        let loops = loops(1, MAX_WAITING);
        let mut l = limits(5_000);
        l.wall_time_ms = 100;
        let (run, host) = submit_io(
            &loops,
            "await new Promise(r => { setTimeout(() => {}, 10); \
             setTimeout(() => { myTool('late'); r(); }, 300); }); export default 1",
            l,
        );
        let hog = start_hog(&loops, 450);
        expect_cpu_kill(&hog);
        let failure = run.recv_timeout(WAIT).unwrap().0.unwrap_err();
        assert!(
            matches!(failure.error, RunError::WallTimeout),
            "{:?}",
            failure.error
        );
        assert!(
            (failure.wall_time_ms - 100.0).abs() < 20.0,
            "wall {} ms",
            failure.wall_time_ms
        );
        assert!(
            host.recv_timeout(Duration::from_millis(50)).is_none(),
            "the later timer fired past the wall"
        );
    }

    #[test]
    fn a_wall_boundary_inside_a_core_wait_ends_the_run_before_a_later_reply() {
        let loops = loops(1, MAX_WAITING);
        let mut l = limits(5_000);
        l.wall_time_ms = 100;
        let (run, host) = submit_io(
            &loops,
            "setTimeout(() => {}, 10); export default await myTool()",
            l,
        );
        let id = call_id(&host);
        let hog = start_hog(&loops, 450);
        std::thread::sleep(Duration::from_millis(300));
        host.send(bridge_resp_ok(id, &WireValue::Number(1.0)));
        expect_cpu_kill(&hog);
        let failure = run.recv_timeout(WAIT).unwrap().0.unwrap_err();
        assert!(
            matches!(failure.error, RunError::WallTimeout),
            "{:?}",
            failure.error
        );
        assert!(
            (failure.wall_time_ms - 100.0).abs() < 20.0,
            "wall {} ms",
            failure.wall_time_ms
        );
    }

    #[test]
    fn wall_counts_every_timer_after_a_core_wait() {
        let loops = loops(1, MAX_WAITING);
        let (run, _host) = submit_io(
            &loops,
            "await new Promise(r => { setTimeout(() => {}, 10); setTimeout(r, 150); }); \
             export default 1",
            limits(5_000),
        );
        let hog = start_hog(&loops, 450);
        expect_cpu_kill(&hog);
        let out = ok(run.recv_timeout(WAIT).unwrap());
        assert!(
            (140.0..300.0).contains(&out.wall_time_ms),
            "wall {} ms, duration {} ms",
            out.wall_time_ms,
            out.duration_ms
        );
    }

    #[test]
    fn an_abort_while_queued_for_a_first_turn_ends_the_run_before_it_starts() {
        let loops = loops(1, MAX_WAITING);
        let hog = start_hog(&loops, 400);
        let (queued, host) = submit_io(&loops, "export default await myTool()", limits(5_000));
        host.send(Inbound::Terminate {
            mode: TerminateMode::Soft,
        });
        let hog_end = expect_cpu_kill(&hog);
        let (result, memory, at) = queued.recv_timeout(WAIT).unwrap();
        assert!(at < hog_end, "the abort waited for a core");
        let failure = result.unwrap_err();
        assert!(
            matches!(failure.error, RunError::Aborted),
            "{:?}",
            failure.error
        );
        assert_eq!((failure.duration_ms, failure.cpu_time_ms), (0.0, 0.0));
        assert_eq!(memory, None, "no isolate was created");
        assert!(host.recv_timeout(Duration::ZERO).is_none(), "the body ran");
    }

    // A parked run's abort is answered at once; it never waits for a core.
    #[test]
    fn an_abort_while_parked_is_answered_without_a_core() {
        for hard in [false, true] {
            let loops = loops(1, MAX_WAITING);
            let (parked, host) = submit_io(&loops, "export default await myTool()", limits(5_000));
            call_id(&host);
            let hog = start_hog(&loops, 400);
            host.send(Inbound::Terminate {
                mode: if hard {
                    TerminateMode::Hard
                } else {
                    TerminateMode::Soft
                },
            });
            let (result, memory, at) = parked.recv_timeout(WAIT).unwrap();
            let hog_end = expect_cpu_kill(&hog);
            assert!(at < hog_end, "hard={hard}: the abort waited for a core");
            assert_eq!(memory, None, "hard={hard}: answered before the teardown");
            let failure = result.unwrap_err();
            assert!(
                matches!(failure.error, RunError::Aborted),
                "hard={hard}: {:?}",
                failure.error
            );
        }
    }

    #[test]
    fn an_aborted_queued_run_frees_its_place_at_once() {
        let loops = loops(1, 1);
        let hog = start_hog(&loops, 400);
        let (queued, host) = submit_io(&loops, "export default 1", limits(5_000));
        assert!(loops.reserve().is_err(), "the queued run holds the place");
        host.send(Inbound::Terminate {
            mode: TerminateMode::Hard,
        });
        let (result, _, at) = queued.recv_timeout(WAIT).unwrap();
        assert!(matches!(result.unwrap_err().error, RunError::Aborted));
        let freed = loops.reserve().is_ok();
        let hog_end = expect_cpu_kill(&hog);
        assert!(at < hog_end, "the abort waited for a core");
        assert!(freed, "the place was not freed");
    }

    #[test]
    fn runs_are_refused_once_max_waiting_wait_for_a_first_turn() {
        let loops = loops(1, 2);
        let hog = start_hog(&loops, 300);
        let first = submit(&loops, "export default 1", limits(5_000), RunIo::None);
        let second = submit(&loops, "export default 2", limits(5_000), RunIo::None);
        let refusal = loops
            .reserve()
            .err()
            .expect("a third waiting run is refused");
        assert!(refusal.contains("2 runs already wait"), "{refusal}");
        expect_cpu_kill(&hog);
        ok(first.recv_timeout(WAIT).unwrap());
        ok(second.recv_timeout(WAIT).unwrap());
        let ticket = loops.reserve().expect("room again once the runs started");
        drop(ticket);
        assert!(loops.reserve().is_ok());
    }

    #[test]
    fn fresh_runs_are_refused_once_the_oldest_waiting_turn_waited_past_full_after() {
        init_platform();
        let loops = Loops::start_with(1, MAX_WAITING, FULL_AFTER).expect("start core loops");
        // Long enough that the check below runs while the queued run still waits.
        let hog = start_hog(&loops, 2_000);
        let queued = submit(&loops, "export default 1", limits(5_000), RunIo::None);
        std::thread::sleep(FULL_AFTER + Duration::from_millis(20));
        let refusal = loops.reserve().err().expect("the line is full");
        assert!(refusal.contains("oldest waiting turn"), "{refusal}");
        assert!(refusal.contains("20ms"), "{refusal}");
        expect_cpu_kill(&hog);
        ok(queued.recv_timeout(WAIT).unwrap());
        assert!(loops.reserve().is_ok(), "an empty line takes fresh runs");
    }

    #[test]
    fn stale_deadlines_do_not_pile_up() {
        let loops = loops(1, MAX_WAITING);
        let far = Instant::now() + Duration::from_secs(3600);
        let new_run = || {
            Box::new(OneoffRun::new(
                "export default 1".to_string(),
                "<iso4>".to_string(),
                limits(5_000),
                Vec::new(),
                Vec::new(),
                RunIo::None,
                0,
                Arc::new(AtomicU32::new(0)),
                None,
                None,
                Arc::new(NoopObserver),
                None,
                None,
                Box::new(|_, _, _| None),
            ))
        };
        let (mut moving, mut steady) = (new_run(), new_run());
        let (moving_token, steady_token) = (moving.token(), steady.token());
        // Woken and re-parked at the same deadline, `steady` leaves live duplicates.
        for _ in 0..1000 {
            loops.park(steady, Some(far));
            steady = loops
                .lock()
                .parked
                .remove(&steady_token)
                .expect("parked")
                .run;
        }
        loops.park(steady, Some(far));
        // Each park of `moving` leaves its entry behind once it is taken back out.
        for i in 0..3000u64 {
            loops.park(moving, Some(far + Duration::from_millis(i)));
            moving = loops
                .lock()
                .parked
                .remove(&moving_token)
                .expect("parked")
                .run;
        }
        let st = loops.lock();
        let steady_entries = st
            .deadlines
            .iter()
            .filter(|Reverse((_, t))| *t == steady_token)
            .count();
        assert_eq!(steady_entries, 1, "duplicates of a parked run survived");
        assert!(st.deadlines.len() <= 1027);
    }

    #[test]
    fn a_new_warm_instance_holds_no_place() {
        let loops = Loops::start(1, 1).expect("start core loops");
        let _instance = spawn_warm(&loops, "export default 1".to_string(), 0);
        assert!(loops.reserve().is_ok(), "its jobs carry the places");
    }

    #[test]
    fn a_dropped_ticket_frees_its_place() {
        let loops = loops(1, 1);
        let ticket = loops.reserve().expect("room");
        assert!(loops.reserve().is_err());
        drop(ticket);
        assert!(loops.reserve().is_ok());
    }

    #[test]
    fn a_reply_waits_in_arrival_order_with_new_runs() {
        let loops = loops(1, MAX_WAITING);
        let (replied, host) = submit_io(&loops, "export default await myTool()", limits(5_000));
        let id = call_id(&host);
        let hog = start_hog(&loops, 300);
        // Queued while the hog holds the only core: new run, reply, new run.
        let before = submit(&loops, "export default 2", limits(5_000), RunIo::None);
        host.send(bridge_resp_ok(id, &WireValue::Number(1.0)));
        let after = submit(&loops, "export default 3", limits(5_000), RunIo::None);
        expect_cpu_kill(&hog);
        let before_at = before.recv_timeout(WAIT).unwrap().2;
        let replied_at = replied.recv_timeout(WAIT).unwrap().2;
        let after_at = after.recv_timeout(WAIT).unwrap().2;
        assert!(
            before_at < replied_at,
            "the reply overtook an earlier new run"
        );
        assert!(replied_at < after_at, "a later new run overtook the reply");
    }

    #[test]
    fn new_runs_start_in_arrival_order() {
        let loops = loops(1, MAX_WAITING);
        let hog = start_hog(&loops, 300);
        // Submitted from this thread, so queued A, B, C while the hog holds the core.
        let runs = ["export default 1", "export default 2", "export default 3"]
            .map(|code| submit(&loops, code, limits(5_000), RunIo::None));
        expect_cpu_kill(&hog);
        let ended: Vec<_> = runs
            .iter()
            .map(|r| r.recv_timeout(WAIT).unwrap().2)
            .collect();
        assert!(
            ended.windows(2).all(|w| w[0] < w[1]),
            "new runs did not start in arrival order"
        );
    }

    /// Answers `calls` BridgeCalls with `tag`, then hands the host end back:
    /// dropped before the run ends, it would close the run's channel.
    fn answer(host: TestHost, calls: usize, tag: u32) -> std::thread::JoinHandle<TestHost> {
        std::thread::spawn(move || {
            for _ in 0..calls {
                let id = call_id(&host);
                host.send(bridge_resp_ok(id, &WireValue::Number(f64::from(tag))));
            }
            host
        })
    }

    #[test]
    fn many_runs_hop_between_threads_and_keep_their_own_state() {
        let loops = loops(3, MAX_WAITING);
        let mut runs = Vec::new();
        for tag in 1..=48u32 {
            let code = format!(
                "const tag = {tag}; globalThis.mine = tag; let sum = 0;\n\
                 for (let k = 0; k < 4; k++) {{\n\
                   if (k % 2) {{ await new Promise((r) => setTimeout(r, 1)); }}\n\
                   else {{ const v = await myTool(); if (v !== tag) throw new Error('reply ' + v); }}\n\
                   let x = 0; for (let i = 0; i < 20000; i++) x = (x + i) | 0;\n\
                   if (globalThis.mine !== tag) throw new Error('state leaked: ' + globalThis.mine);\n\
                   sum += k;\n\
                 }}\n\
                 export default tag * 100 + sum;"
            );
            let (done, host) = submit_io(&loops, &code, limits(5_000));
            runs.push((tag, done, answer(host, 2, tag)));
        }
        // Teardown on any thread while others compute: runs that end early.
        let quick: Vec<_> = (0..16)
            .map(|i| {
                let code = if i % 2 == 0 {
                    "throw new Error('early')"
                } else {
                    "let x = 0; for (let i = 0; i < 200000; i++) x = (x + i) | 0; export default 1"
                };
                submit(&loops, code, limits(5_000), RunIo::None)
            })
            .collect();
        for (tag, done, responder) in runs {
            let out = ok(done.recv_timeout(WAIT).expect("the run ends"));
            assert_eq!(get_default(&out), Some((tag * 100 + 6).to_string()));
            drop(responder.join().unwrap());
        }
        for (i, done) in quick.into_iter().enumerate() {
            let (result, _, _) = done.recv_timeout(WAIT).unwrap();
            assert_eq!(result.is_ok(), i % 2 == 1);
        }
    }

    #[test]
    fn a_cpu_kill_and_a_heap_kill_leave_their_neighbours_running() {
        let loops = loops(2, MAX_WAITING);
        let neighbours: Vec<_> = (1..=6u32)
            .map(|tag| {
                let code = "await new Promise((r) => setTimeout(r, 5));\n\
                     const v = await myTool();\n\
                     await new Promise((r) => setTimeout(r, 5));\n\
                     export default v + 1;";
                let (done, host) = submit_io(&loops, code, limits(5_000));
                (tag, done, answer(host, 1, tag))
            })
            .collect();
        let spin = submit(&loops, "for (;;) {}", limits(200), RunIo::None);
        let heap = submit(
            &loops,
            "const keep = []; for (;;) keep.push('x'.repeat(1_000_000));",
            Limits {
                hard_memory_mb: 32,
                ..limits(10_000)
            },
            RunIo::None,
        );
        let failure = spin.recv_timeout(WAIT).unwrap().0.unwrap_err();
        assert!(
            matches!(failure.error, RunError::CpuTimeout),
            "{:?}",
            failure.error
        );
        assert!(failure.cpu_time_ms >= 200.0, "{} ms", failure.cpu_time_ms);
        let failure = heap.recv_timeout(WAIT).unwrap().0.unwrap_err();
        assert!(
            matches!(failure.error, RunError::MemoryLimit),
            "{:?}",
            failure.error
        );
        for (tag, done, responder) in neighbours {
            let out = ok(done.recv_timeout(WAIT).unwrap());
            assert_eq!(get_default(&out), Some((tag + 1).to_string()));
            drop(responder.join().unwrap());
        }
    }

    // ── Warm instances on the loops ─────────────────────────────────────────

    use crate::engine::RunHandle;
    use crate::link::{channel_link, Addr, HostLink};
    use crate::prefix::PrefixData;
    use crate::types::CallSpec;
    use crate::v8::{CallJob, CallOutcome, EpilogueSpec, RunEvent};
    use crate::warm::{spawn_instance, InstanceHandle};

    /// A warm instance of `code` with a declared `tool` bridge global.
    fn spawn_warm(loops: &Arc<Loops>, code: String, hard_memory_mb: u32) -> InstanceHandle {
        let prefix = Arc::new(PrefixData {
            id: 0,
            code,
            filename: None,
            hash: [0; 16],
            heap: Default::default(),
            globals: Vec::new(),
            declared_globals: vec!["tool".to_string()],
            declared_imports: Vec::new(),
            code_cache: Default::default(),
        });
        let key =
            crate::webcodec::brand_key_for_token(&[0xab; crate::webcodec::DESCRIPTOR_TOKEN_LEN]);
        spawn_instance(loops, prefix, hard_memory_mb, key)
    }

    /// The outcome, the loop thread that concluded the run, and when.
    type WarmEnded = (CallOutcome, String, Instant);

    /// Send a job calling `export(args)` as `run_id`, its `tool` calls going
    /// out on `link`. Returns the run's token and its end.
    fn warm_call(
        handle: &InstanceHandle,
        run_id: u32,
        export: &str,
        args: Vec<WireValue>,
        link: &Arc<dyn HostLink>,
        limits: Limits,
    ) -> (u64, crossbeam_channel::Receiver<WarmEnded>) {
        let observer = Arc::new(NoopObserver);
        warm_call_observed(handle, run_id, export, args, link, limits, observer)
    }

    fn warm_call_observed(
        handle: &InstanceHandle,
        run_id: u32,
        export: &str,
        args: Vec<WireValue>,
        link: &Arc<dyn HostLink>,
        limits: Limits,
        observer: Arc<dyn Observer>,
    ) -> (u64, crossbeam_channel::Receiver<WarmEnded>) {
        let (job, rx) = warm_job(run_id, export, args, link, limits, observer);
        (submit_job(handle, job), rx)
    }

    /// Send `job` to its instance; returns the run's token.
    fn submit_job(handle: &InstanceHandle, job: CallJob) -> u64 {
        let token = job.token;
        handle
            .sender()
            .send(RoutedEvent::new(token, RunEvent::Job(Box::new(job))))
            .expect("the instance takes the job");
        token
    }

    /// The job of [`warm_call_observed`], not sent yet.
    fn warm_job(
        run_id: u32,
        export: &str,
        args: Vec<WireValue>,
        link: &Arc<dyn HostLink>,
        limits: Limits,
        observer: Arc<dyn Observer>,
    ) -> (CallJob, crossbeam_channel::Receiver<WarmEnded>) {
        let token = crate::v8::alloc_run_token();
        let (tx, rx) = crossbeam_channel::bounded(1);
        let job = CallJob {
            token,
            limits,
            globals: vec![HostGlobalDef::bridge("tool")],
            io: RunIo::Instance {
                link: Arc::clone(link),
            },
            observer,
            call_id_counter: Arc::new(AtomicU32::new(0)),
            call: CallSpec {
                export_path: export.to_string(),
                args_blob: crate::testval::to_blob(&WireValue::Array(args)),
            },
            epilogue: Some(EpilogueSpec {
                run_id,
                report_memory: false,
            }),
            release: Some(Box::new(move |outcome| {
                let thread = std::thread::current().name().unwrap_or("").to_string();
                tx.send((outcome, thread, Instant::now())).ok();
            })),
            ctl_slot: None,
            place: None,
        };
        (job, rx)
    }

    /// Answers every `tool` call of a run with its run id until `results`
    /// runs have ended.
    fn answer_warm(
        handle: &InstanceHandle,
        host: crossbeam_channel::Receiver<(Addr, Outbound)>,
        tokens: HashMap<u32, u64>,
        results: usize,
    ) -> std::thread::JoinHandle<()> {
        let events = handle.sender();
        std::thread::spawn(move || {
            let mut ended = 0;
            while ended < results {
                let (addr, msg) = host.recv_timeout(WAIT).expect("the instance sends");
                let Addr::Run(run_id) = addr;
                match msg {
                    Outbound::BridgeCall { call_id, .. } => {
                        let reply = bridge_resp_ok(call_id, &WireValue::Number(f64::from(run_id)));
                        events
                            .send(RoutedEvent::new(tokens[&run_id], RunEvent::Host(reply)))
                            .ok();
                    }
                    Outbound::Result { .. } | Outbound::RunComplete { .. } => ended += 1,
                    _ => {}
                }
            }
        })
    }

    fn warm_value(ended: &WarmEnded) -> f64 {
        let out = ended
            .0
            .result
            .as_ref()
            .unwrap_or_else(|f| panic!("expected success, got {:?}", f.error));
        match crate::testval::from_blob(&out.exports) {
            WireValue::Number(n) => n,
            other => panic!("expected a number, got {other:?}"),
        }
    }

    fn warm_error(ended: &WarmEnded) -> &RunError {
        match &ended.0.result {
            Err(f) => &f.error,
            Ok(_) => panic!("expected a failure"),
        }
    }

    /// Timers and host calls interleaved with compute, checking the
    /// instance's own global after every wait.
    fn hop_code(inst: u32) -> String {
        format!(
            "globalThis.inst = {inst};\n\
             export async function work(tag) {{\n\
               let sum = 0;\n\
               for (let k = 0; k < 4; k++) {{\n\
                 if (k % 2) {{ await new Promise((r) => setTimeout(r, 1)); }}\n\
                 else {{ const v = await tool(); if (v !== tag) throw new Error('reply ' + v); }}\n\
                 let x = 0; for (let i = 0; i < 20000; i++) x = (x + i) | 0;\n\
                 if (globalThis.inst !== {inst}) throw new Error('state leaked: ' + globalThis.inst);\n\
                 sum += k;\n\
               }}\n\
               return {inst} * 1000 + tag * 10 + sum;\n\
             }}\n\
             export function spin() {{ for (;;) {{}} }}\n\
             export function grow() {{ const keep = []; for (;;) keep.push('x'.repeat(1_000_000)); }}"
        )
    }

    #[test]
    fn warm_instances_hop_between_loops_and_keep_their_own_state() {
        let loops = loops(3, MAX_WAITING);
        let mut all = Vec::new();
        for inst in 1..=8u32 {
            let handle = spawn_warm(&loops, hop_code(inst), 0);
            let (link, host) = channel_link();
            let mut tokens = HashMap::new();
            let mut runs = Vec::new();
            for tag in 1..=4u32 {
                let (token, done) = warm_call(
                    &handle,
                    tag,
                    "work",
                    vec![WireValue::Number(f64::from(tag))],
                    &link,
                    limits(5_000),
                );
                tokens.insert(tag, token);
                runs.push((tag, done));
            }
            let host = answer_warm(&handle, host, tokens, runs.len());
            all.push((inst, handle, runs, host));
        }
        for (inst, handle, runs, host) in all {
            for (tag, done) in runs {
                let ended = done.recv_timeout(WAIT).expect("the run ends");
                assert_eq!(warm_value(&ended), f64::from(inst * 1000 + tag * 10 + 6));
                assert!(ended.1.starts_with("iso4-core-"), "ran on {:?}", ended.1);
            }
            host.join().unwrap();
            drop(handle);
        }
    }

    /// Keep the loop occupied after the CPU kill until the test releases it.
    fn hold_loop(loops: &Arc<Loops>, limits: Limits, wait: Duration) -> impl FnOnce() + use<> {
        struct Hold(crossbeam_channel::Receiver<()>);

        impl Observer for Hold {
            fn clock_read(&self, read: crate::link::ClockRead) {
                if matches!(read, crate::link::ClockRead::Leave(_)) {
                    // A failing test drops the sender and frees the loop too.
                    self.0.recv().ok();
                }
            }
        }

        let (release, held) = crossbeam_channel::bounded(0);
        let (io, host) = test_io();
        let ticket = loops.reserve().expect("room for one more run");
        let done = submit_observed(ticket, HOG, limits, io, Arc::new(Hold(held)));
        call_id(&host);
        move || {
            let deadline = Instant::now() + wait;
            release
                .send_deadline((), deadline)
                .expect("the hog leaves its turn");
            cpu_killed(done.recv_deadline(deadline));
        }
    }

    #[test]
    fn a_warm_instance_moves_to_another_loop_and_keeps_its_state() {
        let loops = loops(2, MAX_WAITING);
        let (link, _host) = channel_link();
        let handle = spawn_warm(
            &loops,
            "let n = 0; export function bump() { return ++n; }".to_string(),
            0,
        );
        // The hog holds one loop, so the first job runs on the other.
        let release_first = hold_loop(&loops, limits(800), WAIT);
        let (_, first) = warm_call(&handle, 1, "bump", Vec::new(), &link, limits(5_000));
        let first = first.recv_timeout(WAIT).expect("the first job ends");
        // A second hog takes that loop; the next job waits for the first hog's.
        let release_second = hold_loop(&loops, limits(1_500), WAIT);
        let (_, second) = warm_call(&handle, 2, "bump", Vec::new(), &link, limits(5_000));
        release_first();
        let second = second.recv_timeout(WAIT).expect("the second job ends");
        release_second();
        assert_eq!((warm_value(&first), warm_value(&second)), (1.0, 2.0));
        assert_ne!(first.1, second.1, "both turns ran on one loop thread");
    }

    #[test]
    fn a_new_run_takes_its_place_in_a_warm_backlog() {
        let loops = loops(1, MAX_WAITING);
        let (link, _host) = channel_link();
        let handle = spawn_warm(&loops, "export function one() { return 1; }".to_string(), 0);
        // On a shared half core, 2 s of CPU can take over 20 s.
        let mut busy = limits(2_000);
        busy.wall_time_ms = HOG_WALL.as_millis() as u32;
        let release = hold_loop(&loops, busy, HOG_WALL);
        let call = |run_id| warm_call(&handle, run_id, "one", Vec::new(), &link, limits(5_000)).1;
        let mut jobs: Vec<_> = (1..=150u32).map(call).collect();
        let oneoff = submit(&loops, "export default 7", limits(5_000), RunIo::None);
        jobs.extend((151..=300u32).map(call));
        release();
        let oneoff_at = oneoff.recv_timeout(WAIT).expect("the one-off ends").2;
        let ended: Vec<_> = jobs
            .iter()
            .map(|done| done.recv_timeout(WAIT).expect("the job ends").2)
            .collect();
        assert!(
            ended[149] < oneoff_at,
            "the one-off overtook earlier warm jobs"
        );
        assert!(
            oneoff_at < ended[150],
            "the one-off waited for later warm jobs"
        );
    }

    #[test]
    fn warm_wall_counts_every_timer_after_a_core_wait() {
        let loops = loops(1, MAX_WAITING);
        let code = "export async function two() { \
                    await new Promise(r => { setTimeout(() => {}, 10); setTimeout(r, 150); }); \
                    return 1 }";
        let handle = spawn_warm(&loops, code.to_string(), 0);
        let (link, _host) = channel_link();
        let (_, done) = warm_call(&handle, 1, "two", Vec::new(), &link, limits(5_000));
        let hog = start_hog(&loops, 450);
        expect_cpu_kill(&hog);
        let ended = done.recv_timeout(WAIT).expect("the call ends");
        assert_eq!(warm_value(&ended), 1.0);
        let wall = ended.0.result.as_ref().map(|o| o.wall_time_ms).unwrap();
        assert!((140.0..300.0).contains(&wall), "wall {wall} ms");
    }

    #[test]
    fn a_warm_wall_boundary_inside_a_core_wait_ends_the_run_before_a_later_timer() {
        let loops = loops(1, MAX_WAITING);
        let code = "export async function late() { \
                    await new Promise(r => { setTimeout(() => {}, 10); \
                    setTimeout(() => { tool(); r(); }, 300); }); return 1 }";
        let handle = spawn_warm(&loops, code.to_string(), 0);
        let (link, host) = channel_link();
        let mut l = limits(5_000);
        l.wall_time_ms = 100;
        let (_, done) = warm_call(&handle, 1, "late", Vec::new(), &link, l);
        let hog = start_hog(&loops, 450);
        expect_cpu_kill(&hog);
        let ended = done.recv_timeout(WAIT).expect("the call ends");
        assert!(
            matches!(warm_error(&ended), RunError::WallTimeout),
            "{:?}",
            warm_error(&ended)
        );
        let wall = ended
            .0
            .result
            .as_ref()
            .map_err(|f| f.wall_time_ms)
            .unwrap_err();
        assert!((wall - 100.0).abs() < 20.0, "wall {wall} ms");
        assert!(
            !host
                .try_iter()
                .any(|(_, msg)| matches!(msg, Outbound::BridgeCall { .. })),
            "the later timer fired past the wall"
        );
    }

    #[test]
    fn an_abort_of_a_queued_warm_call_is_answered_without_a_core() {
        let loops = loops(1, MAX_WAITING);
        let handle = spawn_warm(
            &loops,
            "export function quick() { return 7 }".to_string(),
            0,
        );
        let (link, _host) = channel_link();
        let (_, done) = warm_call(&handle, 1, "quick", Vec::new(), &link, limits(5_000));
        done.recv_timeout(WAIT).expect("the first call ends");
        let hog = start_hog(&loops, 600);
        let (token, done) = warm_call(&handle, 2, "quick", Vec::new(), &link, limits(5_000));
        handle
            .sender()
            .send(RoutedEvent::new(
                token,
                RunEvent::Host(Inbound::Terminate {
                    mode: TerminateMode::Soft,
                }),
            ))
            .ok();
        let ended = done
            .recv_timeout(Duration::from_millis(300))
            .expect("answered before the hog ends");
        assert!(
            matches!(warm_error(&ended), RunError::Aborted),
            "{:?}",
            warm_error(&ended)
        );
        assert!(!ended.0.tainted, "the instance stays reusable");
        assert!(ended.0.swept, "it feeds no sample");
        expect_cpu_kill(&hog);
        let (_, done) = warm_call(&handle, 3, "quick", Vec::new(), &link, limits(5_000));
        assert_eq!(warm_value(&done.recv_timeout(WAIT).unwrap()), 7.0);
    }

    #[test]
    fn a_cpu_kill_and_a_heap_kill_of_warm_instances_leave_their_neighbours_running() {
        let loops = loops(2, MAX_WAITING);
        let mut neighbours = Vec::new();
        for inst in 1..=4u32 {
            let handle = spawn_warm(&loops, hop_code(inst), 0);
            let (link, host) = channel_link();
            let (token, done) = warm_call(
                &handle,
                1,
                "work",
                vec![WireValue::Number(1.0)],
                &link,
                limits(5_000),
            );
            let host = answer_warm(&handle, host, HashMap::from([(1, token)]), 1);
            neighbours.push((inst, handle, done, host));
        }
        let (link, _host) = channel_link();
        let spinner = spawn_warm(&loops, hop_code(90), 0);
        let (_, spin) = warm_call(&spinner, 1, "spin", Vec::new(), &link, limits(200));
        let grower = spawn_warm(&loops, hop_code(91), 32);
        let (_, grow) = warm_call(&grower, 1, "grow", Vec::new(), &link, limits(10_000));

        let ended = spin.recv_timeout(WAIT).unwrap();
        assert!(
            matches!(warm_error(&ended), RunError::CpuTimeout),
            "{:?}",
            warm_error(&ended)
        );
        assert!(ended.0.tainted, "a mid-turn CPU kill taints the instance");
        let ended = grow.recv_timeout(WAIT).unwrap();
        assert!(
            matches!(warm_error(&ended), RunError::MemoryLimit),
            "{:?}",
            warm_error(&ended)
        );
        for (inst, handle, done, host) in neighbours {
            let ended = done.recv_timeout(WAIT).expect("the neighbour ends");
            assert_eq!(warm_value(&ended), f64::from(inst * 1000 + 16));
            assert!(!ended.0.tainted);
            host.join().unwrap();
            drop(handle);
        }
    }

    #[test]
    fn a_retire_racing_a_queued_turn_ends_the_instance_after_its_runs() {
        let loops = loops(1, MAX_WAITING);
        // A parked run on an instance whose handle drops before the reply.
        let parked = spawn_warm(&loops, hop_code(1), 0);
        let (link, host) = channel_link();
        let (token, parked_done) = warm_call(
            &parked,
            7,
            "work",
            vec![WireValue::Number(7.0)],
            &link,
            limits(5_000),
        );
        let late = parked.sender();
        let parked_host = answer_warm(&parked, host, HashMap::from([(7, token)]), 1);
        let hog = start_hog(&loops, 300);
        // Queued behind the hog: each job, then its handle's Retire.
        let (link, _host) = channel_link();
        let queued: Vec<_> = (2..=6u32)
            .map(|inst| {
                let handle = spawn_warm(&loops, hop_code(inst), 0);
                let sender = handle.sender();
                let (_, done) = warm_call(&handle, 1, "spin", Vec::new(), &link, limits(1));
                drop(handle);
                (sender, done)
            })
            .collect();
        drop(parked);
        expect_cpu_kill(&hog);
        let ended = parked_done.recv_timeout(WAIT).expect("the parked run ends");
        assert_eq!(warm_value(&ended), 1076.0);
        parked_host.join().unwrap();
        for (_, done) in &queued {
            let ended = done
                .recv_timeout(WAIT)
                .expect("a queued job runs before its Retire");
            assert!(matches!(warm_error(&ended), RunError::CpuTimeout));
        }
        // Retired and drained: each instance is disposed, so a late send fails.
        for sender in queued.iter().map(|q| &q.0).chain([&late]) {
            let gone = Instant::now() + WAIT;
            while sender.send(RoutedEvent::new(0, RunEvent::Retire)).is_ok() {
                assert!(
                    Instant::now() < gone,
                    "a retired instance outlived its runs"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        // Every first-turn place came back, and these disposals trimmed.
        assert_eq!(loops.lock().waiting, 0);
        wait_for_trim(&loops);
    }

    /// Wait until a loop thread of `loops` trimmed.
    fn wait_for_trim(loops: &Loops) {
        let gone = Instant::now() + WAIT;
        while loops.trims.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < gone, "the disposal was never trimmed");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_disposal_inside_the_trim_interval_is_trimmed_once_due() {
        let loops = loops(1, MAX_WAITING);
        let (link, _host) = channel_link();
        let handle = spawn_warm(&loops, "export function one() { return 1; }".to_string(), 0);
        let (_, done) = warm_call(&handle, 1, "one", Vec::new(), &link, limits(5_000));
        done.recv_timeout(WAIT).expect("the job ends");
        let sender = handle.sender();
        // As if the process trimmed a moment from now: no trim before `due`.
        let due = {
            let mut at = TRIMMED_AT.lock().unwrap();
            let last = Instant::now() + Duration::from_secs(1);
            *at = Some(last);
            last + TRIM_EVERY
        };
        drop(handle);
        let gone = Instant::now() + WAIT;
        while sender.send(RoutedEvent::new(0, RunEvent::Retire)).is_ok() {
            assert!(Instant::now() < gone, "the instance outlived its handle");
            std::thread::sleep(Duration::from_millis(5));
        }
        let trims = loops.trims.load(Ordering::SeqCst);
        if Instant::now() < due {
            assert_eq!(trims, 0, "a trim inside the interval");
        }
        wait_for_trim(&loops);
        assert!(Instant::now() >= due);
    }

    const WAITS_FOR_TOOL: &str = "export async function wait() { return await tool(); }\n\
                                  export function one() { return 1; }";

    /// Start `wait` as run 1 and return its token, its tool call's id and its end.
    fn wait_on_tool(
        handle: &InstanceHandle,
        link: &Arc<dyn HostLink>,
        host: &crossbeam_channel::Receiver<(Addr, Outbound)>,
    ) -> (u64, u32, crossbeam_channel::Receiver<WarmEnded>) {
        let (token, done) = warm_call(handle, 1, "wait", Vec::new(), link, limits(5_000));
        match host.recv_timeout(WAIT).expect("the run calls tool") {
            (_, Outbound::BridgeCall { call_id, .. }) => (token, call_id, done),
            (_, other) => panic!("expected a BridgeCall, got {other:?}"),
        }
    }

    fn warm_call_id(host: &crossbeam_channel::Receiver<(Addr, Outbound)>) -> u32 {
        match host.recv_timeout(WAIT).expect("the call calls tool") {
            (_, Outbound::BridgeCall { call_id, .. }) => call_id,
            (_, other) => panic!("expected a BridgeCall, got {other:?}"),
        }
    }

    /// Ends the threads of a test's own loops with `handle`, their only instance.
    fn stop_with(loops: &Loops, handle: InstanceHandle) {
        let instance = handle.sender();
        drop(handle);
        loops.stop_after(instance);
    }

    fn reply(handle: &InstanceHandle, token: u64, call_id: u32) {
        reply_at(handle, token, call_id, Instant::now());
    }

    /// [`reply`], arrived at `at`, however late this thread gets to it.
    fn reply_at(handle: &InstanceHandle, token: u64, call_id: u32, at: Instant) {
        let event = RunEvent::Host(bridge_resp_ok(call_id, &WireValue::Number(9.0)));
        handle
            .sender()
            .send(RoutedEvent { token, event, at })
            .expect("the instance takes the reply");
    }

    /// Sends `msg` to a call, arrived at `at`. `false` when the instance took
    /// nothing any more: then the call ended, and the test must say why.
    fn send_unless_over<T>(
        handle: &InstanceHandle,
        done: &crossbeam_channel::Receiver<T>,
        token: u64,
        msg: Inbound,
        at: Instant,
    ) -> bool {
        let event = RunEvent::Host(msg);
        let taken = handle
            .sender()
            .send(RoutedEvent { token, event, at })
            .is_ok();
        let gone = Instant::now() + WAIT;
        while !taken && done.is_empty() {
            assert!(
                Instant::now() < gone,
                "the instance is gone, its call never ended"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        taken
    }

    #[test]
    fn an_abort_of_a_parked_warm_call_is_answered_without_a_core() {
        let loops = loops(1, MAX_WAITING);
        let handle = spawn_warm(&loops, WAITS_FOR_TOOL.to_string(), 0);
        let (link, host) = channel_link();
        let (token, call_id, waiting) = wait_on_tool(&handle, &link, &host);
        let hog = start_hog(&loops, 600);
        // A reply that came first must not run the aborted call's code.
        reply(&handle, token, call_id);
        handle
            .sender()
            .send(RoutedEvent::new(
                token,
                RunEvent::Host(Inbound::Terminate {
                    mode: TerminateMode::Hard,
                }),
            ))
            .expect("the instance takes the abort");
        let ended = waiting
            .recv_timeout(Duration::from_millis(300))
            .expect("answered before the hog ends");
        assert!(
            matches!(warm_error(&ended), RunError::Aborted),
            "{:?}",
            warm_error(&ended)
        );
        expect_cpu_kill(&hog);
        let (_, done) = warm_call(&handle, 2, "one", Vec::new(), &link, limits(5_000));
        assert_eq!(warm_value(&done.recv_timeout(WAIT).unwrap()), 1.0);
        let results = host
            .try_iter()
            .filter(|(addr, msg)| *addr == Addr::Run(1) && matches!(msg, Outbound::Result { .. }))
            .count();
        assert_eq!(results, 1, "the aborted call was answered twice");
    }

    #[test]
    fn a_reply_behind_a_warm_backlog_waits_behind_an_earlier_new_run() {
        let loops = loops(1, MAX_WAITING);
        let handle = spawn_warm(&loops, WAITS_FOR_TOOL.to_string(), 0);
        let (link, host) = channel_link();
        let (token, call_id, waiting) = wait_on_tool(&handle, &link, &host);
        // Long enough to cover queueing 300 jobs on a slow runner.
        let hog = start_hog(&loops, 2_000);
        let call = |run_id| warm_call(&handle, run_id, "one", Vec::new(), &link, limits(5_000)).1;
        let mut jobs: Vec<_> = (2..=151u32).map(call).collect();
        let oneoff = submit(&loops, "export default 7", limits(5_000), RunIo::None);
        jobs.extend((152..=301u32).map(call));
        reply(&handle, token, call_id);
        expect_cpu_kill(&hog);
        let oneoff_at = oneoff.recv_timeout(WAIT).expect("the one-off ends").2;
        let ended: Vec<_> = jobs
            .iter()
            .map(|done| done.recv_timeout(WAIT).expect("the job ends").2)
            .collect();
        let waited = waiting.recv_timeout(WAIT).expect("the waiting run ends");
        assert_eq!(warm_value(&waited), 9.0);
        assert!(
            ended[149] < oneoff_at,
            "the one-off overtook earlier warm jobs"
        );
        assert!(
            oneoff_at < ended[150],
            "the one-off waited for later warm jobs"
        );
        assert!(ended[299] < waited.2, "the reply overtook the jobs");
    }

    #[test]
    fn a_warm_reply_goes_before_a_later_new_run() {
        let loops = loops(1, MAX_WAITING);
        let handle = spawn_warm(&loops, WAITS_FOR_TOOL.to_string(), 0);
        let (link, host) = channel_link();
        let (token, call_id, waiting) = wait_on_tool(&handle, &link, &host);
        let hog = start_hog(&loops, 300);
        let (_, job) = warm_call(&handle, 2, "one", Vec::new(), &link, limits(5_000));
        reply(&handle, token, call_id);
        let oneoff = submit(&loops, "export default 7", limits(5_000), RunIo::None);
        expect_cpu_kill(&hog);
        let job_at = job.recv_timeout(WAIT).expect("the job ends").2;
        let waited = waiting.recv_timeout(WAIT).expect("the waiting run ends");
        let oneoff_at = oneoff.recv_timeout(WAIT).expect("the one-off ends").2;
        assert_eq!(warm_value(&waited), 9.0);
        assert!(job_at < waited.2, "the reply overtook the job");
        assert!(
            waited.2 < oneoff_at,
            "the reply waited behind a later new run"
        );
    }

    /// A hot numeric loop: about 20 ns an iteration unoptimized, under 1 with TurboFan.
    const HOT: &str = "function step(i) { return Math.sqrt(i) * 1.0001 + (i & 7); }\n\
        export function burst(n) { let s = 0; for (let i = 0; i < n; i++) s += step(i); return s; }";
    /// Short bursts with gaps get the loop tiered up while the isolate is
    /// unlocked; unfixed, it then stays unoptimized (measured 12x and more).
    const SHORT: u32 = 1_000;
    const SHORT_TURNS: u32 = 300;
    const LONG: u32 = 50_000_000;

    fn warm_cpu(handle: &InstanceHandle, link: &Arc<dyn HostLink>, n: u32) -> f64 {
        let args = vec![WireValue::Number(f64::from(n))];
        let (_, done) = warm_call(handle, 1, "burst", args, link, limits(5_000));
        let ended = done.recv_timeout(WAIT).expect("the burst ends");
        warm_value(&ended);
        ended.0.result.as_ref().unwrap().cpu_time_ms
    }

    #[test]
    fn warm_calls_reach_optimized_code_across_relocks() {
        let loops = loops(1, MAX_WAITING);
        let (link, _host) = channel_link();
        let single = warm_cpu(&spawn_warm(&loops, HOT.to_string(), 0), &link, LONG);
        let handle = spawn_warm(&loops, HOT.to_string(), 0);
        for _ in 0..SHORT_TURNS {
            warm_cpu(&handle, &link, SHORT);
            std::thread::sleep(Duration::from_millis(2));
        }
        let split = warm_cpu(&handle, &link, LONG);
        assert!(
            split < 3.0 * single,
            "after {SHORT_TURNS} short calls the loop took {split:.1} ms, on a fresh instance {single:.1} ms"
        );
    }

    #[test]
    fn a_one_off_reaches_optimized_code_across_timer_turns() {
        let code = |wait: &str| {
            format!(
                "function step(i) {{ return Math.sqrt(i) * 1.0001 + (i & 7); }}\n\
                 function burst(n) {{ let s = 0; for (let i = 0; i < n; i++) s += step(i); return s; }}\n\
                 let s = 0;\n\
                 for (let t = 0; t < {SHORT_TURNS}; t++) {{ s += burst({SHORT}); {wait} }}\n\
                 s += burst({LONG});\n\
                 export default s;"
            )
        };
        let loops = loops(1, MAX_WAITING);
        let cpu = |code: String| {
            let done = submit(&loops, &code, limits(10_000), RunIo::None);
            ok(done.recv_timeout(WAIT).expect("the run ends")).cpu_time_ms
        };
        let single = cpu(code(""));
        let split = cpu(code("await new Promise((r) => setTimeout(r, 2));"));
        assert!(
            split < 3.0 * single,
            "with {SHORT_TURNS} timer turns the run took {split:.1} ms of CPU, in one turn {single:.1} ms"
        );
    }

    // ── Answers without a core ──────────────────────────────────────────────

    /// [`submit`], counting answers; the flag is set once the run's isolate
    /// is gone (at the answer when it never had one).
    fn submit_counted(
        loops: &Arc<Loops>,
        code: &str,
        limits: Limits,
    ) -> (
        crossbeam_channel::Receiver<Ended>,
        TestHost,
        Arc<AtomicBool>,
    ) {
        let (io, host) = test_io();
        let ticket = loops.reserve().expect("room for one more run");
        let (tx, rx) = crossbeam_channel::unbounded();
        let freed = Arc::new(AtomicBool::new(false));
        let on_freed = Arc::clone(&freed);
        ticket.submit(OneoffRun::new(
            code.to_string(),
            "<iso4>".to_string(),
            limits,
            vec![HostGlobalDef::bridge("myTool")],
            Vec::new(),
            io,
            0,
            Arc::new(AtomicU32::new(0)),
            None,
            None,
            Arc::new(NoopObserver),
            None,
            None,
            Box::new(move |result, memory, end| {
                tx.send((result, memory, Instant::now())).ok();
                if end.torn_down {
                    on_freed.store(true, Ordering::SeqCst);
                    return None;
                }
                Some(Box::new(move || on_freed.store(true, Ordering::SeqCst)))
            }),
        ));
        (rx, host, freed)
    }

    #[test]
    fn an_answered_run_holds_its_isolate_until_the_teardown() {
        let loops = loops(1, MAX_WAITING);
        let (done, host, freed) =
            submit_counted(&loops, "export default await myTool()", limits(5_000));
        call_id(&host);
        let hog = start_hog(&loops, 400);
        host.send(Inbound::Terminate {
            mode: TerminateMode::Soft,
        });
        let (result, _, _) = done.recv_timeout(WAIT).expect("answered");
        assert!(matches!(result.unwrap_err().error, RunError::Aborted));
        assert!(
            !freed.load(Ordering::SeqCst),
            "freed before the isolate was torn down"
        );
        expect_cpu_kill(&hog);
        let gone = Instant::now() + WAIT;
        while !freed.load(Ordering::SeqCst) {
            assert!(Instant::now() < gone, "never freed after the teardown");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_second_abort_of_an_answered_run_sends_no_second_answer() {
        let loops = loops(1, MAX_WAITING);
        let (done, host, _) =
            submit_counted(&loops, "export default await myTool()", limits(5_000));
        call_id(&host);
        let hog = start_hog(&loops, 400);
        for _ in 0..2 {
            host.send(Inbound::Terminate {
                mode: TerminateMode::Hard,
            });
        }
        let first = done.recv_timeout(WAIT).expect("answered");
        assert!(matches!(first.0.unwrap_err().error, RunError::Aborted));
        expect_cpu_kill(&hog);
        assert!(
            done.recv_timeout(Duration::from_millis(200)).is_err(),
            "answered twice"
        );
    }

    #[test]
    fn a_lost_connection_answers_a_queued_and_a_parked_run_without_a_core() {
        let loops = loops(1, MAX_WAITING);
        let (parked, parked_host, _) =
            submit_counted(&loops, "export default await myTool()", limits(5_000));
        call_id(&parked_host);
        let hog = start_hog(&loops, 400);
        let (queued, queued_host, _) =
            submit_counted(&loops, "export default await myTool()", limits(5_000));
        for host in [&parked_host, &queued_host] {
            host.send(Inbound::ConnectionLost { detail: None });
        }
        let answers = [parked, queued].map(|done| done.recv_timeout(WAIT).expect("answered"));
        let hog_end = expect_cpu_kill(&hog);
        for (result, _, at) in answers {
            assert!(at < hog_end, "the lost connection waited for a core");
            let failure = result.unwrap_err();
            assert!(
                matches!(failure.error, RunError::Internal(_)),
                "{:?}",
                failure.error
            );
        }
        assert!(
            queued_host.recv_timeout(Duration::ZERO).is_none(),
            "the queued body ran"
        );
    }

    #[test]
    fn an_abort_after_the_wall_boundary_ends_with_the_wall_timeout() {
        let loops = loops(1, MAX_WAITING);
        let mut l = limits(5_000);
        l.wall_time_ms = 100;
        let (done, host) = submit_io(&loops, "export default await myTool()", l);
        call_id(&host);
        let t0 = Instant::now();
        let hog = start_hog(&loops, 500);
        std::thread::sleep(Duration::from_millis(300).saturating_sub(t0.elapsed()));
        host.send(Inbound::Terminate {
            mode: TerminateMode::Soft,
        });
        let (result, _, at) = done.recv_timeout(WAIT).expect("answered");
        let hog_end = expect_cpu_kill(&hog);
        assert!(at < hog_end, "the abort waited for a core");
        let failure = result.unwrap_err();
        assert!(
            matches!(failure.error, RunError::WallTimeout),
            "{:?}",
            failure.error
        );
        assert!(
            (failure.wall_time_ms - 100.0).abs() < 20.0,
            "wall {} ms",
            failure.wall_time_ms
        );
    }

    #[test]
    fn a_timer_due_before_the_wall_fires_before_a_later_held_reply() {
        fn attempt() -> Attempt {
            let loops = loops(1, MAX_WAITING);
            let mut l = limits(5_000);
            l.wall_time_ms = 2_000;
            let submitted = Instant::now();
            let (done, host) = submit_io(
                &loops,
                "myTool('a'); myTool('b'); await new Promise(r => setTimeout(r, 1000)); \
             export default 1",
                l,
            );
            let (a, b) = (call_id(&host), call_id(&host));
            let parked = host.parked();
            let t0 = Instant::now();
            let hog = Hog::start(&loops, 2_600);
            host.send_at(bridge_resp_ok(a, &WireValue::Number(1.0)), t0);
            let late = t0 + Duration::from_millis(2_500);
            host.send_at(bridge_resp_ok(b, &WireValue::Number(2.0)), late);
            let queued = Instant::now();
            let held = hog.end();
            assert!(held.ended > late, "the hog ended too early");
            let ended = done.recv_timeout(WAIT).unwrap();
            let at = MayEnd {
                well: true,
                at_wall: Some((submitted, 2_000)),
                ..Default::default()
            }
            .check(&ended.0, ended.2)
            .soon_after(held.ended);
            held.check_overlap(at, held.ended);
            loops.stop_idle();
            if let Err(failure) = &ended.0 {
                let times = host.times(failure.duration_ms, failure.wall_time_ms, 2_000);
                // Right only when its own turns took what the timer left of the limit.
                let own = times.own(held.ended);
                assert!(
                    own >= Duration::from_millis(980),
                    "its wall limit after {own:?} of its own"
                );
                return Err("the run's own turns were held up".to_string());
            }
            let out = ok(ended);
            assert_eq!(get_field(&out, "default"), Some(WireValue::Number(1.0)));
            let times = host.times(out.duration_ms, out.wall_time_ms, 2_000);
            times.check_wall_least(980.0);
            let due = times.timer_due(0, 1_000, parked);
            let wait = waited(&held, parked, queued, due, at);
            // Its turn for A counts from A's arrival on, also past the timer.
            let replied = times.turn_end(held.ended).map_or(due, |end| {
                t0 + end.saturating_duration_since(times.turn_after(held.ended))
            });
            held.check_counted(&times, &wait, replied.max(due) - times.start)?;
            times.check_counted_least(due - times.start);
            Ok(())
        }
        until_in_order(attempt);
    }

    /// A grace limit and when the last background reply comes. The result's
    /// reply is stamped at 50 ms, the first background one at 100 ms.
    const GRACES: [(u32, u32); 2] = [(150, 300), (500, 1_500)];

    #[test]
    fn a_held_reply_past_the_grace_wall_is_not_delivered() {
        for (grace_ms, last_ms) in GRACES {
            until_in_order(|| hold_a_reply_past_the_grace_wall(grace_ms, last_ms));
        }
    }

    fn hold_a_reply_past_the_grace_wall(grace_ms: u32, last_ms: u32) -> Attempt {
        let loops = loops(1, MAX_WAITING);
        let mut l = limits(5_000);
        l.grace_ms = grace_ms;
        let (done, host) = submit_io(
            &loops,
            "const bg = Promise.all([myTool('a'), myTool('b')]); waitUntil(bg); \
             export default await myTool('r')",
            l,
        );
        let (a, b, r) = (call_id(&host), call_id(&host), call_id(&host));
        let t0 = Instant::now();
        let hog = Hog::start(&loops, last_ms + 500);
        for (id, at) in [(r, 50), (a, 100), (b, last_ms)] {
            let at = t0 + Duration::from_millis(u64::from(at));
            host.send_at(bridge_resp_ok(id, &WireValue::Number(1.0)), at);
        }
        let queued = Instant::now();
        let last = t0 + Duration::from_millis(u64::from(last_ms));
        let held = hog.end();
        assert!(held.ended > last, "the hog ended too early");
        let ended = done.recv_timeout(WAIT).unwrap();
        loops.stop_idle();
        let at = MayEnd {
            well: true,
            ..Default::default()
        }
        .check(&ended.0, ended.2)
        .soon_after(held.ended);
        held.check_overlap(at, held.ended);
        let result = ended
            .0
            .as_ref()
            .ok()
            .and_then(|out| out.background.as_ref());
        let bg = result.expect("a grace phase");
        let value = ended
            .0
            .as_ref()
            .ok()
            .and_then(|out| get_field(out, "default"));
        assert_eq!(value, Some(WireValue::Number(1.0)));
        if bg.status == GraceStatus::Settled {
            // Allow for slow first and result turns. A pause after billing A
            // can also let B arrive in time, but this check misses that pause.
            let grace = t0 + Duration::from_millis(50);
            let own = host.observer().first_two_turns(grace);
            assert!(
                own >= Duration::from_millis(u64::from(last_ms - grace_ms - 60)),
                "delivered after {own:?} of its own"
            );
            return Err("the run's own turns were held up".to_string());
        }
        assert_eq!(bg.status, GraceStatus::Truncated);
        held.proves(&waited(&held, host.sent_at(2), queued, last, at))
    }

    fn wait_for_stamps(loops: &Loops, busy: usize) -> Vec<TurnStamp> {
        let gone = Instant::now() + WAIT;
        loop {
            let stamps = loops.turn_stamps();
            if stamps.len() == busy {
                return stamps;
            }
            assert!(Instant::now() < gone, "{} turns, not {busy}", stamps.len());
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn a_thread_in_a_turn_is_stamped_and_an_idle_one_is_not() {
        let loops = loops(2, MAX_WAITING);
        assert!(loops.turn_stamps().is_empty(), "idle threads have no stamp");
        let t0 = Instant::now();
        // 2 s of CPU keeps the turn open while the test samples it.
        let hog = start_hog(&loops, 2_000);
        let stamp = wait_for_stamps(&loops, 1)[0];
        assert!(stamp.started >= t0);
        // The run's 20 s wall less what it counted, plus the turn's time before the arm.
        assert!(
            stamp.wall_cap < Duration::from_secs(21) && stamp.wall_cap > Duration::from_secs(15),
            "{:?}",
            stamp.wall_cap
        );
        expect_cpu_kill(&hog);
        wait_for_stamps(&loops, 0);
    }

    #[test]
    fn a_turn_not_yet_armed_takes_the_floor() {
        let loops = loops(2, MAX_WAITING);
        let now = Instant::now();
        let set = |i: usize, stamp| *loops.stamps[i].lock().unwrap() = stamp;
        set(0, Some((now, None)));
        set(1, Some((now, Some(now + Duration::from_secs(50)))));
        let caps: Vec<_> = loops.turn_stamps().iter().map(|s| s.wall_cap).collect();
        assert_eq!(
            caps,
            [HANG_FLOOR, Duration::from_secs(50)],
            "fixed, not the largest in flight"
        );
        for i in 0..2 {
            set(i, None);
        }
    }

    #[test]
    fn an_arm_stamps_its_bound_and_a_clear_extends_it() {
        let loops = loops(1, MAX_WAITING);
        let stamp = Arc::clone(&loops.stamps[0]);
        STAMP.with(|s| s.set(Arc::clone(&stamp)).ok());
        let now = Instant::now();
        *stamp.lock().unwrap() = Some((now, None));
        let cap = || loops.turn_stamps()[0].wall_cap;
        stamp_arm(Some(now + Duration::from_secs(2)), 60_000, now);
        assert_eq!(cap(), Duration::from_secs(2), "the wall deadline");
        stamp_arm(None, 60_000, now);
        assert_eq!(
            cap(),
            Duration::from_secs(60),
            "a CPU-only turn: its CPU cap"
        );
        stamp_arm(None, 400, now);
        assert_eq!(cap(), HANG_FLOOR, "never under the floor");
        stamp_arm(Some(now + Duration::from_secs(2)), 0, now);
        stamp_cleared();
        assert!(cap() >= HANG_FLOOR, "cleared: the floor from now");
        // A long turn cleared at 60 s keeps the floor from the clear.
        let long_ago = now.checked_sub(Duration::from_secs(60)).unwrap();
        *stamp.lock().unwrap() = Some((long_ago, Some(now)));
        stamp_cleared();
        assert!(cap() >= Duration::from_secs(70), "{:?}", cap());
        *stamp.lock().unwrap() = None;
    }

    #[test]
    fn a_parked_run_leaves_no_stamp() {
        let loops = loops(1, MAX_WAITING);
        let (done, host) = submit_io(&loops, "export default await myTool()", limits(5_000));
        let id = call_id(&host);
        wait_for_stamps(&loops, 0);
        host.send(bridge_resp_ok(id, &WireValue::Number(1.0)));
        ok(done.recv_timeout(WAIT).unwrap());
        wait_for_stamps(&loops, 0);
    }

    #[test]
    fn stopped_loops_end_their_threads() {
        let loops = loops(2, MAX_WAITING);
        loops.stop();
        let gone = Instant::now() + WAIT;
        while Arc::strong_count(&loops) > 1 {
            assert!(Instant::now() < gone, "a loop thread kept running");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_swept_parked_warm_call_runs_no_more_js() {
        until_in_order(sweep_a_parked_warm_call);
    }

    /// Made again when the timer may have fired before the hog had the core, or
    /// the abort came after it.
    fn sweep_a_parked_warm_call() -> Attempt {
        let loops = loops(1, MAX_WAITING);
        let code = "export async function late() { \
                    setTimeout(() => tool('late'), 1000); return await tool('wait'); }\n\
                    export function one() { return 1; }";
        let handle = spawn_warm(&loops, code.to_string(), 0);
        let (link, host, stamps) = stamped_link();
        let called = Instant::now();
        let (token, done) = warm_call(&handle, 1, "late", Vec::new(), &link, limits(5_000));
        // It calls before its timer can: the first call is the one it waits on.
        assert!(matches!(
            host.recv_timeout(WAIT).expect("the call waits on tool"),
            (_, Outbound::BridgeCall { args, .. }) if called_with(&args, "wait")
        ));
        // The timer is set by now: due at `t0` + 1 s at the latest.
        let t0 = Instant::now();
        let hog = Hog::start(&loops, 2_500);
        std::thread::sleep(Duration::from_millis(1_060).saturating_sub(t0.elapsed()));
        let sent = Instant::now();
        handle
            .sender()
            .send(RoutedEvent::new(
                token,
                RunEvent::Host(Inbound::Terminate {
                    mode: TerminateMode::Soft,
                }),
            ))
            .expect("the instance takes the abort");
        let queued = Instant::now();
        let ended = done.recv_timeout(WAIT).expect("answered");
        let held = hog.end();
        assert!(
            held.ended >= t0 + Duration::from_millis(2_400),
            "the hog ended too early"
        );
        let at = MayEnd {
            aborted: Some(sent),
            ..Default::default()
        }
        .check(&ended.0.result, ended.2);
        assert!(ended.0.started, "it ran its start turn");
        let due = called + Duration::from_millis(1_000);
        let order = held.proves(&answered(sent, queued, stamps.at(0), due, at));
        // The core was held from before its timer was due until its answer.
        let held_on = held.began <= due && ended.2 < held.ended;
        assert!(held_on || order.is_err(), "the abort waited for a core");
        if held_on {
            assert!(ended.0.swept, "it feeds no sample");
            assert_eq!(ended.0.memory_bytes, None, "no reading without a turn");
        }
        let (_, next) = warm_call(&handle, 2, "one", Vec::new(), &link, limits(5_000));
        assert_eq!(warm_value(&next.recv_timeout(WAIT).unwrap()), 1.0);
        let msgs: Vec<_> = host
            .try_iter()
            .filter(|(addr, _)| *addr == Addr::Run(1))
            .map(|(_, msg)| msg)
            .collect();
        // Only on a free core its timer may have fired, and only before the answer.
        let fired = matches!(
            msgs.first(),
            Some(Outbound::BridgeCall { args, .. }) if called_with(args, "late")
        );
        let answer = &msgs[usize::from(fired && !held_on)..];
        assert!(matches!(answer, [Outbound::Result { .. }]), "{msgs:?}");
        stop_with(&loops, handle);
        order
    }

    #[test]
    fn a_held_warm_reply_past_the_grace_wall_is_not_delivered() {
        let loops = loops(1, MAX_WAITING);
        let code = "export async function g() { \
                    const bg = Promise.all([tool(), tool()]); waitUntil(bg); return await tool(); }";
        let handle = spawn_warm(&loops, code.to_string(), 0);
        let (link, host) = channel_link();
        let mut l = limits(5_000);
        l.grace_ms = 150;
        let (token, done) = warm_call(&handle, 1, "g", Vec::new(), &link, l);
        let ids: Vec<u32> = (0..3)
            .map(|_| match host.recv_timeout(WAIT).expect("a tool call") {
                (_, Outbound::BridgeCall { call_id, .. }) => call_id,
                (_, other) => panic!("expected a BridgeCall, got {other:?}"),
            })
            .collect();
        let t0 = Instant::now();
        let hog = start_hog(&loops, 500);
        for (id, at) in [(ids[2], 50), (ids[0], 100), (ids[1], 300)] {
            std::thread::sleep(Duration::from_millis(at).saturating_sub(t0.elapsed()));
            reply(&handle, token, id);
        }
        expect_cpu_kill(&hog);
        let ended = done.recv_timeout(WAIT).expect("the call ends");
        let bg = ended.0.result.as_ref().unwrap().background.as_ref();
        assert_eq!(bg.expect("a grace phase").status, GraceStatus::Truncated);
    }

    #[test]
    fn a_warm_abort_after_the_wall_boundary_ends_with_the_wall_timeout() {
        let loops = loops(1, MAX_WAITING);
        let handle = spawn_warm(&loops, WAITS_FOR_TOOL.to_string(), 0);
        let (link, host) = channel_link();
        let mut l = limits(5_000);
        l.wall_time_ms = 100;
        let (token, done) = warm_call(&handle, 1, "wait", Vec::new(), &link, l);
        let t0 = Instant::now();
        host.recv_timeout(WAIT).expect("the call waits on tool");
        let hog = start_hog(&loops, 500);
        std::thread::sleep(Duration::from_millis(300).saturating_sub(t0.elapsed()));
        handle
            .sender()
            .send(RoutedEvent::new(
                token,
                RunEvent::Host(Inbound::Terminate {
                    mode: TerminateMode::Soft,
                }),
            ))
            .expect("the instance takes the abort");
        let ended = done.recv_timeout(WAIT).expect("answered");
        let hog_end = expect_cpu_kill(&hog);
        assert!(ended.2 < hog_end, "the abort waited for a core");
        assert!(
            matches!(warm_error(&ended), RunError::WallTimeout),
            "{:?}",
            warm_error(&ended)
        );
        let wall = ended.0.result.as_ref().unwrap_err().wall_time_ms;
        assert!((wall - 100.0).abs() < 20.0, "wall {wall} ms");
    }

    #[test]
    fn an_abort_that_came_during_a_warm_turn_is_answered_after_it() {
        let loops = loops(1, MAX_WAITING);
        let code = "export async function busy() { const p = tool(); \
                    let x = 0; for (let i = 0; i < 3e8; i++) x = (x + i) | 0; await p; return x; }\n\
                    export function one() { return 1; }";
        let handle = spawn_warm(&loops, code.to_string(), 0);
        let (link, host) = channel_link();
        let (busy, first) = warm_call(&handle, 1, "busy", Vec::new(), &link, limits(10_000));
        // The tool call marks the busy turn begun; its loop outlasts the sends below.
        let busy_call = match host.recv_timeout(WAIT).expect("the busy call calls tool") {
            (_, Outbound::BridgeCall { call_id, .. }) => call_id,
            (_, other) => panic!("expected a BridgeCall, got {other:?}"),
        };
        let (token, second) = warm_call(&handle, 2, "one", Vec::new(), &link, limits(5_000));
        handle
            .sender()
            .send(RoutedEvent::new(
                token,
                RunEvent::Host(Inbound::Terminate {
                    mode: TerminateMode::Soft,
                }),
            ))
            .expect("the instance takes the abort");
        let hog = submit(&loops, "for (;;) {}", limits(400), RunIo::None);
        reply(&handle, busy, busy_call);
        let first = first.recv_timeout(WAIT).expect("the busy call ends");
        warm_value(&first);
        let ended = second.recv_timeout(WAIT).expect("answered");
        let hog_end = expect_cpu_kill(&hog);
        assert!(ended.2 < hog_end, "the abort waited for another turn");
        assert!(matches!(warm_error(&ended), RunError::Aborted));
    }

    #[test]
    fn a_timer_due_before_the_wall_keeps_a_later_abort_aborted() {
        fn attempt() -> Attempt {
            let loops = loops(1, MAX_WAITING);
            let mut l = limits(5_000);
            l.wall_time_ms = 1_000;
            let submitted = Instant::now();
            let (done, host) = submit_io(
                &loops,
                "myTool(); await new Promise(r => setTimeout(r, 500)); export default 1",
                l,
            );
            call_id(&host);
            let parked = host.parked();
            let t0 = Instant::now();
            let hog = Hog::start(&loops, 2_500);
            std::thread::sleep(Duration::from_millis(1_500).saturating_sub(t0.elapsed()));
            let sent = Instant::now();
            let abort = Inbound::Terminate {
                mode: TerminateMode::Soft,
            };
            host.send_at(abort, sent);
            let queued = Instant::now();
            let (result, _, at) = done.recv_timeout(WAIT).expect("answered");
            let held = hog.end();
            let (duration, wall) = match &result {
                Ok(out) => (out.duration_ms, out.wall_time_ms),
                Err(failure) => (failure.duration_ms, failure.wall_time_ms),
            };
            let times = host.times(duration, wall, 1_000);
            let due = times.timer_due(0, 500, parked);
            // It may end well only when no hog held the core from before the timer
            // was due until the abort.
            let ended = MayEnd {
                well: held.began > due || queued > held.ended,
                at_wall: Some((submitted, 1_000)),
                aborted: Some(sent),
            }
            .check(&result, at);
            // A timer set in time is due before the abort and the limit.
            times.check_wall_least(480.0);
            if let Ok(out) = &result {
                assert_eq!(get_field(out, "default"), Some(WireValue::Number(1.0)));
            }
            loops.stop_idle();
            let wait = answered(sent, queued, parked, due, ended);
            let counted = held.check_uncounted(&times, &wait);
            held.proves(&wait)?;
            times.check_counted_least(due - times.start);
            assert!(at < held.ended, "the abort waited for a core");
            let failure = result.unwrap_err();
            assert!(
                matches!(failure.error, RunError::Aborted),
                "{:?}",
                failure.error
            );
            counted
        }
        until_in_order(attempt);
    }

    #[test]
    fn a_warm_timer_due_before_the_wall_keeps_a_later_abort_aborted() {
        fn attempt() -> Attempt {
            let loops = loops(1, MAX_WAITING);
            let code = "export async function t() { \
                    tool(); await new Promise(r => setTimeout(r, 500)); return 1; }";
            let handle = spawn_warm(&loops, code.to_string(), 0);
            let (link, host, stamps) = stamped_link();
            let mut l = limits(5_000);
            l.wall_time_ms = 1_000;
            let submitted = Instant::now();
            let (token, done) =
                warm_call_observed(&handle, 1, "t", Vec::new(), &link, l, stamps.clone());
            warm_call_id(&host);
            let parked = stamps.parked();
            let t0 = Instant::now();
            let hog = Hog::start(&loops, 2_500);
            std::thread::sleep(Duration::from_millis(1_500).saturating_sub(t0.elapsed()));
            let sent = Instant::now();
            let event = RunEvent::Host(Inbound::Terminate {
                mode: TerminateMode::Soft,
            });
            handle
                .sender()
                .send(RoutedEvent {
                    token,
                    event,
                    at: sent,
                })
                .expect("the instance takes the abort");
            let queued = Instant::now();
            let ended = done.recv_timeout(WAIT).expect("answered");
            let held = hog.end();
            let (duration, wall) = match &ended.0.result {
                Ok(out) => (out.duration_ms, out.wall_time_ms),
                Err(failure) => (failure.duration_ms, failure.wall_time_ms),
            };
            let times = stamps.times(duration, wall, 1_000);
            let due = times.timer_due(0, 500, parked);
            // It may end well only when no hog held the core from before the timer
            // was due until the abort.
            let at = MayEnd {
                well: held.began > due || queued > held.ended,
                at_wall: Some((submitted, 1_000)),
                aborted: Some(sent),
            }
            .check(&ended.0.result, ended.2);
            // A timer set in time is due before the abort and the limit.
            times.check_wall_least(480.0);
            if ended.0.result.is_ok() {
                assert_eq!(warm_value(&ended), 1.0);
            }
            stop_with(&loops, handle);
            let wait = answered(sent, queued, parked, due, at);
            let counted = held.check_uncounted(&times, &wait);
            held.proves(&wait)?;
            times.check_counted_least(due - times.start);
            assert!(ended.2 < held.ended, "the abort waited for a core");
            assert!(
                matches!(warm_error(&ended), RunError::Aborted),
                "{:?}",
                warm_error(&ended)
            );
            counted
        }
        until_in_order(attempt);
    }

    /// Parks on a tool reply, then calls the tool again and holds the core
    /// until its CPU limit; returns its end, its host and the call id to reply to.
    fn start_returning_hog(
        loops: &Arc<Loops>,
        cpu_time_ms: u32,
    ) -> (crossbeam_channel::Receiver<Ended>, TestHost, u32) {
        let (done, host) = submit_io(
            loops,
            "await myTool(); myTool(); for (;;) {}",
            limits(cpu_time_ms),
        );
        let id = call_id(&host);
        (done, host, id)
    }

    fn sleep_until(at: Instant) {
        std::thread::sleep(at.saturating_duration_since(Instant::now()));
    }

    #[test]
    fn an_abort_behind_a_held_reply_past_the_wall_ends_with_the_wall_timeout() {
        let loops = loops(1, MAX_WAITING);
        let mut l = limits(5_000);
        l.wall_time_ms = 100;
        // Its reply arrives before B, so the run's turn for A ends with B
        // held and the run queued behind this hog. Parked before the run, so
        // its start is not in the run's wait.
        let (second, second_host, second_call) = start_returning_hog(&loops, 400);
        let (done, host) = submit_io(
            &loops,
            "const a = myTool('a'), b = myTool('b'); await a; await b; export default 1",
            l,
        );
        let (a, b) = (call_id(&host), call_id(&host));
        let parked = Instant::now();
        let first = start_hog(&loops, 300);
        // A at once, B well past the wall boundary, both held behind `first`.
        host.send(bridge_resp_ok(a, &WireValue::Number(1.0)));
        sleep_until(parked + Duration::from_millis(140));
        second_host.send(bridge_resp_ok(second_call, &WireValue::Number(0.0)));
        sleep_until(parked + Duration::from_millis(150));
        host.send(bridge_resp_ok(b, &WireValue::Number(2.0)));
        expect_cpu_kill(&first);
        // Its second call: the run's turn for A ended, so the abort finds B held.
        call_id(&second_host);
        host.send(Inbound::Terminate {
            mode: TerminateMode::Soft,
        });
        let (result, _, at) = done.recv_timeout(WAIT).expect("answered");
        let hog_end = expect_cpu_kill(&second);
        assert!(at < hog_end, "the abort waited for a core");
        let failure = result.unwrap_err();
        assert!(
            matches!(failure.error, RunError::WallTimeout),
            "{:?}",
            failure.error
        );
        assert!(
            (failure.wall_time_ms - 100.0).abs() < 20.0,
            "wall {} ms",
            failure.wall_time_ms
        );
    }

    #[test]
    fn a_warm_abort_behind_a_held_reply_past_the_wall_ends_with_the_wall_timeout() {
        until_in_order(warm_abort_behind_a_held_reply);
    }

    fn warm_abort_behind_a_held_reply() -> Attempt {
        let loops = loops(1, MAX_WAITING);
        let code = "export async function t() { \
                    const a = tool(), b = tool(); await a; await b; return 1; }";
        let handle = spawn_warm(&loops, code.to_string(), 0);
        let (link, host, stamps) = stamped_link();
        let mut l = limits(5_000);
        l.wall_time_ms = 100;
        // Its reply arrives before B, so the call waits behind this hog with
        // B held. Parked before the call, so its start is not in the call's wait.
        let (second, second_host, second_call) = start_returning_hog(&loops, 400);
        let resume = second_host.observer().block_at(1);
        let (token, done) =
            warm_call_observed(&handle, 1, "t", Vec::new(), &link, l, stamps.clone());
        let mut calls = [0; 2];
        for call in &mut calls {
            *call = match host.recv_timeout(WAIT).expect("the call calls tool") {
                (_, Outbound::BridgeCall { call_id, .. }) => call_id,
                (_, other) => panic!("expected a BridgeCall, got {other:?}"),
            };
        }
        let release_first = hold_loop(&loops, limits(300), WAIT);
        let parked = stamps.parked();
        // A arrived as the call parked, even if setting up the hog took most of its wall.
        reply_at(&handle, token, calls[0], parked);
        sleep_until(parked + Duration::from_millis(140));
        second_host.send(bridge_resp_ok(second_call, &WireValue::Number(0.0)));
        sleep_until(parked + Duration::from_millis(150));
        reply(&handle, token, calls[1]);
        release_first();
        // Its second call: the call's turn for A ended, so the abort finds B held.
        call_id(&second_host);
        let sent = Instant::now();
        let taken = send_unless_over(
            &handle,
            &done,
            token,
            Inbound::Terminate {
                mode: TerminateMode::Soft,
            },
            sent,
        );
        let deadline = Instant::now() + WAIT;
        resume
            .send_deadline((), deadline)
            .expect("the second hog still holds the core");
        let ended = done.recv_deadline(deadline).expect("answered");
        let hog_end = expect_cpu_kill(&second);
        assert!(ended.2 < hog_end, "the abort waited for a core");
        assert!(
            matches!(warm_error(&ended), RunError::WallTimeout),
            "{:?}",
            warm_error(&ended)
        );
        let failure = ended.0.result.as_ref().unwrap_err();
        let wall = failure.wall_time_ms;
        assert!((wall - 100.0).abs() < 20.0, "wall {wall} ms");
        stop_with(&loops, handle);
        if ended.0.tainted {
            // The watchdog interrupted a turn before the abort could reach it.
            stamps.times(failure.duration_ms, wall, 100);
            assert!(ended.2 <= sent && wall >= 100.0);
            return Err("a turn took the wall limit before the abort".to_string());
        }
        assert!(
            taken && ended.0.swept && sent <= ended.2,
            "the abort answered a parked call"
        );
        Ok(())
    }

    /// Calls tool `b` when its turn begins, computes for about 100 ms, then
    /// calls `end`: an abort sent until that turn parks came during it.
    const BUSY_AFTER_A: &str = "await a; const b = TOOL('b'); let x = 0; \
                                for (let i = 0; i < 1e8; i++) x = (x + i) | 0; TOOL('end');";

    /// Waits for the run's next call; `false` once it ended without one.
    fn call_or_end(host: &TestHost, done: &crossbeam_channel::Receiver<Ended>) -> bool {
        let gone = Instant::now() + WAIT;
        loop {
            let ended = !done.is_empty();
            match host.recv_timeout(Duration::from_millis(1)) {
                Some(Outbound::BridgeCall { .. }) => return true,
                Some(other) => panic!("expected a BridgeCall, got {other:?}"),
                None if ended => return false,
                None => assert!(Instant::now() < gone, "the run neither calls nor ends"),
            }
        }
    }

    #[test]
    fn an_abort_during_a_late_turn_past_the_wall_ends_aborted() {
        until_in_order(abort_during_a_late_turn);
    }

    /// Made again when the abort came after the turn, or the machine was so slow
    /// that the watchdog cut the turn off.
    fn abort_during_a_late_turn() -> Attempt {
        let loops = loops(1, MAX_WAITING);
        let mut l = limits(5_000);
        l.wall_time_ms = 1_000;
        let code = format!(
            "const a = myTool('a'); {} export default (await b) + x",
            BUSY_AFTER_A.replace("TOOL", "myTool")
        );
        let submitted = Instant::now();
        let (done, host) = submit_io(&loops, &code, l);
        let a = call_id(&host);
        let parked = Instant::now();
        let hog = Hog::start(&loops, 1_500);
        // Later, the time up to `parked` would say little about the run's own.
        // Without its reply it ends at its limit, which passes before or during the hog.
        if hog.began > parked + Duration::from_millis(200) || hog.began > boundary(submitted) {
            let held = hog.end();
            let (result, _, ended) = done.recv_timeout(WAIT).expect("answered");
            let checked = MayEnd {
                at_wall: Some((submitted, 1_000)),
                ..Default::default()
            }
            .check(&result, ended)
            .soon_after(held.ended);
            held.check_overlap(checked, held.ended);
            loops.stop_idle();
            let failure = result.unwrap_err();
            let times = host.times(failure.duration_ms, failure.wall_time_ms, 1_000);
            // A first turn that took all of the limit left no wait to check.
            if times.first_ms < 1_000.0 {
                times.check_limit();
            }
            return Err("the core was taken too late".to_string());
        }
        host.send_at(bridge_resp_ok(a, &WireValue::Number(1.0)), parked);
        let queued = Instant::now();
        let called = call_or_end(&host, &done);
        let sending = Instant::now();
        if called {
            let abort = Inbound::Terminate {
                mode: TerminateMode::Soft,
            };
            host.send_at(abort, sending);
        }
        let held = hog.end();
        let (result, _, ended) = done.recv_timeout(WAIT).expect("answered");
        let ended_at = MayEnd {
            at_wall: Some((submitted, 1_000)),
            aborted: called.then_some(sending),
            ..Default::default()
        }
        .check(&result, ended);
        let failure = result.unwrap_err();
        let times = host.times(failure.duration_ms, failure.wall_time_ms, 1_000);
        loops.stop_idle();
        let order = waited(
            &held,
            host.sent_at(0),
            queued,
            boundary(submitted),
            ended_at,
        );
        held.proves(&order)?;
        // Its abort came during that turn until the turn was over.
        let left = times.turn_end(held.ended);
        // A turn that ended by itself made its last call, before any answer, and
        // another one followed for its end. One that was cut off was the last.
        let last_call = match host.recv_timeout(Duration::ZERO) {
            Some(Outbound::BridgeCall { args, .. }) => {
                assert!(called_with(&args, "end"), "calls in the wrong order");
                true
            }
            _ => false,
        };
        let whole = last_call && left.is_some();
        if whole && left.is_some_and(|left| sending > left) {
            // Parked again before the abort: the core wait did not count.
            assert!(
                matches!(failure.error, RunError::Aborted | RunError::WallTimeout),
                "{:?}",
                failure.error
            );
            // Its own time only: up to its reply, then from its turn for that on.
            let from = parked.max(times.first_end);
            let right = (from - times.start)
                + sending.saturating_duration_since(times.turn_after(held.ended));
            held.check_counted(&times, &Wait { from, ..order }, right)?;
            return Err("the abort came after the turn".to_string());
        }
        assert!(
            sending > parked + Duration::from_millis(1_000),
            "past the wall"
        );
        let aborted = matches!(failure.error, RunError::Aborted);
        assert!(
            (aborted && whole) || matches!(failure.error, RunError::WallTimeout),
            "{:?}",
            failure.error
        );
        // At its wall limit: only when the run's own time used that up.
        // Its reply arrived at `parked`, or in its first turn.
        let own = times.own(held.ended) + parked.saturating_duration_since(times.first_end);
        assert!(
            aborted || (own > Duration::from_millis(980) && failure.wall_time_ms > 980.0),
            "ended after {own:?}, wall {} ms",
            failure.wall_time_ms
        );
        let from = parked.max(times.first_end);
        if !whole {
            // Until its reply arrived, all the same: that waited for the core.
            held.check_uncounted(&times, &Wait { from, ..order })?;
            return Err("the watchdog cut the turn off".to_string());
        }
        again_if(!aborted, "the run's own time used up its wall")?;
        // The core wait did not count, only the turn after it.
        let turn = left.map(|left| left - times.turn_after(held.ended));
        let right = (from - times.start) + turn.unwrap_or_default();
        let wait = Wait {
            from: held.began,
            resumed: host.sent_at(2),
            ..order
        };
        held.check_counted(&times, &wait, right)
    }

    #[test]
    fn a_warm_abort_during_a_late_turn_past_the_wall_ends_aborted() {
        until_in_order(abort_during_a_late_warm_turn);
    }

    /// Made again when the abort came after the turn, or the machine was so slow
    /// that the watchdog cut the turn off.
    fn abort_during_a_late_warm_turn() -> Attempt {
        let loops = loops(1, MAX_WAITING);
        let code = format!(
            "export async function t() {{ const a = tool(); {} return (await b) + x; }}",
            BUSY_AFTER_A.replace("TOOL", "tool")
        );
        let handle = spawn_warm(&loops, code, 0);
        let (link, host, stamps) = stamped_link();
        let mut l = limits(5_000);
        l.wall_time_ms = 1_000;
        let submitted = Instant::now();
        let (token, done) =
            warm_call_observed(&handle, 1, "t", Vec::new(), &link, l, stamps.clone());
        let a = warm_call_id(&host);
        let parked = Instant::now();
        let hog = Hog::start(&loops, 1_500);
        // Later, the time up to `parked` would say little about the run's own.
        // Without its reply it ends at its limit, which passes before or during the hog.
        if hog.began > parked + Duration::from_millis(200) || hog.began > boundary(submitted) {
            let held = hog.end();
            let ended = done.recv_timeout(WAIT).expect("answered");
            let checked = MayEnd {
                at_wall: Some((submitted, 1_000)),
                ..Default::default()
            }
            .check(&ended.0.result, ended.2)
            .soon_after(held.ended);
            held.check_overlap(checked, held.ended);
            stop_with(&loops, handle);
            let failure = ended.0.result.as_ref().unwrap_err();
            let times = stamps.times(failure.duration_ms, failure.wall_time_ms, 1_000);
            // A first turn that took all of the limit left no wait to check.
            if times.first_ms < 1_000.0 {
                times.check_limit();
            }
            return Err("the core was taken too late".to_string());
        }
        reply_at(&handle, token, a, parked);
        let queued = Instant::now();
        let called = match host.recv_timeout(WAIT).expect("the call calls or ends") {
            (_, Outbound::BridgeCall { .. }) => true,
            (_, Outbound::Result { .. }) => false,
            (_, other) => panic!("expected a BridgeCall, got {other:?}"),
        };
        let sending = Instant::now();
        let abort = Inbound::Terminate {
            mode: TerminateMode::Soft,
        };
        let refused = called && !send_unless_over(&handle, &done, token, abort, sending);
        let held = hog.end();
        let ended = done.recv_timeout(WAIT).expect("answered");
        let ended_at = MayEnd {
            at_wall: Some((submitted, 1_000)),
            aborted: called.then_some(sending),
            ..Default::default()
        }
        .check(&ended.0.result, ended.2);
        stop_with(&loops, handle);
        let failure = ended.0.result.as_ref().unwrap_err();
        let times = stamps.times(failure.duration_ms, failure.wall_time_ms, 1_000);
        let order = waited(&held, stamps.at(0), queued, boundary(submitted), ended_at);
        held.proves(&order)?;
        // Its abort came during that turn until the turn was over.
        let left = times.turn_end(held.ended);
        // A turn that ended by itself made its last call, before any answer, and
        // another one followed for its end. One that was cut off was the last.
        let last_call = match host.try_recv() {
            Ok((_, Outbound::BridgeCall { args, .. })) => {
                assert!(called_with(&args, "end"), "calls in the wrong order");
                true
            }
            _ => false,
        };
        let whole = last_call && left.is_some() && !refused;
        if whole && left.is_some_and(|left| sending > left) {
            // Parked again before the abort: the core wait did not count.
            assert!(
                matches!(
                    warm_error(&ended),
                    RunError::Aborted | RunError::WallTimeout
                ),
                "{:?}",
                warm_error(&ended)
            );
            // Its own time only: up to its reply, then from its turn for that on.
            let from = parked.max(times.first_end);
            let right = (from - times.start)
                + sending.saturating_duration_since(times.turn_after(held.ended));
            held.check_counted(&times, &Wait { from, ..order }, right)?;
            return Err("the abort came after the turn".to_string());
        }
        assert!(
            sending > parked + Duration::from_millis(1_000),
            "past the wall"
        );
        let aborted = matches!(warm_error(&ended), RunError::Aborted);
        assert!(
            (aborted && whole) || matches!(warm_error(&ended), RunError::WallTimeout),
            "{:?}",
            warm_error(&ended)
        );
        // At its wall limit: only when the run's own time used that up.
        // Its reply arrived at `parked`, or in its first turn.
        let own = times.own(held.ended) + parked.saturating_duration_since(times.first_end);
        assert!(
            aborted || (own > Duration::from_millis(980) && failure.wall_time_ms > 980.0),
            "ended after {own:?}, wall {} ms",
            failure.wall_time_ms
        );
        let from = parked.max(times.first_end);
        if !whole {
            // Until its reply arrived, all the same: that waited for the core.
            held.check_uncounted(&times, &Wait { from, ..order })?;
            return Err("the watchdog cut the turn off".to_string());
        }
        again_if(!aborted, "the run's own time used up its wall")?;
        // The core wait did not count, only the turn after it.
        let turn = left.map(|left| left - times.turn_after(held.ended));
        let right = (from - times.start) + turn.unwrap_or_default();
        let wait = Wait {
            from: held.began,
            resumed: stamps.at(2),
            ..order
        };
        held.check_counted(&times, &wait, right)
    }

    #[test]
    fn a_short_wall_limit_cuts_off_a_turn_in_time() {
        until_in_order(cut_off_a_turn_at_a_short_wall);
    }

    /// Retry at 120 ms of reported CPU or wall time. If every cut-off is that
    /// late, the test fails.
    fn cut_off_a_turn_at_a_short_wall() -> Attempt {
        let loops = loops(1, MAX_WAITING);
        let mut l = limits(30_000);
        l.wall_time_ms = 100;
        let submitted = Instant::now();
        let (done, host) = submit_io(&loops, "for (;;) {}", l);
        let (result, _, at) = done.recv_timeout(WAIT).expect("the run is cut off");
        loops.stop_idle();
        MayEnd {
            at_wall: Some((submitted, 100)),
            ..Default::default()
        }
        .check(&result, at)
        .soon_after(host.observer().started() + Duration::from_millis(100));
        let failure = result.unwrap_err();
        assert!(
            failure.wall_time_ms >= 99.0,
            "cut off after {} ms",
            failure.wall_time_ms
        );
        let late = failure.cpu_time_ms >= 120.0 || failure.wall_time_ms >= 120.0;
        again_if(late, "the watchdog came late")
    }

    // ── Answers to what a late turn asked for ─────────────────────────────

    /// Wall limit of the runs below, and the longer wait for a core.
    const CAP: Duration = Duration::from_millis(1_000);
    const CORE_WAIT: Duration = Duration::from_millis(1_200);

    /// Runs `on_send` inside the run's own turn: what it answers has arrived
    /// before that turn can end.
    struct TurnLink<F>(F, crossbeam_channel::Sender<(Addr, Outbound)>);

    impl<F: Fn(&Outbound) + Send + Sync> HostLink for TurnLink<F> {
        fn send(&self, to: Addr, msg: Outbound) -> Result<(), crate::link::LinkError> {
            (self.0)(&msg);
            self.1.send((to, msg)).ok();
            Ok(())
        }
    }

    /// A run whose one turn lasts until `in_turn` returns.
    fn submit_holder(
        loops: &Arc<Loops>,
        in_turn: impl Fn() + Send + Sync + 'static,
    ) -> crossbeam_channel::Receiver<Ended> {
        let (out, _) = crossbeam_channel::unbounded();
        let link = TurnLink(
            move |msg: &Outbound| {
                if matches!(msg, Outbound::BridgeCall { .. }) {
                    in_turn();
                }
            },
            out,
        );
        let (_, events) = crate::v8::oneoff_channel();
        let io = RunIo::Channel {
            events,
            link: Arc::new(link),
        };
        submit(loops, "myTool()", limits(5_000), io)
    }

    /// Holds a core from its return until the sender is dropped.
    fn hold_core(
        loops: &Arc<Loops>,
    ) -> (
        crossbeam_channel::Sender<()>,
        crossbeam_channel::Receiver<Ended>,
    ) {
        let (release, released) = crossbeam_channel::bounded::<()>(0);
        let (held_tx, held) = crossbeam_channel::bounded(1);
        let done = submit_holder(loops, move || {
            held_tx.send(()).ok();
            released.recv().ok();
        });
        held.recv_timeout(WAIT).expect("the holder has the core");
        (release, done)
    }

    fn free_core(
        held: (
            crossbeam_channel::Sender<()>,
            crossbeam_channel::Receiver<Ended>,
        ),
    ) {
        drop(held.0);
        drop(held.1.recv_timeout(WAIT).expect("the holder ends"));
    }

    /// What the host does at the run's `n`th call (from 1) or at a pull, from
    /// inside the turn; `send` puts a message to the run in its queue.
    type InTurn = Box<dyn Fn(u32, &Outbound, &dyn Fn(Inbound)) + Send + Sync>;

    type Feed = Arc<dyn Fn(Inbound) + Send + Sync>;

    struct LateRun {
        send: Feed,
        host: crossbeam_channel::Receiver<(Addr, Outbound)>,
        end: Box<dyn Fn() -> (Result<Output, FailureOutput>, Instant)>,
        /// Stops the loops once the ended run left them.
        stop: Option<Box<dyn FnOnce()>>,
    }

    impl Drop for LateRun {
        fn drop(&mut self) {
            if let Some(stop) = self.stop.take() {
                stop();
            }
        }
    }

    /// Queues a short run on the one core, once; [`Behind::check`] sees that
    /// a run to be served before it ended before it.
    struct Behind(
        crossbeam_channel::Sender<crossbeam_channel::Receiver<Ended>>,
        crossbeam_channel::Receiver<crossbeam_channel::Receiver<Ended>>,
    );

    impl Behind {
        fn new() -> Self {
            let (tx, rx) = crossbeam_channel::bounded(1);
            Self(tx, rx)
        }

        /// Queues it now; also from inside a turn.
        fn queue(&self, loops: &Arc<Loops>) {
            let short = submit(loops, "export default 1", limits(5_000), RunIo::None);
            self.0.send(short).ok();
        }

        /// The short run needs the core, so a run that parked instead of
        /// ending at once ends after it.
        fn check(&self, run_ended: Instant) {
            let short = self.1.recv_timeout(WAIT).expect("a short run was queued");
            let ended = short.recv_timeout(WAIT).expect("the short run ends");
            assert!(run_ended <= ended.2, "the run did not end at once");
            ok(ended);
        }
    }

    impl LateRun {
        fn call_id(&self) -> u32 {
            loop {
                if let (_, Outbound::BridgeCall { call_id, .. }) =
                    self.host.recv_timeout(WAIT).expect("the run calls tool")
                {
                    return call_id;
                }
            }
        }

        /// Answer `call` at once, but give the run its core only after
        /// [`CORE_WAIT`].
        fn answer_late(&self, loops: &Arc<Loops>, call: u32) {
            let held = hold_core(loops);
            (self.send)(number(call));
            std::thread::sleep(CORE_WAIT);
            free_core(held);
        }

        /// Ended well, below the limit, after a core wait longer than it.
        fn expect_delivered(&self) -> Instant {
            let (result, at) = (self.end)();
            check_delivered(result);
            at
        }

        /// Ended well as [`LateRun::expect_delivered`] or, in `grace`, as
        /// [`LateRun::expect_background_done`] wants it. An end at the limit
        /// is right only after all of it: at most `used` until the core was
        /// free at `freed`, and what came after.
        fn delivered_in_time(&self, grace: bool, used: Duration, freed: Instant) -> Attempt {
            let (result, ended) = (self.end)();
            let cut = match &result {
                Ok(out) => {
                    (out.background.as_ref()).is_some_and(|bg| bg.status == GraceStatus::Truncated)
                }
                Err(failure) => matches!(failure.error, RunError::WallTimeout),
            };
            if cut && used + (ended - freed) >= CAP {
                return Err("the machine used up the limit".to_string());
            }
            if grace {
                check_background_done(&background_of(result));
            } else {
                check_delivered(result);
            }
            Ok(())
        }

        /// Ended at its limit, before the short run queued behind the item
        /// that ends it.
        fn expect_wall_timeout(&self, behind: &Behind) {
            let (result, at) = (self.end)();
            match result {
                Err(f) => {
                    assert!(matches!(f.error, RunError::WallTimeout), "{:?}", f.error);
                    let (wall, cap) = (f.wall_time_ms, CAP.as_secs_f64() * 1e3);
                    assert!(wall >= cap && wall < 2.0 * cap, "wall {wall} ms");
                }
                Ok(out) => panic!("ran on past its wall limit: {} ms", out.wall_time_ms),
            }
            behind.check(at);
        }

        /// The ended run made no call that the test has not taken.
        fn expect_no_more_calls(&self) {
            let mut sent = self.host.try_iter();
            assert!(
                !sent.any(|(_, msg)| matches!(msg, Outbound::BridgeCall { .. })),
                "the run went on"
            );
        }

        fn background(&self) -> (GraceReport, Instant) {
            let (result, at) = (self.end)();
            (background_of(result), at)
        }

        /// The background work ended well, below its limit, after a core wait
        /// longer than it.
        fn expect_background_done(&self) {
            check_background_done(&self.background().0);
        }

        /// The background work was ended once its own time was used up.
        fn expect_background_cut(&self) -> Instant {
            let (bg, at) = self.background();
            assert_eq!(bg.status, GraceStatus::Truncated, "{bg:?}");
            assert!(bg.wall_time_ms >= CAP.as_secs_f64() * 1e3, "{bg:?}");
            at
        }
    }

    fn check_delivered(result: Result<Output, FailureOutput>) {
        let out = result.unwrap_or_else(|f| {
            panic!(
                "{:?} after {} ms, {CORE_WAIT:?} or more of them without a core",
                f.error, f.duration_ms
            )
        });
        let cap = CAP.as_secs_f64() * 1e3;
        assert!(out.wall_time_ms < cap, "wall {} ms", out.wall_time_ms);
        assert!(
            out.duration_ms - out.wall_time_ms > cap,
            "wall {} ms, duration {} ms",
            out.wall_time_ms,
            out.duration_ms
        );
    }

    fn background_of(result: Result<Output, FailureOutput>) -> GraceReport {
        let out = result.unwrap_or_else(|f| panic!("{:?}", f.error));
        out.background.expect("a grace phase")
    }

    fn check_background_done(bg: &GraceReport) {
        assert_eq!(bg.status, GraceStatus::Settled, "{bg:?}");
        let cap = CAP.as_secs_f64() * 1e3;
        assert!(bg.wall_time_ms < cap, "{bg:?}");
        assert!(bg.duration_ms - bg.wall_time_ms > cap, "{bg:?}");
    }

    /// V8's form of the number 1, without an isolate: hosts below answer on
    /// the thread that runs the guest.
    fn number(call_id: u32) -> Inbound {
        static ONE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
        let one = ONE.get_or_init(|| crate::testval::to_blob(&WireValue::Number(1.0)));
        Inbound::BridgeResponse {
            call_id,
            result: Ok(Some(one.clone())),
        }
    }

    /// Start `body`, an async function body calling `tool()`, as a warm call
    /// or as a one-off run.
    fn late_run(loops: &Arc<Loops>, warm: bool, body: &str, in_turn: InTurn) -> LateRun {
        let mut l = limits(5_000);
        l.wall_time_ms = CAP.as_millis() as u32;
        start_run(loops, warm, l, body, in_turn)
    }

    /// [`late_run`], with the limit on its background work instead.
    fn late_background(loops: &Arc<Loops>, warm: bool, body: &str, in_turn: InTurn) -> LateRun {
        let mut l = limits(5_000);
        l.grace_ms = CAP.as_millis() as u32;
        start_run(loops, warm, l, body, in_turn)
    }

    fn start_run(
        loops: &Arc<Loops>,
        warm: bool,
        l: Limits,
        body: &str,
        in_turn: InTurn,
    ) -> LateRun {
        number(0);
        let on = Arc::clone(loops);
        let (out, host) = crossbeam_channel::unbounded();
        let send: Arc<std::sync::OnceLock<Feed>> = Arc::default();
        let calls = AtomicU32::new(0);
        let to_run = Arc::clone(&send);
        let link: Arc<dyn HostLink> = Arc::new(TurnLink(
            move |msg: &Outbound| {
                let nth = match msg {
                    Outbound::BridgeCall { .. } => calls.fetch_add(1, Ordering::SeqCst) + 1,
                    _ => calls.load(Ordering::SeqCst),
                };
                in_turn(nth, msg, &|inbound| {
                    to_run.get().expect("the run was started")(inbound)
                });
            },
            out,
        ));
        let key =
            crate::webcodec::brand_key_for_token(&[0xab; crate::webcodec::DESCRIPTOR_TOKEN_LEN]);
        let ctl = Arc::default();
        if warm {
            let code = format!("export async function t() {{ {body} }}");
            let handle = spawn_warm(loops, code, 0);
            let (mut job, done) = warm_job(1, "t", Vec::new(), &link, l, Arc::new(NoopObserver));
            job.ctl_slot = Some(Arc::clone(&ctl));
            let to = RunHandle::for_test(job.token, Err(handle.sender()), ctl);
            let feed: Feed = Arc::new(move |msg| to.deliver(msg));
            send.set(Arc::clone(&feed)).ok();
            submit_job(&handle, job);
            return LateRun {
                send: feed,
                host,
                end: Box::new(move || {
                    let ended = done.recv_timeout(WAIT).expect("the call ends");
                    (ended.0.result, ended.2)
                }),
                stop: Some(Box::new(move || stop_with(&on, handle))),
            };
        }
        let (events_tx, events) = crate::v8::oneoff_channel();
        let token = crate::v8::alloc_run_token();
        let to = RunHandle::for_test(token, Ok(events_tx), Arc::clone(&ctl));
        let feed: Feed = Arc::new(move |msg| to.deliver(msg));
        send.set(Arc::clone(&feed)).ok();
        let (tx, done) = crossbeam_channel::bounded(1);
        loops
            .reserve()
            .expect("room for one more run")
            .submit(OneoffRun::new(
                format!("export default await (async () => {{ {body} }})()"),
                "<iso4>".to_string(),
                l,
                vec![HostGlobalDef::bridge("tool")],
                Vec::new(),
                RunIo::Channel { events, link },
                token,
                Arc::new(AtomicU32::new(0)),
                None,
                Some(ctl),
                Arc::new(NoopObserver),
                Some(EpilogueSpec {
                    run_id: 1,
                    report_memory: false,
                }),
                Some(key),
                Box::new(move |result, _, _| {
                    tx.send((result, Instant::now())).ok();
                    None
                }),
            ));
        LateRun {
            send: feed,
            host,
            end: Box::new(move || done.recv_timeout(WAIT).expect("the run ends")),
            stop: Some(Box::new(move || on.stop_idle())),
        }
    }

    /// Answers the calls `from..` in the turn that makes them.
    fn answers_from(from: u32) -> InTurn {
        Box::new(move |nth, msg, send| {
            if let Outbound::BridgeCall { call_id, .. } = msg {
                if nth >= from {
                    send(number(*call_id));
                }
            }
        })
    }

    fn an_answer_to_a_late_turn(warm: bool) {
        let loops = loops(1, MAX_WAITING);
        let run = late_run(
            &loops,
            warm,
            "await tool(); return await tool();",
            answers_from(2),
        );
        run.answer_late(&loops, run.call_id());
        run.expect_delivered();
    }

    #[test]
    fn an_answer_that_came_during_the_late_turn_that_asked_is_delivered() {
        an_answer_to_a_late_turn(false);
    }

    #[test]
    fn a_warm_answer_that_came_during_the_late_turn_that_asked_is_delivered() {
        an_answer_to_a_late_turn(true);
    }

    fn a_chain_of_late_turns(warm: bool) {
        let loops = loops(1, MAX_WAITING);
        let run = late_run(
            &loops,
            warm,
            "await tool(); await tool(); return await tool();",
            answers_from(2),
        );
        run.answer_late(&loops, run.call_id());
        run.expect_delivered();
    }

    #[test]
    fn answers_to_two_late_turns_in_a_row_are_delivered() {
        a_chain_of_late_turns(false);
    }

    #[test]
    fn warm_answers_to_two_late_turns_in_a_row_are_delivered() {
        a_chain_of_late_turns(true);
    }

    fn a_timer_of_a_late_turn(warm: bool) {
        let loops = loops(1, MAX_WAITING);
        let behind = Arc::new(Behind::new());
        let (in_turn, on) = (Arc::clone(&behind), Arc::clone(&loops));
        let run = late_run(
            &loops,
            warm,
            "await tool(); const due = new Promise(r => setTimeout(r, 20)); tool(); \
             await due; return 1;",
            // The second call comes after setTimeout: the turn outlasts it.
            Box::new(move |nth, msg, _| {
                if nth == 2 && matches!(msg, Outbound::BridgeCall { .. }) {
                    std::thread::sleep(Duration::from_millis(40));
                    in_turn.queue(&on);
                }
            }),
        );
        run.answer_late(&loops, run.call_id());
        behind.check(run.expect_delivered());
    }

    #[test]
    fn a_timer_set_and_due_in_a_late_turn_fires() {
        a_timer_of_a_late_turn(false);
    }

    #[test]
    fn a_warm_timer_set_and_due_in_a_late_turn_fires() {
        a_timer_of_a_late_turn(true);
    }

    /// A Response whose body the host streams as stream 7.
    fn streamed_response() -> Vec<u8> {
        let key =
            crate::webcodec::brand_key_for_token(&[0xab; crate::webcodec::DESCRIPTOR_TOKEN_LEN]);
        crate::testval::to_blob(&WireValue::Object(vec![
            (
                key,
                WireValue::Number(f64::from(crate::webcodec::TAG_RESPONSE)),
            ),
            ("status".to_string(), WireValue::Number(200.0)),
            ("statusText".to_string(), WireValue::String(String::new())),
            ("headers".to_string(), WireValue::Array(Vec::new())),
            ("body".to_string(), WireValue::Null),
            ("bodyStream".to_string(), WireValue::Number(7.0)),
        ]))
    }

    fn chunk(len: usize) -> Inbound {
        Inbound::StreamChunk {
            stream_id: 7,
            data: vec![1; len],
        }
    }

    const BODY_END: Inbound = Inbound::StreamEnd {
        stream_id: 7,
        error: None,
    };

    fn a_body_a_late_turn_asked_for(warm: bool) {
        let loops = loops(1, MAX_WAITING);
        let response = streamed_response();
        let run = late_run(
            &loops,
            warm,
            "await tool(); const text = await (await tool()).text(); \
             if (text.length !== 6) throw new Error(text); return 1;",
            Box::new(move |nth, msg, send| {
                if let (2, Outbound::BridgeCall { call_id, .. }) = (nth, msg) {
                    send(Inbound::BridgeResponse {
                        call_id: *call_id,
                        result: Ok(Some(response.clone())),
                    });
                    send(chunk(3));
                    send(chunk(3));
                    send(BODY_END);
                }
            }),
        );
        run.answer_late(&loops, run.call_id());
        run.expect_delivered();
    }

    #[test]
    fn a_body_that_came_during_the_late_turn_that_asked_is_delivered() {
        a_body_a_late_turn_asked_for(false);
    }

    #[test]
    fn a_warm_body_that_came_during_the_late_turn_that_asked_is_delivered() {
        a_body_a_late_turn_asked_for(true);
    }

    /// The guest cancels a body it asked for in the late turn; what the host
    /// had already sent of it is dropped.
    fn a_cancelled_body_a_late_turn_asked_for(warm: bool) {
        let loops = loops(1, MAX_WAITING);
        let response = streamed_response();
        let run = late_run(
            &loops,
            warm,
            "await tool(); const res = await tool(); res.body.cancel(); await tool(); return 1;",
            Box::new(move |nth, msg, send| match (nth, msg) {
                (2, Outbound::BridgeCall { call_id, .. }) => {
                    send(Inbound::BridgeResponse {
                        call_id: *call_id,
                        result: Ok(Some(response.clone())),
                    });
                    send(chunk(3));
                    send(chunk(3));
                    send(BODY_END);
                }
                (3, Outbound::BridgeCall { call_id, .. }) => send(number(*call_id)),
                _ => {}
            }),
        );
        run.answer_late(&loops, run.call_id());
        run.expect_delivered();
    }

    #[test]
    fn a_body_cancelled_in_the_late_turn_that_asked_does_not_end_the_run() {
        a_cancelled_body_a_late_turn_asked_for(false);
    }

    #[test]
    fn a_warm_body_cancelled_in_the_late_turn_that_asked_does_not_end_the_run() {
        a_cancelled_body_a_late_turn_asked_for(true);
    }

    /// Asked for and cancelled before the core wait; the host took longer than
    /// the limit for the chunk.
    fn an_old_cancelled_body_in_a_late_turn(warm: bool) {
        let loops = loops(1, MAX_WAITING);
        let behind = Arc::new(Behind::new());
        let (in_turn, on) = (Arc::clone(&behind), Arc::clone(&loops));
        let response = streamed_response();
        let run = late_run(
            &loops,
            warm,
            "const res = await tool(); res.body.cancel(); await tool(); await tool(); tool(); \
             return 1;",
            Box::new(move |nth, msg, send| match (nth, msg) {
                (1, Outbound::BridgeCall { call_id, .. }) => send(Inbound::BridgeResponse {
                    call_id: *call_id,
                    result: Ok(Some(response.clone())),
                }),
                (3, Outbound::BridgeCall { call_id, .. }) => {
                    send(chunk(3));
                    send(number(*call_id));
                    in_turn.queue(&on);
                }
                _ => {}
            }),
        );
        run.call_id();
        run.answer_late(&loops, run.call_id());
        run.expect_wall_timeout(&behind);
        run.call_id();
        run.expect_no_more_calls();
    }

    #[test]
    fn a_chunk_of_a_body_cancelled_before_the_core_wait_still_ends_the_run() {
        an_old_cancelled_body_in_a_late_turn(false);
    }

    #[test]
    fn a_warm_chunk_of_a_body_cancelled_before_the_core_wait_still_ends_the_run() {
        an_old_cancelled_body_in_a_late_turn(true);
    }

    /// The window is full before the core wait; the late turn reads it, and
    /// the host sends on under the credit of those reads.
    fn a_chunk_a_late_turn_made_room_for(warm: bool) {
        const CHUNK: usize = crate::types::STREAM_CHUNK_MAX_BYTES as usize;
        const FULL: usize = crate::types::STREAM_CREDIT_WINDOW_BYTES as usize / CHUNK;
        let loops = loops(1, MAX_WAITING);
        let pulls = AtomicU32::new(0);
        let run = late_run(
            &loops,
            warm,
            "const res = await tool(); await tool(); await tool(); let n = 0; \
             for await (const c of res.body) n += c.length; \
             if (n !== 5 * 65536) throw new Error('read ' + n); return 1;",
            Box::new(move |_, msg, send| {
                if matches!(msg, Outbound::StreamPull { .. }) {
                    match pulls.fetch_add(1, Ordering::SeqCst) {
                        0 => send(chunk(CHUNK)),
                        1 => send(BODY_END),
                        _ => {}
                    }
                }
            }),
        );
        (run.send)(Inbound::BridgeResponse {
            call_id: run.call_id(),
            result: Ok(Some(streamed_response())),
        });
        let second = run.call_id();
        for _ in 0..FULL {
            (run.send)(chunk(CHUNK));
        }
        (run.send)(number(second));
        // The third call: the run has taken the chunks.
        run.answer_late(&loops, run.call_id());
        run.expect_delivered();
    }

    #[test]
    fn a_chunk_sent_under_a_late_turns_credit_is_delivered() {
        a_chunk_a_late_turn_made_room_for(false);
    }

    #[test]
    fn a_warm_chunk_sent_under_a_late_turns_credit_is_delivered() {
        a_chunk_a_late_turn_made_room_for(true);
    }

    /// Asked for before the core wait: the host took longer than the limit.
    /// An answer to the late turn that came behind it changes nothing.
    fn an_old_answer_in_a_late_turn(warm: bool) {
        let loops = loops(1, MAX_WAITING);
        let behind = Arc::new(Behind::new());
        let (in_turn, on) = (Arc::clone(&behind), Arc::clone(&loops));
        let run = late_run(
            &loops,
            warm,
            "const old = tool(), first = tool(); await first; const x = tool(); \
             await x; tool(); await old; return 1;",
            Box::new(move |nth, msg, send| {
                if let (3, Outbound::BridgeCall { call_id, .. }) = (nth, msg) {
                    send(number(call_id - 2));
                    send(number(*call_id));
                    in_turn.queue(&on);
                }
            }),
        );
        run.call_id();
        run.answer_late(&loops, run.call_id());
        run.expect_wall_timeout(&behind);
        // The late turn's call; `x` was not delivered.
        run.call_id();
        run.expect_no_more_calls();
    }

    #[test]
    fn an_answer_asked_for_before_the_core_wait_still_ends_the_run() {
        an_old_answer_in_a_late_turn(false);
    }

    #[test]
    fn a_warm_answer_asked_for_before_the_core_wait_still_ends_the_run() {
        an_old_answer_in_a_late_turn(true);
    }

    /// The host needs longer than the limit for a call of a late turn, while
    /// the answer to that turn's other call waits for a core.
    fn a_slow_answer_to_a_late_turn(warm: bool) {
        let loops = loops(1, MAX_WAITING);
        let run = late_run(
            &loops,
            warm,
            "await tool(); const slow = tool(), quick = tool(); await quick; \
             tool(); await slow; tool(); return 1;",
            Box::new(|_, _, _| {}),
        );
        run.answer_late(&loops, run.call_id());
        let (slow, quick) = (run.call_id(), run.call_id());
        let held = hold_core(&loops);
        (run.send)(number(quick));
        std::thread::sleep(CORE_WAIT);
        (run.send)(number(slow));
        let behind = Behind::new();
        behind.queue(&loops);
        free_core(held);
        run.expect_wall_timeout(&behind);
        // The quick answer was delivered, the slow one was not.
        run.call_id();
        run.expect_no_more_calls();
    }

    #[test]
    fn a_slow_answer_to_a_late_turn_still_ends_the_run() {
        a_slow_answer_to_a_late_turn(false);
    }

    #[test]
    fn a_warm_slow_answer_to_a_late_turn_still_ends_the_run() {
        a_slow_answer_to_a_late_turn(true);
    }

    /// A timer turn after the core wait asks, gets its answer and lasts until
    /// an older timer beyond the limit is due.
    fn an_answer_before_an_old_timer(warm: bool) {
        const LIMIT: Duration = Duration::from_millis(2_000);
        const OLD: Duration = Duration::from_millis(2_300);
        let loops = loops(1, MAX_WAITING);
        let mut l = limits(5_000);
        l.wall_time_ms = LIMIT.as_millis() as u32;
        let old_set = std::sync::OnceLock::new();
        let run = start_run(
            &loops,
            warm,
            l,
            &format!(
                "let done; const answer = new Promise(r => {{ done = r; }}); \
                 setTimeout(() => done('old timer'), {}); await tool(); \
                 setTimeout(async () => done(await tool()), 0); tool(); \
                 const got = await answer; if (got !== 1) throw new Error(got); return 1;",
                OLD.as_millis()
            ),
            Box::new(move |nth, msg, send| {
                let Outbound::BridgeCall { call_id, .. } = msg else {
                    return;
                };
                match nth {
                    1 => old_set.set(Instant::now()).expect("one first call"),
                    // The timer turn is due when this one ends.
                    2 => std::thread::sleep(Duration::from_millis(5)),
                    _ => {
                        send(number(*call_id));
                        let due = *old_set.get().expect("a first call") + OLD;
                        std::thread::sleep(due.saturating_duration_since(Instant::now()));
                    }
                }
            }),
        );
        run.answer_late(&loops, run.call_id());
        let out = (run.end)().0.unwrap_or_else(|f| panic!("{:?}", f.error));
        let limit = LIMIT.as_secs_f64() * 1e3;
        assert!(out.wall_time_ms < limit, "wall {} ms", out.wall_time_ms);
    }

    #[test]
    fn an_answer_in_a_late_timer_turn_goes_before_an_older_later_timer() {
        an_answer_before_an_old_timer(false);
    }

    #[test]
    fn a_warm_answer_in_a_late_timer_turn_goes_before_an_older_later_timer() {
        an_answer_before_an_old_timer(true);
    }

    /// In a late timer turn an old answer arrives, then a nested timer that
    /// would settle the run is set and comes due: the answer ends the run.
    fn an_old_answer_before_a_nested_timer(warm: bool) {
        let loops = loops(1, MAX_WAITING);
        let behind = Arc::new(Behind::new());
        let (in_turn, on) = (Arc::clone(&behind), Arc::clone(&loops));
        let run = late_run(
            &loops,
            warm,
            "tool(); let done; const settled = new Promise(r => { done = r; }); await tool(); \
             setTimeout(() => { tool(); setTimeout(() => { tool(); done(); }, 0); tool(); }, 0); \
             tool(); await settled; return 1;",
            Box::new(move |nth, msg, send| {
                let Outbound::BridgeCall { call_id, .. } = msg else {
                    return;
                };
                match nth {
                    // Each turn outlasts the timer it sets.
                    3 => std::thread::sleep(Duration::from_millis(5)),
                    4 => send(number(call_id - 3)),
                    5 => {
                        std::thread::sleep(Duration::from_millis(5));
                        in_turn.queue(&on);
                    }
                    _ => {}
                }
            }),
        );
        run.call_id();
        run.answer_late(&loops, run.call_id());
        run.expect_wall_timeout(&behind);
        for _ in 3..=5 {
            run.call_id();
        }
        run.expect_no_more_calls();
    }

    #[test]
    fn an_old_answer_in_a_late_timer_turn_goes_before_a_nested_timer() {
        an_old_answer_before_a_nested_timer(false);
    }

    #[test]
    fn a_warm_old_answer_in_a_late_timer_turn_goes_before_a_nested_timer() {
        an_old_answer_before_a_nested_timer(true);
    }

    /// Both old timers are overdue when the run gets its core; the first sets
    /// a zero-delay one, which is next by the guest's clock.
    fn a_zero_delay_timer_before_an_old_timer(warm: bool) {
        let loops = loops(1, MAX_WAITING);
        let (holder_tx, holder) = crossbeam_channel::bounded(1);
        let on = Arc::clone(&loops);
        let run = late_run(
            &loops,
            warm,
            "let done; const first = new Promise(r => { done = r; }); \
             setTimeout(() => setTimeout(() => done('nested'), 0), 500); \
             setTimeout(() => done('old'), 1100); tool(); \
             const got = await first; if (got !== 'nested') throw new Error(got); return 1;",
            // Queued in the start turn, so ahead of both timers.
            Box::new(move |_, msg, _| {
                if matches!(msg, Outbound::BridgeCall { .. }) {
                    let held = submit_holder(&on, || std::thread::sleep(CORE_WAIT + CORE_WAIT));
                    holder_tx.send(held).ok();
                }
            }),
        );
        run.expect_delivered();
        let held = holder.recv_timeout(WAIT).expect("a holder was queued");
        drop(held.recv_timeout(WAIT).expect("the holder ends"));
    }

    #[test]
    fn a_zero_delay_timer_of_a_late_turn_fires_before_an_older_later_timer() {
        a_zero_delay_timer_before_an_old_timer(false);
    }

    #[test]
    fn a_warm_zero_delay_timer_of_a_late_turn_fires_before_an_older_later_timer() {
        a_zero_delay_timer_before_an_old_timer(true);
    }

    /// Holds the one core for two [`CORE_WAIT`]s behind the turn that asks.
    fn holder_behind(loops: &Arc<Loops>) -> impl Fn() + Send + Sync + use<> {
        let on = Arc::clone(loops);
        move || {
            drop(submit_holder(&on, || {
                std::thread::sleep(CORE_WAIT + CORE_WAIT);
            }));
        }
    }

    /// Timers set one inside the other, all overdue once the run gets its
    /// core: together they wait past the limit or stay below it.
    fn nested_timers(warm: bool, grace: bool, delays: &[u32]) {
        let loops = loops(1, MAX_WAITING);
        let behind = Arc::new(Behind::new());
        let (in_turn, on) = (Arc::clone(&behind), Arc::clone(&loops));
        let hold = holder_behind(&loops);
        let timers = delays.iter().rev().fold("done()".to_string(), |then, ms| {
            format!("setTimeout(() => {{ {then}; tool(); }}, {ms})")
        });
        let settled = if grace {
            "waitUntil(settled)"
        } else {
            "await settled"
        };
        let body = format!(
            "let done; const settled = new Promise(r => {{ done = r; }}); \
             {timers}; tool(); {settled}; return 1;"
        );
        let last = delays.len() as u32;
        let start = if grace { late_background } else { late_run };
        let run = start(
            &loops,
            warm,
            &body,
            Box::new(move |nth, msg, _| match (nth, msg) {
                (1, Outbound::BridgeCall { .. }) => hold(),
                // The last timer is set, and long due: it goes first.
                (nth, Outbound::BridgeCall { .. }) if nth == last => in_turn.queue(&on),
                _ => {}
            }),
        );
        let over = delays.iter().sum::<u32>() > CAP.as_millis() as u32;
        match (over, grace) {
            (false, false) => drop(run.expect_delivered()),
            (false, true) => run.expect_background_done(),
            (true, false) => run.expect_wall_timeout(&behind),
            (true, true) => behind.check(run.expect_background_cut()),
        }
        // The start turn's call and one per timer, but the last over the limit.
        for _ in 0..delays.len() + usize::from(!over) {
            run.call_id();
        }
        run.expect_no_more_calls();
    }

    #[test]
    fn a_nested_timer_of_a_late_turn_past_the_limit_ends_the_run() {
        nested_timers(false, false, &[500, 800]);
    }

    #[test]
    fn a_warm_nested_timer_of_a_late_turn_past_the_limit_ends_the_run() {
        nested_timers(true, false, &[500, 800]);
    }

    #[test]
    fn a_nested_timer_of_a_late_turn_below_the_limit_fires() {
        nested_timers(false, false, &[300, 200]);
    }

    #[test]
    fn a_warm_nested_timer_of_a_late_turn_below_the_limit_fires() {
        nested_timers(true, false, &[300, 200]);
    }

    #[test]
    fn a_nested_timer_past_the_limit_ends_late_background_work() {
        nested_timers(false, true, &[500, 800]);
    }

    #[test]
    fn a_warm_nested_timer_past_the_limit_ends_late_background_work() {
        nested_timers(true, true, &[500, 800]);
    }

    #[test]
    fn a_nested_timer_below_the_limit_fires_in_late_background_work() {
        nested_timers(false, true, &[300, 200]);
    }

    #[test]
    fn a_warm_nested_timer_below_the_limit_fires_in_late_background_work() {
        nested_timers(true, true, &[300, 200]);
    }

    #[test]
    fn a_chain_of_timers_past_the_limit_ends_the_run_at_the_last_one() {
        nested_timers(false, false, &[300, 300, 300, 300]);
    }

    #[test]
    fn a_warm_chain_of_timers_past_the_limit_ends_the_run_at_the_last_one() {
        nested_timers(true, false, &[300, 300, 300, 300]);
    }

    /// Another call of the instance moves the clock on before the late timer
    /// fires; the timer that one sets is due in its own turn.
    fn a_nested_timer_behind_a_moved_clock() -> Attempt {
        let loops = loops(1, MAX_WAITING);
        let handle = spawn_warm(
            &loops,
            "export async function t() { const from = Date.now(); let done; \
             const settled = new Promise(r => { done = r; }); \
             setTimeout(() => { const moved = Date.now() - from; \
             setTimeout(() => done(moved), 20); tool(); }, 300); tool(); return await settled; } \
             export async function other() { await tool(); return 1; }"
                .to_string(),
            0,
        );
        let mut l = limits(5_000);
        l.wall_time_ms = CAP.as_millis() as u32;
        let (other_link, other_host) = crate::link::channel_link();
        let (other, other_done) =
            warm_call(&handle, 2, "other", Vec::new(), &other_link, limits(5_000));
        let other_call = warm_call_id(&other_host);
        let hold = holder_behind(&loops);
        let events = handle.sender();
        let calls = AtomicU32::new(0);
        let (out, _host) = crossbeam_channel::unbounded();
        let link: Arc<dyn HostLink> = Arc::new(TurnLink(
            move |msg: &Outbound| {
                if !matches!(msg, Outbound::BridgeCall { .. }) {
                    return;
                }
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    hold();
                    let answer = RunEvent::Host(number(other_call));
                    events.send(RoutedEvent::new(other, answer)).ok();
                } else {
                    // The nested timer comes due in this turn.
                    std::thread::sleep(Duration::from_millis(40));
                }
            },
            out,
        ));
        let (_, done) = warm_call(&handle, 1, "t", Vec::new(), &link, l);
        let ended = done.recv_timeout(WAIT).expect("the call ends");
        let other_ended = other_done.recv_timeout(WAIT).expect("the other call ends");
        stop_with(&loops, handle);
        assert!(other_ended.0.result.is_ok());
        let moved = warm_value(&ended);
        let wall = ended.0.result.as_ref().unwrap().wall_time_ms;
        assert!(wall >= 319.0, "wall {wall} ms");
        again_if(
            moved <= CORE_WAIT.as_secs_f64() * 1e3,
            "the timer fired before the clock moved",
        )
    }

    #[test]
    fn a_nested_timer_fires_behind_a_clock_another_call_moved() {
        until_in_order(a_nested_timer_behind_a_moved_clock);
    }

    /// Sending the Result takes longer than the background work may.
    fn a_slow_result(warm: bool, answered: bool) {
        let loops = loops(1, MAX_WAITING);
        let (sent_tx, sent) = crossbeam_channel::bounded(1);
        let run = late_background(
            &loops,
            warm,
            "waitUntil(tool()); return 1;",
            Box::new(move |_, msg, send| match msg {
                Outbound::BridgeCall { call_id, .. } if answered => send(number(*call_id)),
                Outbound::Result { .. } => {
                    std::thread::sleep(CORE_WAIT);
                    sent_tx.send(Instant::now()).ok();
                }
                _ => {}
            }),
        );
        if answered {
            let (bg, _) = run.background();
            assert_eq!(bg.status, GraceStatus::Settled, "{bg:?}");
            assert!(bg.wall_time_ms < CAP.as_secs_f64() * 1e3, "{bg:?}");
        } else {
            let ended = run.expect_background_cut();
            let sent = sent.recv_timeout(WAIT).expect("a Result went out");
            assert!(ended - sent >= CAP, "cut {:?} after the send", ended - sent);
        }
    }

    #[test]
    fn a_slow_send_of_the_result_takes_nothing_from_the_background_work() {
        a_slow_result(false, true);
    }

    #[test]
    fn a_warm_slow_send_of_the_result_takes_nothing_from_the_background_work() {
        a_slow_result(true, true);
    }

    #[test]
    fn work_pending_after_a_slow_send_ends_after_its_own_limit() {
        a_slow_result(false, false);
    }

    #[test]
    fn warm_work_pending_after_a_slow_send_ends_after_its_own_limit() {
        a_slow_result(true, false);
    }

    /// Both aborts and a lost connection.
    const ENDS: [fn() -> Inbound; 3] = [
        || Inbound::Terminate {
            mode: TerminateMode::Soft,
        },
        || Inbound::Terminate {
            mode: TerminateMode::Hard,
        },
        || Inbound::ConnectionLost { detail: None },
    ];

    /// The run ended with the end's own error, its long wait for a core
    /// uncounted.
    fn expect_ended_by_the_end(ended: Result<Output, FailureOutput>, end: &Inbound, cap: Duration) {
        let failure = ended.expect_err("the run was ended");
        assert!(
            match &failure.error {
                RunError::Aborted => matches!(end, Inbound::Terminate { .. }),
                RunError::Internal(_) => matches!(end, Inbound::ConnectionLost { .. }),
                _ => false,
            },
            "{:?}",
            failure.error
        );
        let (wall, cap) = (failure.wall_time_ms, cap.as_secs_f64() * 1e3);
        assert!(wall < cap, "wall {wall} ms");
        assert!(failure.duration_ms - wall > cap, "wall {wall} ms");
    }

    #[derive(Clone, Copy, PartialEq)]
    enum When {
        Before,
        During,
        /// During it, behind the answer to its call.
        Answered,
        After,
    }

    /// The host ends the run around its late turn, really past the limit;
    /// a call from before the core wait is still open.
    fn an_end_around_a_late_turn(warm: bool, when: When) {
        for end in ENDS {
            let loops = loops(1, MAX_WAITING);
            let behind = Arc::new(Behind::new());
            let (in_turn, on) = (Arc::clone(&behind), Arc::clone(&loops));
            // The hard kill runs synchronously inside the turn, including its stderr write.
            let hard = matches!(
                end(),
                Inbound::Terminate {
                    mode: TerminateMode::Hard
                }
            );
            let scale = if hard && matches!(when, When::During | When::Answered) {
                3
            } else {
                1
            };
            let cap = CAP * scale;
            let mut l = limits(5_000);
            l.wall_time_ms = cap.as_millis() as u32;
            let run = start_run(
                &loops,
                warm,
                l,
                "tool(); await tool(); await tool('late'); return 1;",
                Box::new(move |nth, msg, send| {
                    if nth != 3 {
                        return;
                    }
                    if let Outbound::BridgeCall { call_id, .. } = msg {
                        if when == When::Answered {
                            send(number(*call_id));
                        }
                        if matches!(when, When::During | When::Answered) {
                            send(end());
                        }
                        in_turn.queue(&on);
                    }
                }),
            );
            run.call_id();
            let call = run.call_id();
            let held = hold_core(&loops);
            (run.send)(number(call));
            std::thread::sleep(CORE_WAIT * scale);
            if when == When::Before {
                (run.send)(end());
                // Answered without a core.
                expect_ended_by_the_end((run.end)().0, &end(), cap);
                free_core(held);
                run.expect_no_more_calls();
                continue;
            }
            free_core(held);
            if when == When::After {
                // The short run had the core, so the late turn is over.
                let short = behind.1.recv_timeout(WAIT).expect("a short run");
                ok(short.recv_timeout(WAIT).expect("the short run ends"));
                (run.send)(end());
                expect_ended_by_the_end((run.end)().0, &end(), cap);
                continue;
            }
            let (result, at) = (run.end)();
            expect_ended_by_the_end(result, &end(), cap);
            behind.check(at);
        }
    }

    #[test]
    fn an_end_before_a_late_turn_keeps_its_own_error() {
        an_end_around_a_late_turn(false, When::Before);
    }

    #[test]
    fn a_warm_end_before_a_late_turn_keeps_its_own_error() {
        an_end_around_a_late_turn(true, When::Before);
    }

    #[test]
    fn an_end_in_a_late_turn_keeps_its_own_error() {
        an_end_around_a_late_turn(false, When::During);
    }

    #[test]
    fn a_warm_end_in_a_late_turn_keeps_its_own_error() {
        an_end_around_a_late_turn(true, When::During);
    }

    #[test]
    fn an_end_behind_an_answer_in_a_late_turn_keeps_its_own_error() {
        an_end_around_a_late_turn(false, When::Answered);
    }

    #[test]
    fn a_warm_end_behind_an_answer_in_a_late_turn_keeps_its_own_error() {
        an_end_around_a_late_turn(true, When::Answered);
    }

    #[test]
    fn an_end_after_a_late_turn_keeps_its_own_error() {
        an_end_around_a_late_turn(false, When::After);
    }

    #[test]
    fn a_warm_end_after_a_late_turn_keeps_its_own_error() {
        an_end_around_a_late_turn(true, When::After);
    }

    /// After its late turn the run waits past its limit for the host, then
    /// the host ends it.
    fn an_end_after_a_real_wait_past_the_limit(warm: bool) {
        for end in ENDS {
            let loops = loops(1, MAX_WAITING);
            let run = late_run(
                &loops,
                warm,
                "await tool(); await tool(); return 1;",
                Box::new(|_, _, _| {}),
            );
            run.answer_late(&loops, run.call_id());
            run.call_id();
            let held = hold_core(&loops);
            std::thread::sleep(CORE_WAIT);
            (run.send)(end());
            let behind = Behind::new();
            behind.queue(&loops);
            free_core(held);
            run.expect_wall_timeout(&behind);
        }
    }

    #[test]
    fn an_end_after_a_real_wait_past_the_limit_is_the_wall_timeout() {
        an_end_after_a_real_wait_past_the_limit(false);
    }

    #[test]
    fn a_warm_end_after_a_real_wait_past_the_limit_is_the_wall_timeout() {
        an_end_after_a_real_wait_past_the_limit(true);
    }

    /// The late turn is aborted, but itself computes past the limit.
    fn an_abort_in_a_late_turn_over_the_limit(warm: bool) {
        let loops = loops(1, MAX_WAITING);
        let behind = Arc::new(Behind::new());
        let (in_turn, on) = (Arc::clone(&behind), Arc::clone(&loops));
        let run = late_run(
            &loops,
            warm,
            "await tool(); await tool(); return 1;",
            Box::new(move |nth, msg, send| {
                if nth == 2 && matches!(msg, Outbound::BridgeCall { .. }) {
                    send(ENDS[0]());
                    in_turn.queue(&on);
                    std::thread::sleep(CORE_WAIT);
                }
            }),
        );
        run.answer_late(&loops, run.call_id());
        run.expect_wall_timeout(&behind);
    }

    #[test]
    fn an_abort_in_a_late_turn_over_the_limit_is_the_wall_timeout() {
        an_abort_in_a_late_turn_over_the_limit(false);
    }

    #[test]
    fn a_warm_abort_in_a_late_turn_over_the_limit_is_the_wall_timeout() {
        an_abort_in_a_late_turn_over_the_limit(true);
    }

    /// Nobody answers what the late turn asked for.
    fn a_late_turns_call_without_an_answer(warm: bool) {
        let started = Instant::now();
        let loops = loops(1, MAX_WAITING);
        let (asked_tx, asked) = crossbeam_channel::bounded(1);
        let run = late_run(
            &loops,
            warm,
            "await tool(); await tool(); return 1;",
            Box::new(move |nth, msg, _| {
                if nth == 2 && matches!(msg, Outbound::BridgeCall { .. }) {
                    asked_tx.send(Instant::now()).ok();
                }
            }),
        );
        let call = run.call_id();
        let held = hold_core(&loops);
        (run.send)(number(call));
        let answered = Instant::now();
        std::thread::sleep(CORE_WAIT);
        let released = Instant::now();
        free_core(held);
        let (result, ended) = (run.end)();
        let failure = result.expect_err("nobody answers");
        assert!(
            matches!(failure.error, RunError::WallTimeout),
            "{:?}",
            failure.error
        );
        let (wall, cap) = (failure.wall_time_ms, CAP.as_secs_f64() * 1e3);
        assert!(wall >= cap && wall < 2.0 * cap, "wall {wall} ms");
        assert!(failure.duration_ms - wall > cap, "wall {wall} ms");
        // All that the run may have used up before it asked.
        let asked = asked.recv_timeout(WAIT).expect("the late turn asked");
        let used = (answered - started) + (asked - released);
        assert!(
            ended - asked + used >= CAP,
            "ended {:?} after it asked",
            ended - asked
        );
    }

    #[test]
    fn a_late_turns_call_without_an_answer_has_the_rest_of_the_limit() {
        a_late_turns_call_without_an_answer(false);
    }

    #[test]
    fn a_warm_late_turns_call_without_an_answer_has_the_rest_of_the_limit() {
        a_late_turns_call_without_an_answer(true);
    }

    /// Asked for before the core wait and answered inside it, in time.
    fn an_answer_in_time_during_the_core_wait(warm: bool) -> Attempt {
        let loops = loops(1, MAX_WAITING);
        let submitted = Instant::now();
        let run = late_run(
            &loops,
            warm,
            "const x = tool(), y = tool(); await y; return await x;",
            Box::new(|_, _, _| {}),
        );
        let (x, y) = (run.call_id(), run.call_id());
        let held = hold_core(&loops);
        (run.send)(number(y));
        std::thread::sleep(CAP / 2);
        (run.send)(number(x));
        let used = submitted.elapsed();
        std::thread::sleep(CORE_WAIT);
        let freed = Instant::now();
        free_core(held);
        run.delivered_in_time(false, used, freed)
    }

    #[test]
    fn an_answer_in_time_during_the_core_wait_is_delivered() {
        until_in_order(|| an_answer_in_time_during_the_core_wait(false));
    }

    #[test]
    fn a_warm_answer_in_time_during_the_core_wait_is_delivered() {
        until_in_order(|| an_answer_in_time_during_the_core_wait(true));
    }

    /// Two calls of a late turn, for the result or, in `grace`, for background
    /// work: the other's answer, from inside that turn or after it, waits for
    /// the core again while `x` is answered in time.
    fn an_answer_in_time_during_a_second_core_wait(
        warm: bool,
        in_turn: bool,
        grace: bool,
    ) -> Attempt {
        let loops = loops(1, MAX_WAITING);
        let on = Arc::clone(&loops);
        let (release, released) = crossbeam_channel::bounded::<()>(0);
        let (held_tx, held) = crossbeam_channel::bounded(1);
        let (done_tx, done) = crossbeam_channel::bounded(1);
        let host: InTurn = Box::new(move |nth, msg, send| {
            if let (3, Outbound::BridgeCall { call_id, .. }) = (nth, msg) {
                // In line for the core before the run's next turn.
                let (held, released) = (held_tx.clone(), released.clone());
                let holder = submit_holder(&on, move || {
                    held.send(()).ok();
                    released.recv().ok();
                });
                done_tx.send(holder).ok();
                if in_turn {
                    send(number(*call_id));
                }
            }
        });
        let submitted = Instant::now();
        let run = if grace {
            let work = "const x = tool(), other = tool(); await other; await x;";
            let body = format!("await tool(); waitUntil((async () => {{ {work} }})()); return 1;");
            late_background(&loops, warm, &body, host)
        } else {
            let body =
                "await tool(); const x = tool(), other = tool(); await other; return await x;";
            late_run(&loops, warm, body, host)
        };
        let call = run.call_id();
        let first = hold_core(&loops);
        if grace {
            // More than the background work has left when `x` comes.
            std::thread::sleep(CAP * 3 / 5);
        }
        (run.send)(number(call));
        let before = if grace {
            Duration::ZERO
        } else {
            submitted.elapsed()
        };
        std::thread::sleep(CORE_WAIT);
        let late = Instant::now();
        free_core(first);
        let (x, other) = (run.call_id(), run.call_id());
        // The late turn is over.
        held.recv_timeout(WAIT).expect("the holder has the core");
        if !in_turn {
            (run.send)(number(other));
        }
        std::thread::sleep(CAP / 2);
        (run.send)(number(x));
        let used = before + late.elapsed();
        std::thread::sleep(CORE_WAIT);
        let freed = Instant::now();
        free_core((release, done.recv_timeout(WAIT).expect("the holder")));
        run.delivered_in_time(grace, used, freed)
    }

    #[test]
    fn an_answer_in_time_during_a_second_core_wait_from_the_late_turn_is_delivered() {
        until_in_order(|| an_answer_in_time_during_a_second_core_wait(false, true, false));
    }

    #[test]
    fn a_warm_answer_in_time_during_a_second_core_wait_from_the_late_turn_is_delivered() {
        until_in_order(|| an_answer_in_time_during_a_second_core_wait(true, true, false));
    }

    #[test]
    fn an_answer_in_time_during_a_second_core_wait_after_the_late_turn_is_delivered() {
        until_in_order(|| an_answer_in_time_during_a_second_core_wait(false, false, false));
    }

    #[test]
    fn a_warm_answer_in_time_during_a_second_core_wait_after_the_late_turn_is_delivered() {
        until_in_order(|| an_answer_in_time_during_a_second_core_wait(true, false, false));
    }

    #[test]
    fn background_work_answered_in_time_during_a_second_core_wait_is_delivered() {
        for in_turn in [true, false] {
            until_in_order(|| an_answer_in_time_during_a_second_core_wait(false, in_turn, true));
        }
    }

    #[test]
    fn warm_background_work_answered_in_time_during_a_second_core_wait_is_delivered() {
        for in_turn in [true, false] {
            until_in_order(|| an_answer_in_time_during_a_second_core_wait(true, in_turn, true));
        }
    }

    /// What a late turn asks for, there 500 ms later.
    #[derive(Clone, Copy, PartialEq)]
    enum X {
        Answer,
        Timer,
        Chunk,
    }

    /// `b` comes in time during the first core wait, `z` once the run waits
    /// for it, and `x` in time during a second core wait: a wait of its own
    /// in between takes nothing from what the late turn asked for.
    fn a_wait_between_two_core_waits(warm: bool, x: X) -> Attempt {
        let loops = loops(1, MAX_WAITING);
        let on = Arc::clone(&loops);
        let (release, released) = crossbeam_channel::bounded::<()>(0);
        let (asked_tx, asked) = crossbeam_channel::bounded(1);
        let (held_tx, held) = crossbeam_channel::bounded(1);
        let (late, then) = match x {
            X::Answer => ("const x = tool()", "tool(); await z; await x"),
            X::Timer => (
                "const x = new Promise(r => setTimeout(r, 500)); tool()",
                "tool(); await z; await x",
            ),
            X::Chunk => (
                "const x = tool()",
                "const res = await x; tool(); await z; await res.text()",
            ),
        };
        let response = streamed_response();
        let submitted = Instant::now();
        let run = late_run(
            &loops,
            warm,
            &format!(
                "const b = tool(), y = tool(); await y; {late}; const z = tool(); await b; \
                 {then}; return 1;"
            ),
            Box::new(move |nth, msg, send| match (nth, msg) {
                (3, Outbound::BridgeCall { call_id, .. }) => {
                    asked_tx.send(Instant::now()).ok();
                    if x == X::Chunk {
                        send(Inbound::BridgeResponse {
                            call_id: *call_id,
                            result: Ok(Some(response.clone())),
                        });
                    }
                }
                (5, Outbound::BridgeCall { .. }) => {
                    // Gets the core once this turn is over.
                    let (in_turn, released) = (held_tx.clone(), released.clone());
                    submit_holder(&on, move || {
                        in_turn.send(()).ok();
                        released.recv().ok();
                    });
                }
                _ => {}
            }),
        );
        let (b, y) = (run.call_id(), run.call_id());
        let called = Instant::now();
        let holder = hold_core(&loops);
        (run.send)(number(y));
        let y_sent = Instant::now();
        sleep_until(submitted + Duration::from_millis(850));
        (run.send)(number(b));
        let b_sent = Instant::now();
        sleep_until(submitted + CORE_WAIT);
        let freed = Instant::now();
        free_core(holder);
        let second_wait = held.recv_timeout(WAIT);
        let mut own = (b_sent - submitted) + freed.elapsed();
        let mut x_at = Duration::ZERO;
        let mut apart = Duration::MAX;
        if second_wait.is_ok() {
            let (x_call, z) = (run.call_id(), run.call_id());
            (run.send)(number(z));
            let z_sent = Instant::now();
            own = (b_sent - submitted) + (z_sent - freed);
            let there =
                asked.recv_timeout(WAIT).expect("the late turn asked") + Duration::from_millis(500);
            sleep_until(there);
            match x {
                X::Answer => (run.send)(number(x_call)),
                X::Timer => {}
                X::Chunk => {
                    (run.send)(chunk(3));
                    (run.send)(BODY_END);
                }
            }
            x_at = (y_sent - submitted) + (freed.elapsed());
            apart = there.saturating_duration_since(z_sent);
        }
        let freed = Instant::now();
        drop(release);
        let (result, ended) = (run.end)();
        match result {
            Ok(out) => assert!(out.wall_time_ms < CAP.as_secs_f64() * 1e3),
            Err(failure) => {
                assert!(
                    own + (ended - freed) >= CAP || x_at >= CAP,
                    "{:?} at a wall of {} ms, but it used {own:?} at most and x came at {x_at:?}",
                    failure.error,
                    failure.wall_time_ms
                );
                return Err("the machine used up the limit".to_string());
            }
        }
        again_if(
            apart + (b_sent - called) < CAP,
            "x came before the limit without a second core wait",
        )
    }

    #[test]
    fn an_answer_in_time_after_a_wait_between_two_core_waits_is_delivered() {
        until_in_order(|| a_wait_between_two_core_waits(false, X::Answer));
    }

    #[test]
    fn a_warm_answer_in_time_after_a_wait_between_two_core_waits_is_delivered() {
        until_in_order(|| a_wait_between_two_core_waits(true, X::Answer));
    }

    #[test]
    fn a_timer_in_time_after_a_wait_between_two_core_waits_fires() {
        until_in_order(|| a_wait_between_two_core_waits(false, X::Timer));
    }

    #[test]
    fn a_warm_timer_in_time_after_a_wait_between_two_core_waits_fires() {
        until_in_order(|| a_wait_between_two_core_waits(true, X::Timer));
    }

    #[test]
    fn a_chunk_in_time_after_a_wait_between_two_core_waits_is_delivered() {
        until_in_order(|| a_wait_between_two_core_waits(false, X::Chunk));
    }

    #[test]
    fn a_warm_chunk_in_time_after_a_wait_between_two_core_waits_is_delivered() {
        until_in_order(|| a_wait_between_two_core_waits(true, X::Chunk));
    }

    /// `b` takes most of the limit during the first core wait. The late turn
    /// asks for `z`, which comes `z_ms` later; `waits` says why the run stands
    /// still until then.
    fn a_wait_that_began_late(warm: bool, waits: Waits, cap: u32, b_ms: u64, z_ms: u64) -> Attempt {
        let loops = loops(1, MAX_WAITING);
        let on = Arc::clone(&loops);
        let (release, released) = crossbeam_channel::bounded::<()>(0);
        let (held_tx, held) = crossbeam_channel::bounded(1);
        let (mark_tx, mark) = crossbeam_channel::bounded(1);
        let hold = move || {
            held_tx.send(()).ok();
            released.recv().ok();
        };
        let late_hold = hold.clone();
        let mut l = limits(5_000);
        l.wall_time_ms = cap;
        let cap = Duration::from_millis(u64::from(cap));
        let submitted = Instant::now();
        let run = start_run(
            &loops,
            warm,
            l,
            "const b = tool(), y = tool(); await y; const z = tool(); await b; tool(); \
             await z; return 1;",
            Box::new(move |nth, msg, _| {
                if !matches!(msg, Outbound::BridgeCall { .. }) {
                    return;
                }
                if nth == 4 {
                    mark_tx.send(Instant::now()).ok();
                    if waits == Waits::BehindAnother {
                        submit_holder(&on, late_hold.clone());
                    }
                }
            }),
        );
        let (b, y) = (run.call_id(), run.call_id());
        let called = Instant::now();
        let holder = hold_core(&loops);
        (run.send)(number(y));
        if waits == Waits::ForTheCore {
            // In line between `y` and `b`.
            submit_holder(&loops, hold);
        }
        sleep_until(called + Duration::from_millis(b_ms));
        (run.send)(number(b));
        let b_sent = Instant::now();
        sleep_until(submitted + CORE_WAIT);
        let freed = Instant::now();
        free_core(holder);
        let from = match waits {
            Waits::Itself => mark.recv_timeout(WAIT).ok(),
            _ => held.recv_timeout(WAIT).ok().map(|()| Instant::now()),
        };
        let (mut own, mut waited) = ((b_sent - submitted) + freed.elapsed(), Duration::ZERO);
        if let Some(from) = from {
            let z = run.call_id();
            own = (b_sent - submitted) + (from - freed);
            sleep_until(from + Duration::from_millis(z_ms));
            waited = from.elapsed();
            (run.send)(number(z));
        }
        let freed = Instant::now();
        drop(release);
        let (result, ended) = (run.end)();
        if waits != Waits::ForTheCore {
            if from.is_none() || (b_sent - called) + waited < cap {
                return Err("the run did not get to wait for z".to_string());
            }
            let failure = result.expect_err("the run waited past its limit");
            assert!(matches!(failure.error, RunError::WallTimeout));
            return Ok(());
        }
        match result {
            Ok(out) => assert!(
                out.wall_time_ms < cap.as_secs_f64() * 1e3,
                "wall {} ms",
                out.wall_time_ms
            ),
            Err(failure) => {
                assert!(
                    own + (ended - freed) >= cap,
                    "{:?}, but it used {own:?} at most",
                    failure.error
                );
                return Err("the machine used up the limit".to_string());
            }
        }
        again_if((b_sent - called) + waited < cap, "z came too early")
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Waits {
        /// With the core free.
        Itself,
        /// Its next answer is there, another run has the core.
        ForTheCore,
        /// Nothing is there for it, and another run has the core.
        BehindAnother,
    }

    /// The run could go on, `b` is there, but no core is free: that time does
    /// not count toward its limit.
    #[test]
    fn a_run_that_could_go_on_does_not_count_the_time_without_a_free_core() {
        until_in_order(|| a_wait_that_began_late(false, Waits::ForTheCore, 1_000, 850, 250));
    }

    #[test]
    fn a_warm_run_that_could_go_on_does_not_count_the_time_without_a_free_core() {
        until_in_order(|| a_wait_that_began_late(true, Waits::ForTheCore, 1_000, 850, 250));
    }

    /// Nothing is there for the run and the core is free: that time counts,
    /// also when the wait could only begin late.
    #[test]
    fn a_wait_of_its_own_that_began_late_counts() {
        until_in_order(|| a_wait_that_began_late(false, Waits::Itself, 1_000, 850, 250));
    }

    #[test]
    fn a_warm_wait_of_its_own_that_began_late_counts() {
        until_in_order(|| a_wait_that_began_late(true, Waits::Itself, 1_000, 850, 250));
    }

    /// Known present behavior, not a promise: with nothing there for the run,
    /// the time counts also while another run has the core.
    #[test]
    fn known_a_late_wait_behind_another_run_counts() {
        until_in_order(|| a_wait_that_began_late(false, Waits::BehindAnother, 1_000, 850, 250));
    }

    #[test]
    fn known_a_warm_late_wait_behind_another_run_counts() {
        until_in_order(|| a_wait_that_began_late(true, Waits::BehindAnother, 1_000, 850, 250));
    }

    /// `b` is asked for at the start and comes after 900 ms; `x` is asked for
    /// in the turn after `y`, comes at once, and its turn takes 150 ms. When
    /// the core is `busy` until both are there, `b` goes first and `x`'s turn
    /// ends at the limit; with a free core `x` goes first and the run finishes.
    fn a_turn_behind_an_older_answer(warm: bool, busy: bool) -> Attempt {
        let loops = loops(1, MAX_WAITING);
        let (mark_tx, mark) = crossbeam_channel::bounded(1);
        let submitted = Instant::now();
        let run = late_run(
            &loops,
            warm,
            "const b = tool(), y = tool(); await y; \
             const x = tool().then(() => tool()); await b; await x; return 1;",
            Box::new(move |nth, msg, send| {
                let Outbound::BridgeCall { call_id, .. } = msg else {
                    return;
                };
                if nth == 4 {
                    mark_tx.send(()).ok();
                    std::thread::sleep(Duration::from_millis(150));
                }
                if nth > 2 {
                    send(number(*call_id));
                }
            }),
        );
        let (b, y) = (run.call_id(), run.call_id());
        let called = Instant::now();
        let holder = busy.then(|| hold_core(&loops));
        (run.send)(number(y));
        let y_sent = Instant::now();
        sleep_until(called + Duration::from_millis(900));
        (run.send)(number(b));
        let b_sent = Instant::now();
        if !busy {
            let (result, ended) = (run.end)();
            let failure = match result {
                Ok(out) => {
                    let cap = CAP.as_secs_f64() * 1e3;
                    assert!(out.wall_time_ms < cap, "wall {} ms", out.wall_time_ms);
                    return Ok(());
                }
                Err(failure) => failure,
            };
            assert!(
                matches!(failure.error, RunError::WallTimeout) && ended - submitted >= CAP,
                "{:?} after {:?}",
                failure.error,
                ended - submitted
            );
            return Err("the machine used up the limit".to_string());
        }
        sleep_until(submitted + CORE_WAIT);
        let freed = Instant::now();
        free_core(holder.expect("a holder"));
        let (result, ended) = (run.end)();
        let failure = result.expect_err("b's wait and x's turn are over the limit");
        assert!(
            matches!(failure.error, RunError::WallTimeout),
            "{:?}",
            failure.error
        );
        if mark.try_recv().is_err() {
            assert!(
                (b_sent - submitted) + (ended - freed) >= CAP,
                "it ended before x's turn, under its limit"
            );
            return Err("the limit was used up before x's turn".to_string());
        }
        again_if(
            (y_sent - submitted) + (ended - freed) >= CAP,
            "the turns alone may have used up the limit",
        )
    }

    /// Known present behavior, not a promise: turns keep the order they really
    /// had, so a wait for a core can decide which turn reaches the limit.
    #[test]
    fn known_a_turn_behind_an_older_answer_ends_at_the_limit() {
        for busy in [false, true] {
            until_in_order(|| a_turn_behind_an_older_answer(false, busy));
        }
    }

    #[test]
    fn known_a_warm_turn_behind_an_older_answer_ends_at_the_limit() {
        for busy in [false, true] {
            until_in_order(|| a_turn_behind_an_older_answer(true, busy));
        }
    }

    /// The run's source closes without a word while its answer waits for the
    /// core, past the limit.
    #[test]
    fn a_closed_source_behind_a_core_wait_counts_like_an_end() {
        for old in [false, true] {
            let loops = loops(1, MAX_WAITING);
            let mut l = limits(5_000);
            l.wall_time_ms = CAP.as_millis() as u32;
            let code = format!(
                "{} await myTool(); await new Promise(() => {{}});",
                if old { "myTool();" } else { "" }
            );
            let (done, host) = submit_io(&loops, &code, l);
            if old {
                call_id(&host);
            }
            let call = call_id(&host);
            let held = hold_core(&loops);
            host.send(number(call));
            std::thread::sleep(CORE_WAIT);
            drop(host);
            free_core(held);
            let (result, _, _) = done.recv_timeout(WAIT).expect("the run ends");
            loops.stop_idle();
            let failure = result.expect_err("nothing can wake the run");
            assert!(
                matches!(failure.error, RunError::Internal(_)),
                "{:?}",
                failure.error
            );
            let (wall, cap) = (failure.wall_time_ms, CAP.as_secs_f64() * 1e3);
            assert!(wall < cap, "wall {wall} ms");
        }
    }

    #[test]
    fn only_an_ended_run_has_its_first_messages_arrival_worked_out() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let events = WarmEvents::new(rx);
        let end = || {
            RunEvent::Host(Inbound::Terminate {
                mode: TerminateMode::Soft,
            })
        };
        for token in 1..=4 {
            for call in [token as u32, 10] {
                tx.send(RoutedEvent::new(token, RunEvent::Host(number(call))))
                    .expect("send");
            }
        }
        // Run 2 ends too, but is not accepted.
        for token in [2, 3] {
            tx.send(RoutedEvent::new(token, end())).expect("send");
        }
        let asked = RefCell::new(Vec::new());
        let ended = events.take_before_end(
            |token| token == 3,
            |routed| {
                let RunEvent::Host(Inbound::BridgeResponse { call_id, .. }) = &routed.event else {
                    panic!("not a message before an end");
                };
                asked.borrow_mut().push((routed.token, *call_id));
                *call_id
            },
        );
        let got: Vec<_> = ended
            .iter()
            .map(|(token, _, _, first)| (*token, *first))
            .collect();
        assert_eq!(got, [(3, Some(3))]);
        assert_eq!(asked.into_inner(), [(3, 3)]);
    }

    fn background_after_a_core_wait(warm: bool) {
        let loops = loops(1, MAX_WAITING);
        let run = late_background(
            &loops,
            warm,
            "waitUntil((async () => { await tool(); await tool(); await tool(); })()); return 1;",
            answers_from(2),
        );
        run.answer_late(&loops, run.call_id());
        run.expect_background_done();
    }

    #[test]
    fn background_work_gets_its_answers_after_a_long_core_wait() {
        background_after_a_core_wait(false);
    }

    #[test]
    fn warm_background_work_gets_its_answers_after_a_long_core_wait() {
        background_after_a_core_wait(true);
    }

    /// The late turn that sends the result asks for background work, answered
    /// in that turn.
    fn background_of_a_late_result(warm: bool) {
        let loops = loops(1, MAX_WAITING);
        let run = late_background(
            &loops,
            warm,
            "await tool(); waitUntil((async () => { await tool(); await tool(); })()); return 1;",
            answers_from(2),
        );
        run.answer_late(&loops, run.call_id());
        let (bg, _) = run.background();
        assert_eq!(bg.status, GraceStatus::Settled, "{bg:?}");
        assert!(bg.wall_time_ms < CAP.as_secs_f64() * 1e3, "{bg:?}");
    }

    #[test]
    fn background_work_a_late_result_turn_asked_for_is_delivered() {
        background_of_a_late_result(false);
    }

    #[test]
    fn warm_background_work_a_late_result_turn_asked_for_is_delivered() {
        background_of_a_late_result(true);
    }

    /// The host drops the result's body as soon as it has it, in the late turn
    /// that sent it. Only a warm call streams a result here.
    #[test]
    fn a_warm_cancel_of_a_late_result_keeps_its_background_work() {
        let loops = loops(1, MAX_WAITING);
        let early = std::sync::Mutex::new(None);
        let run = late_background(
            &loops,
            true,
            &format!("await tool(); waitUntil(tool()); {ENDLESS_BODY}"),
            Box::new(move |nth, msg, send| match (nth, msg) {
                (2, Outbound::BridgeCall { call_id, .. }) => {
                    *early.lock().expect("one turn at a time") = Some(*call_id);
                }
                (_, Outbound::Result { .. }) => {
                    send(cancel_body());
                    let call = early.lock().expect("one turn at a time").take();
                    send(number(call.expect("the work called first")));
                }
                _ => {}
            }),
        );
        run.answer_late(&loops, run.call_id());
        let (bg, _) = run.background();
        assert_eq!(bg.status, GraceStatus::Settled, "{bg:?}");
        assert!(bg.wall_time_ms < CAP.as_secs_f64() * 1e3, "{bg:?}");
    }

    /// The host had the body since before the core wait and drops it only after
    /// the limit.
    #[test]
    fn a_warm_cancel_of_an_older_result_still_ends_late_background_work() {
        let loops = loops(1, MAX_WAITING);
        let behind = Arc::new(Behind::new());
        let (in_turn, on) = (Arc::clone(&behind), Arc::clone(&loops));
        let run = late_background(
            &loops,
            true,
            &format!(
                "waitUntil((async () => {{ await tool(); await tool(); tool(); }})()); \
                 {ENDLESS_BODY}"
            ),
            Box::new(move |nth, msg, send| {
                if let (2, Outbound::BridgeCall { call_id, .. }) = (nth, msg) {
                    send(cancel_body());
                    send(number(*call_id));
                    in_turn.queue(&on);
                }
            }),
        );
        run.answer_late(&loops, run.call_id());
        behind.check(run.expect_background_cut());
        run.call_id();
        run.expect_no_more_calls();
    }

    const ENDLESS_BODY: &str = "return new Response((async function* () { \
         yield new Uint8Array(10); await new Promise(() => {}); })());";

    fn cancel_body() -> Inbound {
        Inbound::StreamCancel {
            stream_id: 1,
            reason: String::new(),
        }
    }

    /// The host reads what a late turn sent, inside that turn; the read makes
    /// room for the step that ends the background work. Only a warm call
    /// streams a result here.
    #[test]
    fn a_warm_read_of_what_a_late_background_turn_sent_is_delivered() {
        const CHUNK: u32 = crate::types::STREAM_CHUNK_MAX_BYTES;
        const FULL: u32 = crate::types::STREAM_CREDIT_WINDOW_BYTES / CHUNK;
        let loops = loops(1, MAX_WAITING);
        let read = |chunks: u32| Inbound::StreamPull {
            stream_id: 1,
            credit: chunks * CHUNK,
        };
        let sent = AtomicU32::new(0);
        let (full_tx, full) = crossbeam_channel::bounded(1);
        let run = late_background(
            &loops,
            true,
            &format!(
                "let done; waitUntil(new Promise(r => {{ done = r; }})); \
                 return new Response((async function* () {{ \
                 for (let n = 0; n < {}; n++) yield new Uint8Array({CHUNK}); done(); }})());",
                2 * FULL
            ),
            Box::new(move |_, msg, send| {
                if matches!(msg, Outbound::StreamChunk { .. }) {
                    let nth = sent.fetch_add(1, Ordering::SeqCst) + 1;
                    if nth == FULL {
                        full_tx.send(()).ok();
                    }
                    if nth == 2 * FULL {
                        send(read(FULL));
                    }
                }
            }),
        );
        full.recv_timeout(WAIT).expect("a full window");
        let held = hold_core(&loops);
        (run.send)(read(FULL));
        std::thread::sleep(CORE_WAIT);
        free_core(held);
        run.expect_background_done();
    }

    /// An abort in a late turn of the phase cuts the work, with no wait for a
    /// core in its time.
    fn an_abort_in_a_late_background_turn(warm: bool) {
        let loops = loops(1, MAX_WAITING);
        let run = late_background(
            &loops,
            warm,
            "waitUntil(tool()); waitUntil((async () => { await tool(); await tool(); })()); \
             return 1;",
            Box::new(|nth, msg, send| {
                if nth == 3 && matches!(msg, Outbound::BridgeCall { .. }) {
                    send(ENDS[0]());
                }
            }),
        );
        run.call_id();
        run.answer_late(&loops, run.call_id());
        let (bg, _) = run.background();
        assert_eq!(bg.status, GraceStatus::Truncated, "{bg:?}");
        let cap = CAP.as_secs_f64() * 1e3;
        assert!(bg.wall_time_ms < cap, "{bg:?}");
        assert!(bg.duration_ms - bg.wall_time_ms > cap, "{bg:?}");
    }

    #[test]
    fn an_abort_in_a_late_background_turn_adds_no_wait() {
        an_abort_in_a_late_background_turn(false);
    }

    #[test]
    fn a_warm_abort_in_a_late_background_turn_adds_no_wait() {
        an_abort_in_a_late_background_turn(true);
    }

    /// The late turn itself takes the whole limit; its answer is there.
    fn a_long_late_background_turn(warm: bool) {
        let loops = loops(1, MAX_WAITING);
        let behind = Arc::new(Behind::new());
        let (in_turn, on) = (Arc::clone(&behind), Arc::clone(&loops));
        let run = late_background(
            &loops,
            warm,
            "waitUntil((async () => { await tool(); await tool(); tool(); })()); return 1;",
            Box::new(move |nth, msg, send| {
                if let (2, Outbound::BridgeCall { call_id, .. }) = (nth, msg) {
                    send(number(*call_id));
                    in_turn.queue(&on);
                    std::thread::sleep(CAP);
                }
            }),
        );
        run.answer_late(&loops, run.call_id());
        behind.check(run.expect_background_cut());
        // The late turn's call; its answer was not delivered.
        run.call_id();
        run.expect_no_more_calls();
    }

    #[test]
    fn a_late_background_turn_over_the_limit_ends_the_work_with_its_answer_waiting() {
        a_long_late_background_turn(false);
    }

    #[test]
    fn a_warm_late_background_turn_over_the_limit_ends_the_work_with_its_answer_waiting() {
        a_long_late_background_turn(true);
    }

    /// The host needs longer than the limit for a call of a late turn, while
    /// the answer to that turn's other call waits for a core.
    fn a_slow_answer_to_late_background_work(warm: bool) {
        let loops = loops(1, MAX_WAITING);
        let run = late_background(
            &loops,
            warm,
            "waitUntil((async () => { await tool(); const slow = tool(), quick = tool(); \
             await quick; tool(); await slow; tool(); })()); return 1;",
            Box::new(|_, _, _| {}),
        );
        run.answer_late(&loops, run.call_id());
        let (slow, quick) = (run.call_id(), run.call_id());
        let held = hold_core(&loops);
        (run.send)(number(quick));
        std::thread::sleep(CORE_WAIT);
        (run.send)(number(slow));
        let behind = Behind::new();
        behind.queue(&loops);
        free_core(held);
        behind.check(run.expect_background_cut());
        // The quick answer was delivered, the slow one was not.
        run.call_id();
        run.expect_no_more_calls();
    }

    #[test]
    fn a_slow_answer_still_ends_late_background_work() {
        a_slow_answer_to_late_background_work(false);
    }

    #[test]
    fn a_warm_slow_answer_still_ends_late_background_work() {
        a_slow_answer_to_late_background_work(true);
    }

    /// Waiting for the host or a timer counts, in one wait or in many.
    fn background_that_only_waits(warm: bool) {
        for wait in [
            "tool()",
            "new Promise(r => setTimeout(r, 60_000))",
            "(async () => { for (;;) await new Promise(r => setTimeout(r, 100)); })()",
        ] {
            let loops = loops(1, MAX_WAITING);
            let body = format!("waitUntil({wait}); return 1;");
            let run = late_background(&loops, warm, &body, Box::new(|_, _, _| {}));
            run.expect_background_cut();
        }
    }

    #[test]
    fn background_work_that_only_waits_still_ends() {
        background_that_only_waits(false);
    }

    #[test]
    fn warm_background_work_that_only_waits_still_ends() {
        background_that_only_waits(true);
    }
}
