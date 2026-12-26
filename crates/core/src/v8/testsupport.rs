//! Test-only helpers shared by the engine's test modules: run shorthands,
//! export decoding, and the in-memory host end of a run's link.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::link::{Addr, ClockRead, HostLink, Inbound, LinkError, Outbound};
use crate::testval::{self, TestValue as WireValue};
use crate::types;
use crate::types::{
    BridgeErrorPayload, HostGlobalDef, HostModuleNode, ImportBinding, ImportModule,
};
use crate::v8::runloop::run_module;
use crate::v8::{
    create_instance_core, execute, init_platform, FailureOutput, Limits, Loops, Output, PrefixSpec,
    RoutedEvent, RunError, RunEvent, RunIo,
};

/// The core loop of one test, stopped as the test ends. After a failure its
/// threads may stay when the core does not get free.
pub(crate) struct OwnLoop(Arc<Loops>);

impl OwnLoop {
    pub(crate) fn start(max_waiting: usize) -> Self {
        init_platform();
        OwnLoop(Loops::start(1, max_waiting).expect("start a core loop"))
    }
}

impl std::ops::Deref for OwnLoop {
    type Target = Arc<Loops>;
    fn deref(&self) -> &Arc<Loops> {
        &self.0
    }
}

impl Drop for OwnLoop {
    fn drop(&mut self) {
        self.0.stop_idle();
    }
}

/// `Err` says why the machine left an attempt without a result, so that it is
/// made again. A wrong result panics instead.
pub(crate) type Attempt = Result<(), String>;

pub(crate) fn again_if(no_result: bool, why: &str) -> Attempt {
    if no_result {
        Err(why.to_string())
    } else {
        Ok(())
    }
}

/// Makes `attempt` again, at most 20 times, until the machine kept to the
/// order or the pace the test needs. Every repeat is logged with its reason.
pub(crate) fn until_in_order(mut attempt: impl FnMut() -> Attempt) {
    let thread = std::thread::current();
    for n in 1..=20 {
        match attempt() {
            Ok(()) => return,
            Err(why) => crate::log!(
                "{}: attempt {n} of 20 gave no result: {why}",
                thread.name().unwrap_or("a test")
            ),
        }
    }
    panic!("none of 20 attempts counted: the order or the pace the test needs was never proven");
}

/// An answer that is this late fails the test, in every order. Up to then a slow
/// machine may be the reason and the attempt is made again; a lost wake-up is not.
pub(crate) const LATE: Duration = Duration::from_secs(5);

/// How a run may end in any order the machine makes of a test. Every other
/// end is wrong and fails the test, also in an attempt that does not count.
#[derive(Default)]
pub(crate) struct MayEnd {
    pub(crate) well: bool,
    /// At a wall limit of so many ms, for a run submitted then.
    pub(crate) at_wall: Option<(Instant, u64)>,
    /// Aborted, from the sending of the abort on.
    pub(crate) aborted: Option<Instant>,
}

/// When a run ended whose result was checked: a [`Wait`] takes no other.
#[derive(Clone, Copy)]
pub(crate) struct Ended(Instant);

impl MayEnd {
    pub(crate) fn check<T>(&self, result: &Result<T, FailureOutput>, at: Instant) -> Ended {
        match result {
            Ok(_) => assert!(self.well, "the run succeeded, which nothing allows"),
            Err(failure) => {
                let wall = failure.wall_time_ms;
                let right = match failure.error {
                    RunError::WallTimeout => self.at_wall.is_some_and(|(submitted, ms)| {
                        at >= submitted + Duration::from_millis(ms) && wall > ms as f64 - 20.0
                    }),
                    RunError::Aborted => self.aborted.is_some_and(|sent| at >= sent),
                    _ => false,
                };
                assert!(right, "wrong end: {:?}, wall {wall} ms", failure.error);
            }
        }
        Ended(at).soon_after(self.aborted.unwrap_or(at))
    }
}

impl Ended {
    /// The run could go on at `from`, or was aborted then.
    pub(crate) fn soon_after(self, from: Instant) -> Ended {
        let took = self.0.saturating_duration_since(from);
        assert!(took < LATE, "the run ended only {took:?} later");
        self
    }
}

/// When something else held the only core, read on that core's thread.
pub(crate) struct Held {
    pub(crate) began: Instant,
    pub(crate) ended: Instant,
}

/// A run's wait for a held core.
pub(crate) struct Wait {
    /// A moment inside the run's last turn before the wait, read on the core's
    /// thread: nothing else can take the core before that turn ends.
    pub(crate) turn: Instant,
    /// When the last message the test sent for this wait was queued.
    pub(crate) queued: Instant,
    /// When the wait began to matter: what the run waited for was there, or
    /// its wall limit could be reached at the earliest.
    pub(crate) from: Instant,
    /// When the wait was over: the core was free, or an abort answered it.
    pub(crate) to: Instant,
    /// The run's last turn cannot begin before this.
    pub(crate) resumed: Instant,
    pub(crate) ended: Ended,
}

impl Held {
    /// Whether the order is proven: the run's turn before the wait was over, the core
    /// was taken before the wait mattered and held all through it, the test's
    /// last message was queued before the core was given back, and the run ended
    /// after the wait. A run that ended while the core was held, before the wait
    /// was over, is wrong in every order, unless an abort answered it: then
    /// `wait.to` is when that was sent.
    pub(crate) fn proves(&self, wait: &Wait) -> Attempt {
        let ended = wait.ended.0;
        self.check_overlap(wait.ended, wait.to);
        again_if(wait.turn > self.began, "the run had not parked")?;
        again_if(self.began > wait.from, "the core was taken too late")?;
        again_if(wait.from > wait.to, "the wait was over too early")?;
        again_if(wait.to > self.ended, "the core was given back too early")?;
        again_if(wait.queued > self.ended, "a message was queued too late")?;
        again_if(wait.to > ended, "the run ended before the wait")
    }

    /// Checks that a run did not end between the begin of the hold and `to`, or
    /// the end of the hold when that came first.
    pub(crate) fn check_overlap(&self, ended: Ended, to: Instant) {
        assert!(
            ended.0 <= self.began || ended.0 >= to.min(self.ended),
            "the run ended while another held the only core"
        );
    }

    /// Checks that a run had counted no more than `right` as its last turn
    /// began, which followed `wait`. Without a proven order, no result.
    pub(crate) fn check_counted(&self, times: &Times, wait: &Wait, right: Duration) -> Attempt {
        // Right in every order: a turn that was open as the wait began counts to
        // its end.
        let open = times.open_until(wait.from);
        let right = right.max(open.saturating_duration_since(times.start));
        let (counted, right) = (times.counted_ms(), right.as_secs_f64() * 1e3);
        assert!(
            counted < right + 20.0,
            "counted {counted} ms before its last turn, but {right} ms were its own"
        );
        self.proves(wait)?;
        times.check_last_turn(wait);
        again_if(ms_between(wait.from, wait.to) < 490.0, "the wait was short")?;
        times.check_slow_turns()?;
        wait.check_prompt()
    }

    /// Checks that a run counted nothing from `wait.from` until its last turn.
    pub(crate) fn check_uncounted(&self, times: &Times, wait: &Wait) -> Attempt {
        let right = wait.from.saturating_duration_since(times.start);
        self.check_counted(times, wait, right)
    }

    /// Checks that a run ended at its wall limit, which passed during `wait`.
    pub(crate) fn check_at_wall(&self, times: &Times, wait: &Wait) -> Attempt {
        self.proves(wait)?;
        times.check_last_turn(wait);
        times.check_limit();
        let over = times.parked_ms > times.limit_ms;
        again_if(over, "its turns took all of the limit")?;
        times.check_slow_turns()?;
        wait.check_prompt()
    }
}

impl Wait {
    /// No result when the run ended only 200 ms after it could go on, or after
    /// its abort was sent. A delay that is always there must show.
    pub(crate) fn check_prompt(&self) -> Attempt {
        let took = ms_between(self.resumed, self.ended.0);
        again_if(took >= 200.0, "the answer took long")
    }
}

/// The wall time a run reported, and the program's own readings behind it.
pub(crate) struct Times {
    pub(crate) start: Instant,
    pub(crate) first_end: Instant,
    /// When each turn after the first one began.
    turns: Vec<Instant>,
    /// When each timer was due, in the order they were set.
    timers: Vec<Instant>,
    /// When each turn that parked the run was over.
    parked: Vec<Instant>,
    /// A moment right after the program read the end of its wall time.
    pub(crate) end: Instant,
    /// What the last turn added to the wall time.
    last_ms: f64,
    /// What its first turn added.
    pub(crate) first_ms: f64,
    /// What it had counted as it parked for the last time.
    pub(crate) parked_ms: f64,
    /// How much longer than that they took: a pause after a turn was billed.
    unbilled_ms: f64,
    wall_ms: f64,
    limit_ms: f64,
}

impl Times {
    fn last_turn(&self) -> Instant {
        self.turns.last().copied().unwrap_or(self.start)
    }

    fn check_last_turn(&self, wait: &Wait) {
        assert!(
            self.last_turn() >= wait.resumed,
            "the last turn began during the wait"
        );
        assert!(self.end <= wait.ended.0, "the wall was read after the end");
    }

    /// How long the last turn took, billed or not.
    pub(crate) fn last_turn_took(&self) -> Duration {
        self.end - self.last_turn()
    }

    /// Checks that a run that waited until its wall limit had counted just that. A
    /// turn before that wait that passed the limit counts to its end.
    pub(crate) fn check_limit(&self) {
        let counted = self.counted_ms();
        assert!(
            (counted - self.limit_ms.max(self.parked_ms)).abs() < 20.0,
            "ended after {counted} ms of its wall limit"
        );
    }

    /// Checks that it reported at least `least` ms, less what passed in its turns
    /// after they were billed: its timers were due that much earlier for it.
    pub(crate) fn check_wall_least(&self, least: f64) {
        assert!(
            self.wall_ms + self.unbilled_ms >= least,
            "wall {} ms",
            self.wall_ms
        );
    }

    /// Checks that no wait was left out: the run had counted `right` as its last
    /// turn began, less a pause between billing a turn and leaving it.
    pub(crate) fn check_counted_least(&self, right: Duration) {
        let (counted, right) = (self.counted_ms(), right.as_secs_f64() * 1e3);
        assert!(
            counted + self.unbilled_ms + 20.0 > right,
            "counted only {counted} ms before its last turn, but {right} ms were its own"
        );
    }

    /// No result when the first or the last turn took 20 ms: they have little
    /// to do. The checks before leave a slow machine that time, but a
    /// delay that is always there must show.
    pub(crate) fn check_slow_turns(&self) -> Attempt {
        let took = ms_between(self.start, self.first_end);
        again_if(took >= 20.0, "the run's first turn was slow")?;
        let last = self.last_turn_took() >= Duration::from_millis(20);
        again_if(last || self.last_ms >= 20.0, "the run's last turn was slow")
    }

    /// The first turn that began after `at`.
    pub(crate) fn turn_after(&self, at: Instant) -> Instant {
        let turn = self.turns.iter().find(|turn| **turn >= at);
        *turn.expect("a turn after the wait")
    }

    /// When the first turn that began after `at` parked the run again, if it did.
    pub(crate) fn turn_end(&self, at: Instant) -> Option<Instant> {
        let turn = self.turns.iter().position(|turn| *turn >= at)?;
        // A one-off run leaves its last turn too: it parked only if another came.
        self.turns.get(turn + 1)?;
        self.parked.get(turn + 1).copied()
    }

    /// How long the first turn and those that began after `at` took together.
    pub(crate) fn own(&self, at: Instant) -> Duration {
        let ends = self.parked.iter().skip(1).chain([&self.end]);
        let later = self.turns.iter().zip(ends).filter(|(turn, _)| **turn >= at);
        let later = later.map(|(turn, end)| end.saturating_duration_since(*turn));
        (self.first_end - self.start) + later.sum::<Duration>()
    }

    /// The time from the run's start to `from`, and from its first turn after
    /// `resumed`, if one came, to `to`: what held it in between is left out.
    pub(crate) fn own_around(&self, from: Instant, resumed: Instant, to: Instant) -> Duration {
        let later = self.turns.iter().find(|turn| **turn >= resumed);
        let later = later.map(|turn| to.saturating_duration_since(*turn));
        (from - self.start) + later.unwrap_or_default()
    }

    /// When timer `n` of `ms` was due, which the run set in its first turn,
    /// before `set_by`. It counts from a clock of whole ms.
    pub(crate) fn timer_due(&self, n: usize, ms: u64, set_by: Instant) -> Instant {
        let (due, ms) = (self.timers[n], Duration::from_millis(ms));
        assert!(
            due + Duration::from_millis(2) >= self.start + ms && due <= set_by + ms,
            "a timer of {ms:?} is due {:?} after the run started",
            due.saturating_duration_since(self.start)
        );
        due
    }

    /// When the turn ended, unless it was the last, that was open at `at`.
    fn open_until(&self, at: Instant) -> Instant {
        let begins = self.turns.iter().take_while(|turn| **turn <= at).count();
        let end = (begins < self.turns.len()).then(|| self.parked[begins]);
        end.filter(|end| *end > at).unwrap_or(at)
    }

    /// What the run had counted as its last turn began: a pause in that turn
    /// is in the wall time and in the time taken off here.
    pub(crate) fn counted_ms(&self) -> f64 {
        self.wall_ms - self.last_ms
    }
}

fn ms_between(from: Instant, to: Instant) -> f64 {
    to.saturating_duration_since(from).as_secs_f64() * 1e3
}

/// When each message went out on a stamped link, read on the sending thread:
/// a pause of the test's own thread does not move it.
#[derive(Default)]
pub(crate) struct Sent {
    messages: Mutex<Vec<Instant>>,
    reads: Mutex<Vec<ClockRead>>,
    gate: Mutex<Option<(usize, crossbeam_channel::Receiver<()>)>>,
    /// The end of [`Self::block_at`] never came.
    gate_expired: AtomicBool,
}

impl Sent {
    /// When the link's message number `n` went out, counted from 0.
    pub(crate) fn at(&self, n: usize) -> Instant {
        self.messages.lock().unwrap()[n]
    }

    /// When the run's first turn ended.
    pub(crate) fn parked(&self) -> Instant {
        let gone = Instant::now() + Duration::from_secs(10);
        loop {
            let reads = self.reads.lock().unwrap();
            let left = reads.iter().find_map(|read| match read {
                ClockRead::Leave(at) => Some(*at),
                _ => None,
            });
            drop(reads);
            if let Some(left) = left {
                return left;
            }
            assert!(Instant::now() < gone, "the run never parked");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// When the run began.
    pub(crate) fn started(&self) -> Instant {
        let reads = self.reads.lock().unwrap();
        let start = reads.iter().find_map(|read| match read {
            ClockRead::Start(at) => Some(*at),
            _ => None,
        });
        start.expect("the run started")
    }

    /// When the turn that was open at `at` began, and what the turns and waits
    /// had counted by then, from the begin of the turn that was open at `from` on.
    pub(crate) fn turn_at(&self, from: Instant, at: Instant) -> (Instant, Duration) {
        let (mut turn, mut counted) = (None, Duration::ZERO);
        for read in self.reads.lock().unwrap().iter() {
            match *read {
                ClockRead::Start(began) | ClockRead::Enter(began) if began <= at => {
                    if began <= from {
                        counted = Duration::ZERO;
                    }
                    turn = Some((began, counted));
                }
                ClockRead::Waited(time) | ClockRead::Billed(time) => counted += time,
                _ => {}
            }
        }
        turn.expect("a turn had begun")
    }

    /// How long its first two turns took from `from` on. The turn that ended the
    /// run never counts: what it did cannot be the reason for it.
    pub(crate) fn first_two_turns(&self, from: Instant) -> Duration {
        let mut turns: Vec<(Instant, Instant)> = Vec::new();
        for read in self.reads.lock().unwrap().iter() {
            match (*read, turns.last_mut()) {
                (ClockRead::Start(at) | ClockRead::Enter(at), _) => turns.push((at, at)),
                (ClockRead::Leave(at), turn) => {
                    let open = turn.filter(|turn| turn.0 == turn.1);
                    open.expect("a turn that never began").1 = at;
                }
                _ => {}
            }
        }
        turns.pop();
        let own = turns.iter().take(2);
        own.map(|(began, over)| over.saturating_duration_since(from.max(*began)))
            .sum()
    }

    /// Keeps the turn that sends message number `n` open until the returned end
    /// is dropped.
    pub(crate) fn block_at(&self, n: usize) -> crossbeam_channel::Sender<()> {
        let (go, gate) = crossbeam_channel::bounded(0);
        *self.gate.lock().unwrap() = Some((n, gate));
        go
    }

    /// The times of the run this observes, as it was answered. In every order,
    /// its duration ends during its last turn, its wall time is what its turns
    /// and waits add up to and no longer than the time since its start, and no
    /// wait counts past its wall limit. Read before an attempt can end without a
    /// result.
    pub(crate) fn times(&self, duration_ms: f64, wall_ms: f64, limit_ms: u32) -> Times {
        let expired = self.gate_expired.load(Ordering::SeqCst);
        assert!(!expired, "the turn was not kept open");
        let (mut start, mut first_end, mut end) = (None, None, None);
        // The open turn's begin, the last turn's end, and what each turn added.
        let (mut entered, mut left, mut billed) = (None, None, Vec::new());
        let mut parked = Vec::new();
        let (mut last, mut waited) = (Duration::ZERO, Duration::ZERO);
        let mut before_wait = Duration::ZERO;
        // Only a turn may pass the limit, when the machine is that slow. What all
        // waits together counted past it.
        let limit = Duration::from_millis(u64::from(limit_ms));
        let mut over = Duration::ZERO;
        // Each reading comes once: a start, then a wait before every turn and
        // what the turn added at its end.
        let (mut wait, mut bill) = (None, None);
        let mut longest = Duration::ZERO;
        let mut unbilled = Vec::new();
        let billed_right = |billed: Duration, from: Option<Instant>, to: Instant| {
            let took = to - from.expect("it follows a turn's begin or end");
            assert!(billed <= took, "billed {billed:?} for {took:?}");
        };
        let (mut turns, mut timers) = (Vec::new(), Vec::new());
        for read in self.reads.lock().unwrap().iter() {
            match *read {
                ClockRead::Start(at) => {
                    assert!(start.is_none(), "the run started twice");
                    (start, entered) = (Some(at), Some(at));
                }
                ClockRead::Enter(at) => {
                    assert!(entered.is_none(), "a turn began during another");
                    assert!(wait.take().is_some(), "a turn began without its wait");
                    let counted = billed.iter().sum::<Duration>() + waited;
                    let counted = counted.as_secs_f64() * 1e3;
                    assert!(
                        over < Duration::from_millis(20),
                        "counted {counted} ms before a turn, past a wall limit of {limit_ms} ms"
                    );
                    turns.push(at);
                    entered = Some(at);
                }
                ClockRead::Waited(time) => {
                    assert!(wait.replace(time).is_none(), "a wait was counted twice");
                    let before = billed.iter().sum::<Duration>() + waited;
                    over += (before + time).saturating_sub(before.max(limit));
                    before_wait = before;
                    waited += time;
                }
                ClockRead::Billed(time) => {
                    assert!(bill.replace(time).is_none(), "a turn was billed twice");
                    billed.push(time);
                }
                ClockRead::Leave(at) => {
                    match (entered.take(), bill.take()) {
                        (Some(from), Some(time)) => {
                            billed_right(time, Some(from), at);
                            longest = longest.max(at - from);
                            unbilled.push(at - from - time);
                            first_end = first_end.or(Some(at));
                            parked.push(at);
                        }
                        (None, _) => panic!("a turn ended twice"),
                        (_, bill) => panic!("a turn ended with a bill of {bill:?}"),
                    }
                    left = Some(at);
                }
                ClockRead::Timer(due) => timers.push(due),
                // An aborted run reads it again once a core cleans it up.
                ClockRead::Wall(at, live) => {
                    let open = (wait, bill);
                    assert!(open == (None, None), "the wall was read after {open:?}");
                    billed_right(live, entered.or(left), at);
                    longest = longest.max(entered.map_or(Duration::ZERO, |from| at - from));
                    // The run may have left its last turn before.
                    let ended = entered.is_none().then(|| billed.last()).flatten();
                    last = live + ended.copied().unwrap_or_default();
                    billed.push(live);
                    end = Some(at);
                    break;
                }
            }
        }
        let end = end.expect("the run ended");
        // One more turn began than came before the last one.
        let unbilled = unbilled.iter().take(turns.len()).sum::<Duration>();
        let own = billed.iter().sum::<Duration>().as_secs_f64() * 1e3;
        let last_ms = last.as_secs_f64() * 1e3;
        let times = Times {
            start: start.expect("the run started"),
            first_end: first_end.unwrap_or(end),
            turns,
            timers,
            parked,
            end,
            last_ms,
            first_ms: billed[0].as_secs_f64() * 1e3,
            parked_ms: before_wait.as_secs_f64() * 1e3,
            unbilled_ms: unbilled.as_secs_f64() * 1e3,
            wall_ms,
            limit_ms: f64::from(limit_ms),
        };
        let from = ms_between(times.start, times.last_turn());
        let to = ms_between(times.start, times.end);
        assert!(
            duration_ms > from - 1.0 && duration_ms < to + 1.0,
            "a duration of {duration_ms} ms, but the last turn took from {from} ms to {to} ms"
        );
        assert!(
            wall_ms < to + 20.0,
            "a wall time of {wall_ms} ms, {to} ms after the run started"
        );
        assert!(longest < LATE, "a turn took {longest:?}");
        let sum = own + waited.as_secs_f64() * 1e3;
        assert!(
            (wall_ms - sum).abs() < 1.0,
            "a wall time of {wall_ms} ms, but its turns and waits add up to {sum} ms"
        );
        times
    }
}

impl crate::link::Observer for Sent {
    fn clock_read(&self, read: ClockRead) {
        self.reads.lock().unwrap().push(read);
    }
}

struct StampedLink {
    link: Arc<dyn HostLink>,
    sent: Arc<Sent>,
}

impl HostLink for StampedLink {
    fn send(&self, to: Addr, msg: Outbound) -> Result<(), LinkError> {
        let mut messages = self.sent.messages.lock().unwrap();
        messages.push(Instant::now());
        let n = messages.len() - 1;
        drop(messages);
        let sent = self.link.send(to, msg);
        let gate = self.sent.gate.lock().unwrap().take_if(|gate| gate.0 == n);
        if let Some((_, gate)) = gate {
            let end = gate.recv_timeout(Duration::from_secs(60));
            let expired = end == Err(crossbeam_channel::RecvTimeoutError::Timeout);
            self.sent.gate_expired.store(expired, Ordering::SeqCst);
        }
        sent
    }
}

type Messages = crossbeam_channel::Receiver<(Addr, Outbound)>;

/// [`crate::link::channel_link`] and when each message went out.
pub(crate) fn stamped_link() -> (Arc<dyn HostLink>, Messages, Arc<Sent>) {
    let (link, out) = crate::link::channel_link();
    let sent = Arc::new(Sent::default());
    let link = Arc::new(StampedLink {
        link,
        sent: Arc::clone(&sent),
    });
    (link, out, sent)
}

/// Run code with explicit limits. Used for limit-enforcement tests.
pub(crate) fn run_code(
    code: &str,
    filename: &str,
    limits: Limits,
) -> Result<Output, FailureOutput> {
    init_platform();
    run_module(
        code,
        filename,
        limits,
        &[],
        &[],
        RunIo::None,
        0,
        Arc::new(AtomicU32::new(0)),
        None,
        None,
        Arc::new(crate::link::NoopObserver),
        None,
        None,
    )
    .0
}

/// Shorthand: run a code string and return the full Output or RunError.
pub(crate) fn run(code: &str) -> Result<Output, RunError> {
    run_code(code, "<iso4>", Limits::default()).map_err(|failure| failure.error)
}

/// Build a source-form `ImportBinding` for tests.
pub(crate) fn source_import(specifier: &str, source: &str) -> ImportBinding {
    ImportBinding {
        specifier: specifier.to_string(),
        module: ImportModule::Source(source.to_string()),
    }
}

/// Build a host-form `ImportBinding` for tests.
pub(crate) fn host_import(specifier: &str, exports: Vec<(&str, HostModuleNode)>) -> ImportBinding {
    ImportBinding {
        specifier: specifier.to_string(),
        module: ImportModule::Host(
            exports
                .into_iter()
                .map(|(name, node)| (name.to_string(), node))
                .collect(),
        ),
    }
}

/// Run user code with a fixed set of source imports; no host bridge.
pub(crate) fn run_with_source_imports(
    code: &str,
    imports: &[ImportBinding],
) -> Result<Output, RunError> {
    init_platform();
    run_module(
        code,
        "<iso4>",
        Limits::default(),
        &[],
        imports,
        RunIo::None,
        0,
        Arc::new(AtomicU32::new(0)),
        None,
        None,
        Arc::new(crate::link::NoopObserver),
        None,
        None,
    )
    .0
    .map_err(|failure| failure.error)
}

/// Shorthand: expect success and return the Output, panic otherwise.
pub(crate) fn run_ok(code: &str) -> Output {
    match run(code) {
        Ok(o) => o,
        Err(e) => panic!("expected Ok, got error: {e:?}"),
    }
}

/// Shorthand: expect a RunError, panic if it succeeds.
pub(crate) fn run_err(code: &str) -> RunError {
    match run(code) {
        Err(e) => e,
        Ok(o) => panic!("expected Err, got output: {o:?}"),
    }
}

pub(crate) fn has_line(lines: &[String], needle: &str) -> bool {
    lines.iter().any(|line| line.contains(needle))
}

// ── Value-shape test helpers ──────────────────────────────────────────────
//
// `Output::exports` is one V8 serialization blob holding the flat
// `{ name: value }` export object. These helpers decode it into the
// `TestValue` tree so test assertions can talk about value shapes.

/// Decode the exports blob into its value tree.
fn exports_of(out: &Output) -> WireValue {
    testval::from_blob(&out.exports)
}

/// Look up a field in the top-level exports Object by name.
pub(crate) fn get_field(out: &Output, key: &str) -> Option<WireValue> {
    if let WireValue::Object(fields) = exports_of(out) {
        fields.into_iter().find(|(k, _)| k == key).map(|(_, v)| v)
    } else {
        None
    }
}

/// Return the `default` export rendered as a display string, or `None`.
pub(crate) fn get_default(out: &Output) -> Option<String> {
    get_field(out, "default").map(|v| wire_to_display_str(&v))
}

/// Return a named export rendered as a display string, or `None`.
pub(crate) fn get_named(out: &Output, key: &str) -> Option<String> {
    get_field(out, key).map(|v| wire_to_display_str(&v))
}

/// Return all export key names.
pub(crate) fn export_keys(out: &Output) -> Vec<String> {
    if let WireValue::Object(fields) = exports_of(out) {
        fields.into_iter().map(|(k, _)| k).collect()
    } else {
        vec![]
    }
}

/// Convert a little-endian u64 word array plus a sign bit to a decimal
/// string. Used only in tests (avoids a `num-bigint` dependency).
///
/// Algorithm: repeated division by 10 processing words MSW→LSW,
/// collecting remainder digits until the quotient is all-zeros.
/// Each step works in u128 to handle the 2⁴² carry from word to word.
fn words_to_decimal(sign: bool, words: &[u64]) -> String {
    if words.is_empty() || words.iter().all(|&w| w == 0) {
        return "0".to_string();
    }
    let mut buf = words.to_vec(); // LSW at index 0
    let mut digits = String::new();
    loop {
        let mut rem: u128 = 0;
        for w in buf.iter_mut().rev() {
            let cur: u128 = (rem << 64) | (*w as u128);
            *w = (cur / 10) as u64;
            rem = cur % 10;
        }
        digits.push(char::from_digit(rem as u32, 10).unwrap());
        if buf.iter().all(|&w| w == 0) {
            break;
        }
    }
    if sign {
        digits.push('-');
    }
    digits.chars().rev().collect()
}

/// Render a `WireValue` as a human-readable string similar to what V8's
/// `ToString()` / `JSON.stringify()` would produce. Used only in tests.
fn wire_to_display_str(v: &WireValue) -> String {
    match v {
        WireValue::Undefined => "undefined".to_string(),
        WireValue::Null => "null".to_string(),
        WireValue::Bool(b) => (if *b { "true" } else { "false" }).to_string(),
        WireValue::Number(n) => {
            if n.is_nan() {
                "NaN".to_string()
            } else if n.is_infinite() {
                if *n > 0.0 {
                    "Infinity".to_string()
                } else {
                    "-Infinity".to_string()
                }
            } else if n.fract() == 0.0 && n.abs() < 1e15 {
                format!("{}", *n as i64)
            } else {
                format!("{n}")
            }
        }
        WireValue::String(s) => s.clone(),
        WireValue::BigInt(sign, words) => words_to_decimal(*sign, words),
        WireValue::Bytes(_) => "[Uint8Array]".to_string(),
        // Real instances (Date/Map/Set/RegExp/Error/…) now cross the
        // boundary intact; the value tree renders them as a description.
        WireValue::Other(text) => text.clone(),
        WireValue::Cycle => "[Circular]".to_string(),
        WireValue::Array(items) => {
            let parts: Vec<String> = items.iter().map(wire_to_display_str).collect();
            format!("[{}]", parts.join(","))
        }
        WireValue::Object(fields) => {
            let parts: Vec<String> = fields
                .iter()
                .map(|(k, v)| format!("{k:?}:{}", wire_to_display_str(v)))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

/// Evaluate `code` as a prefix on a cold-starting instance — the first
/// run's prefix stage, now that `prepare()` evaluates nothing.
pub(crate) fn evaluate_prefix(
    code: &str,
    globals: &[HostGlobalDef],
    imports: &[ImportBinding],
) -> Result<(), FailureOutput> {
    init_platform();
    create_instance_core(
        PrefixSpec {
            code,
            filename: "<prefix>",
            globals,
            code_cache: None,
            database: None,
        },
        imports,
        0,
        crate::v8::OomRunLabel::NONE,
        None,
    )
    .map(|_| ())
}

/// The spec a run replays — mirroring what prefix.rs stores per prefix —
/// after checking that it evaluates.
pub(crate) fn prepared<'a>(
    code: &'a str,
    globals: &'a [HostGlobalDef],
    imports: &[ImportBinding],
) -> PrefixSpec<'a> {
    evaluate_prefix(code, globals, imports).expect("prefix must evaluate");
    PrefixSpec {
        code,
        filename: "<prefix>",
        globals,
        code_cache: None,
        database: None,
    }
}

/// Direct-API grace defaults: the epilogue budget on, everything else
/// default.
pub(crate) fn grace_limits() -> Limits {
    Limits {
        grace_ms: 5_000,
        ..Limits::default()
    }
}

/// The host's end of a run's link: the run's outbound messages, and the
/// channel its events arrive on.
pub(crate) struct TestHost {
    out: Messages,
    events: crate::v8::OneoffSender,
    sent: Arc<Sent>,
}

impl TestHost {
    pub(crate) fn send(&self, msg: Inbound) {
        self.events.send(RoutedEvent::new(0, RunEvent::Host(msg)));
    }

    /// [`Self::send`], arrived at `at`, however late this thread gets to it.
    pub(crate) fn send_at(&self, msg: Inbound, at: Instant) {
        self.events.send(RoutedEvent {
            token: 0,
            event: RunEvent::Host(msg),
            at,
        });
    }

    pub(crate) fn times(&self, duration_ms: f64, wall_ms: f64, limit_ms: u32) -> Times {
        self.sent.times(duration_ms, wall_ms, limit_ms)
    }

    pub(crate) fn parked(&self) -> Instant {
        self.sent.parked()
    }

    /// When the run sent its message number `n`, counted from 0.
    pub(crate) fn sent_at(&self, n: usize) -> Instant {
        self.sent.at(n)
    }

    /// What the run must be submitted with for [`Self::times`].
    pub(crate) fn observer(&self) -> Arc<Sent> {
        Arc::clone(&self.sent)
    }

    /// The next outbound message, or `None` after `timeout` of silence.
    /// A direct-API run addresses everything to run 0.
    pub(crate) fn recv_timeout(&self, timeout: Duration) -> Option<Outbound> {
        self.out.recv_timeout(timeout).ok().map(|(addr, msg)| {
            assert_eq!(addr, Addr::Run(0), "direct-API runs carry run id 0");
            msg
        })
    }

    /// The next outbound message; silence for 10 s fails the test.
    pub(crate) fn recv(&self) -> Outbound {
        self.recv_timeout(Duration::from_secs(10))
            .expect("the run sends a message")
    }
}

/// A one-off run's I/O over an in-memory link, plus the host's end of it.
pub(crate) fn test_io() -> (RunIo, TestHost) {
    let (link, out, sent) = stamped_link();
    let (events_tx, events) = crate::v8::oneoff_channel();
    (
        RunIo::Channel { events, link },
        TestHost {
            out,
            events: events_tx,
            sent,
        },
    )
}

/// The parts of a `BridgeCall`: callId, targetKind, specifier, name path,
/// decoded args.
pub(crate) fn bridge_call_parts(
    msg: Outbound,
) -> (u32, u8, Option<String>, Vec<String>, Vec<WireValue>) {
    let Outbound::BridgeCall {
        call_id,
        target,
        args,
    } = msg
    else {
        panic!("expected a BridgeCall, got {msg:?}");
    };
    let (kind, specifier, path) = match target {
        types::BridgeTarget::Global(name) => (0, None, vec![name]),
        types::BridgeTarget::Import { specifier, path } => (1, Some(specifier), path),
    };
    // The whole argument list is one value slot holding an array.
    let args = match testval::from_blob(&args) {
        WireValue::Array(items) => items,
        other => panic!("BridgeCall args must decode to an array, got {other:?}"),
    };
    (call_id, kind, specifier, path, args)
}

/// A successful BridgeResponse carrying `value`.
pub(crate) fn bridge_resp_ok(call_id: u32, value: &WireValue) -> Inbound {
    Inbound::BridgeResponse {
        call_id,
        result: Ok(Some(testval::to_blob(value))),
    }
}

/// An error BridgeResponse (name/message/fields).
pub(crate) fn bridge_resp_err_full(
    call_id: u32,
    name: &str,
    message: &str,
    fields: Option<&WireValue>,
) -> Inbound {
    Inbound::BridgeResponse {
        call_id,
        result: Err(BridgeErrorPayload {
            name: name.to_string(),
            message: message.to_string(),
            fields: fields.map(testval::to_blob),
        }),
    }
}

/// An error BridgeResponse with name `Error` and `message`.
pub(crate) fn bridge_resp_err(call_id: u32, message: &str) -> Inbound {
    bridge_resp_err_full(call_id, "Error", message, None)
}

/// Spawn a single-response bridge responder thread: waits for one
/// BridgeCall, calls `respond`, drops the host (closing the run's events).
pub(crate) fn spawn_responder(
    host: TestHost,
    respond: impl FnOnce(&TestHost) + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let _ = host.recv();
        respond(&host);
    })
}

/// Run code with one declared global over an in-memory link.
/// Returns the execute result and the responder JoinHandle.
pub(crate) fn run_with_bridge(
    code: &str,
    global: &str,
    limits: Limits,
    respond: impl FnOnce(&TestHost) + Send + 'static,
) -> (Result<Output, FailureOutput>, std::thread::JoinHandle<()>) {
    let (io, host) = test_io();
    let handle = spawn_responder(host, respond);
    let result = execute(
        code,
        None,
        limits,
        &[HostGlobalDef::bridge(global)],
        &[],
        io,
        Arc::new(AtomicU32::new(0)),
        None,
    );
    (result, handle)
}

/// Drain N BridgeCalls from `host`, responding to each with the given
/// WireValue. Returns the number of calls actually received before the
/// run goes quiet.
pub(crate) fn drain_bridge_calls(host: TestHost, max: usize, value: WireValue) -> usize {
    let mut count = 0;
    while count < max {
        match host.recv_timeout(Duration::from_millis(500)) {
            Some(Outbound::BridgeCall { call_id, .. }) => {
                host.send(bridge_resp_ok(call_id, &value));
                count += 1;
            }
            _ => break,
        }
    }
    count
}

/// Build a `CallSpec` with the args encoded as one blob holding an array.
pub(crate) fn call_spec(path: &str, args: &[WireValue]) -> types::CallSpec {
    types::CallSpec {
        export_path: path.to_string(),
        args_blob: testval::to_blob(&WireValue::Array(args.to_vec())),
    }
}

/// Shorthand: `run({ code, call })` with no globals and no socket.
pub(crate) fn run_call(code: &str, path: &str, args: &[WireValue]) -> Result<Output, RunError> {
    init_platform();
    let call = call_spec(path, args);
    run_module(
        code,
        "<iso4>",
        Limits::default(),
        &[],
        &[],
        RunIo::None,
        0,
        Arc::new(AtomicU32::new(0)),
        Some(&call),
        None,
        Arc::new(crate::link::NoopObserver),
        None,
        None,
    )
    .0
    .map_err(|failure| failure.error)
}

/// Decode a call run's value blob.
pub(crate) fn value_of(out: &Output) -> WireValue {
    testval::from_blob(&out.exports)
}

/// A 1000 ms wait, in the right order unless `late` moves a moment of it, in ms.
fn wait_with(late: impl Fn(&mut [u64; 8])) -> (Held, Wait) {
    // began, held until, turn, queued, from, to, resumed, ended
    let mut ms = [100, 2_000, 10, 300, 500, 1_500, 1_500, 1_690];
    late(&mut ms);
    let zero = Instant::now();
    let [began, until, turn, queued, from, to, resumed, ended] =
        ms.map(|ms| zero + Duration::from_millis(ms));
    let held = Held {
        began,
        ended: until,
    };
    let wait = Wait {
        turn,
        queued,
        from,
        to,
        resumed,
        ended: Ended(ended),
    };
    (held, wait)
}

/// What the run of [`wait_with`] reports when it started 100 ms before the core
/// was taken and its last turn took from 1501 to `end` ms.
fn times_with(held: &Held, end: u64, wall_ms: f64) -> Times {
    let start = held.began - Duration::from_millis(100);
    Times {
        start,
        first_end: start + Duration::from_millis(19),
        turns: vec![start + Duration::from_millis(1_501)],
        timers: Vec::new(),
        parked: vec![start + Duration::from_millis(19)],
        end: start + Duration::from_millis(end),
        last_ms: (end - 1_501) as f64,
        first_ms: 19.0,
        parked_ms: 19.0,
        unbilled_ms: 0.0,
        wall_ms,
        limit_ms: 1_000.0,
    }
}

/// Checks that an attempt gives no result, because of `why`, whose run had nothing
/// wrong but its order. At a wall limit of 1000 ms its times would fail: that
/// check may not look at them.
fn check_wrong_order(late: impl Fn(&mut [u64; 8]), why: &str) {
    let times = times_with(&wait_with(|_| {}).0, 1_502, 501.0);
    let (held, wait) = wait_with(late);
    assert_eq!(held.check_uncounted(&times, &wait).unwrap_err(), why);
    assert_eq!(held.check_at_wall(&times, &wait).unwrap_err(), why);
}

#[test]
fn an_attempt_in_the_right_order_is_judged() {
    let (held, wait) = wait_with(|_| {});
    assert_eq!(held.proves(&wait), Ok(()));
    // Its last turn took 1 ms, or 19 ms.
    for (end, own) in [(1_502, 1.0), (1_520, 19.0)] {
        let times = times_with(&held, end, 500.0 + own);
        assert_eq!(held.check_uncounted(&times, &wait), Ok(()));
        let times = times_with(&held, end, 1_000.0 + own);
        assert_eq!(held.check_at_wall(&times, &wait), Ok(()));
    }
}

#[test]
#[should_panic(expected = "counted 525 ms before its last turn, but 500 ms were its own")]
fn a_wait_billed_by_25_ms_fails() {
    let (held, wait) = wait_with(|_| {});
    let times = times_with(&held, 1_502, 526.0);
    held.check_uncounted(&times, &wait).ok();
}

#[test]
#[should_panic(expected = "counted 525 ms before its last turn, but 500 ms were its own")]
fn a_slow_last_turn_hides_no_billed_wait() {
    let (held, wait) = wait_with(|_| {});
    let times = times_with(&held, 1_689, 713.0);
    held.check_uncounted(&times, &wait).ok();
}

#[test]
#[should_panic(expected = "ended after 1025 ms of its wall limit")]
fn a_wall_limit_passed_by_25_ms_fails() {
    let (held, wait) = wait_with(|_| {});
    let times = times_with(&held, 1_689, 1_213.0);
    held.check_at_wall(&times, &wait).ok();
}

#[test]
#[should_panic(expected = "ended after 975 ms of its wall limit")]
fn a_wall_limit_ended_25_ms_early_fails() {
    let (held, wait) = wait_with(|_| {});
    let times = times_with(&held, 1_689, 1_163.0);
    held.check_at_wall(&times, &wait).ok();
}

#[test]
fn turns_that_took_all_of_the_wall_limit_do_not_count() {
    let (held, wait) = wait_with(|_| {});
    let times = Times {
        parked_ms: 1_050.0,
        ..times_with(&held, 1_502, 1_051.0)
    };
    assert_eq!(
        held.check_at_wall(&times, &wait).unwrap_err(),
        "its turns took all of the limit"
    );
}

#[test]
#[should_panic(expected = "ended after 1075 ms of its wall limit")]
fn a_wait_billed_after_slow_turns_fails() {
    let (held, wait) = wait_with(|_| {});
    let times = Times {
        parked_ms: 1_050.0,
        ..times_with(&held, 1_502, 1_076.0)
    };
    held.check_at_wall(&times, &wait).ok();
}

#[test]
#[should_panic(expected = "the last turn began during the wait")]
fn a_last_turn_before_the_end_of_the_wait_fails() {
    let (held, wait) = wait_with(|ms| ms[6] = 1_502);
    held.check_at_wall(&times_with(&held, 1_502, 1_001.0), &wait)
        .ok();
}

/// Reads the times of a run whose last turn began at 600 ms; its wall was read
/// at 700 ms, the turn left at 701 ms, and it was cleaned up later.
fn read_times(duration_ms: f64, wall_ms: f64, limit_ms: u32) -> Times {
    let ms = Duration::from_millis;
    times_of(
        |zero| {
            vec![
                ClockRead::Start(zero),
                ClockRead::Billed(ms(40)),
                ClockRead::Leave(zero + ms(40)),
                ClockRead::Waited(ms(100)),
                ClockRead::Enter(zero + ms(300)),
                ClockRead::Billed(ms(10)),
                ClockRead::Leave(zero + ms(310)),
                ClockRead::Waited(ms(100)),
                ClockRead::Enter(zero + ms(600)),
                ClockRead::Wall(zero + ms(700), ms(100)),
                ClockRead::Billed(ms(101)),
                ClockRead::Leave(zero + ms(701)),
                ClockRead::Wall(zero + ms(900), ms(199)),
            ]
        },
        (duration_ms, wall_ms, limit_ms),
    )
}

fn times_of(reads: impl Fn(Instant) -> Vec<ClockRead>, reported: (f64, f64, u32)) -> Times {
    use crate::link::Observer;
    let sent = Sent::default();
    for read in reads(Instant::now()) {
        sent.clock_read(read);
    }
    sent.times(reported.0, reported.1, reported.2)
}

#[test]
fn a_run_counted_its_wall_less_its_last_turn() {
    let times = read_times(650.0, 350.0, 250);
    assert_eq!(times.counted_ms(), 250.0);
    assert_eq!(times.turn_after(times.start), times.turns[0]);
}

#[test]
fn a_first_turn_longer_than_the_limit_passes() {
    let ms = Duration::from_millis;
    let times = times_of(
        |zero| {
            vec![
                ClockRead::Start(zero),
                ClockRead::Billed(ms(140)),
                ClockRead::Leave(zero + ms(140)),
                ClockRead::Waited(ms(0)),
                ClockRead::Enter(zero + ms(141)),
                ClockRead::Wall(zero + ms(142), ms(1)),
            ]
        },
        (141.5, 141.0, 100),
    );
    assert_eq!(times.counted_ms(), 140.0);
}

/// Judges the times of a run whose first turn told `bills`.
fn times_with_bills(bills: &[u64]) {
    let ms = Duration::from_millis;
    let end = bills.iter().sum::<u64>();
    times_of(
        |zero| {
            let mut reads = vec![ClockRead::Start(zero)];
            reads.extend(bills.iter().map(|bill| ClockRead::Billed(ms(*bill))));
            reads.push(ClockRead::Leave(zero + ms(end)));
            reads.push(ClockRead::Waited(ms(0)));
            reads.push(ClockRead::Enter(zero + ms(end)));
            reads.push(ClockRead::Wall(zero + ms(end + 1), ms(1)));
            reads
        },
        ((end + 1) as f64, (end + 1) as f64, 60_000),
    );
}

#[test]
fn a_turn_billed_once_passes() {
    times_with_bills(&[4_999]);
}

#[test]
#[should_panic(expected = "a turn ended with a bill of None")]
fn a_turn_that_was_not_billed_fails() {
    times_with_bills(&[]);
}

#[test]
#[should_panic(expected = "a turn was billed twice")]
fn a_turn_billed_twice_fails() {
    times_with_bills(&[10, 0]);
}

#[test]
#[should_panic(expected = "a turn took 5s")]
fn a_turn_of_five_seconds_fails() {
    times_with_bills(&[5_000]);
}

/// Judges the times of a run with a wall limit of 100 ms: a first turn of
/// 140 ms, then waits of 15 ms, each before a turn of 1 ms.
fn times_past_the_limit(waits: u64) {
    let ms = Duration::from_millis;
    let end = 140 + waits * 16;
    times_of(
        |zero| {
            let mut reads = vec![ClockRead::Start(zero)];
            reads.extend([ClockRead::Billed(ms(140)), ClockRead::Leave(zero + ms(140))]);
            for n in 0..waits {
                let turn = zero + ms(140 + n * 16 + 15);
                reads.extend([ClockRead::Waited(ms(15)), ClockRead::Enter(turn)]);
                reads.extend([ClockRead::Billed(ms(1)), ClockRead::Leave(turn + ms(1))]);
            }
            reads.push(ClockRead::Wall(zero + ms(end), ms(0)));
            reads
        },
        (end as f64, end as f64, 100),
    );
}

#[test]
fn a_wait_of_15_ms_past_the_limit_passes() {
    times_past_the_limit(1);
}

#[test]
#[should_panic(expected = "past a wall limit of 100 ms")]
fn two_waits_of_15_ms_past_the_limit_fail() {
    times_past_the_limit(2);
}

#[test]
#[should_panic(expected = "the wall was read after (Some(0ns), None)")]
fn a_wait_without_its_turn_fails() {
    times_of(
        |zero| {
            vec![
                ClockRead::Start(zero),
                ClockRead::Billed(Duration::ZERO),
                ClockRead::Leave(zero),
                ClockRead::Waited(Duration::ZERO),
                ClockRead::Wall(zero, Duration::ZERO),
            ]
        },
        (0.0, 0.0, 100),
    );
}

#[test]
fn a_runs_own_time_is_its_first_turn_and_the_later_ones() {
    let times = read_times(650.0, 350.0, 250);
    let at = |ms| times.start + Duration::from_millis(ms);
    let own = [200, 305, 650].map(|ms| times.own(at(ms)).as_millis());
    assert_eq!(own, [150, 140, 40]);
    // The same up to a moment, with a later turn and without one.
    let own = [200, 650].map(|ms| times.own_around(at(100), at(ms), at(700)).as_millis());
    let begins = times.turn_after(at(200));
    let later = (at(700) - begins).as_millis();
    assert_eq!(own, [100 + later, 100]);
    let ends = [200, 305].map(|ms| times.turn_end(at(ms)));
    assert_eq!(ends, [Some(at(310)), None]);
}

#[test]
#[should_panic(expected = "a turn took 5s")]
fn a_turn_of_five_seconds_billed_in_part_fails() {
    let ms = Duration::from_millis;
    times_of(
        |zero| {
            vec![
                ClockRead::Start(zero),
                ClockRead::Billed(ms(1)),
                ClockRead::Leave(zero + ms(5_000)),
                ClockRead::Waited(ms(0)),
                ClockRead::Enter(zero + ms(5_000)),
                ClockRead::Wall(zero + ms(5_001), ms(1)),
            ]
        },
        (5_001.0, 2.0, 60_000),
    );
}

/// Judges the times of a run whose second turn began after `waits`.
fn times_with_waits(waits: &[u64]) {
    let ms = Duration::from_millis;
    let end = 10 + waits.iter().sum::<u64>();
    times_of(
        |zero| {
            let mut reads = vec![
                ClockRead::Start(zero),
                ClockRead::Billed(ms(10)),
                ClockRead::Leave(zero + ms(10)),
            ];
            reads.extend(waits.iter().map(|wait| ClockRead::Waited(ms(*wait))));
            reads.push(ClockRead::Enter(zero + ms(end)));
            reads.push(ClockRead::Wall(zero + ms(end + 1), ms(1)));
            reads
        },
        ((end + 1) as f64, (end + 1) as f64, 1_000),
    );
}

#[test]
fn one_wait_before_a_turn_passes() {
    times_with_waits(&[0]);
}

#[test]
#[should_panic(expected = "a turn began without its wait")]
fn a_turn_without_its_wait_fails() {
    times_with_waits(&[]);
}

#[test]
#[should_panic(expected = "a wait was counted twice")]
fn a_wait_counted_twice_fails() {
    times_with_waits(&[100, 0]);
}

/// A turn of 600 ms after a wait of 500 ms, then a wait of `waited_ms`.
fn a_slow_middle_turn(waited_ms: u64) -> Times {
    let ms = Duration::from_millis;
    let end = 1_110 + waited_ms;
    times_of(
        |zero| {
            vec![
                ClockRead::Start(zero),
                ClockRead::Billed(ms(10)),
                ClockRead::Leave(zero + ms(10)),
                ClockRead::Waited(ms(500)),
                ClockRead::Enter(zero + ms(510)),
                ClockRead::Billed(ms(600)),
                ClockRead::Leave(zero + ms(1_110)),
                ClockRead::Waited(ms(waited_ms)),
                ClockRead::Enter(zero + ms(end)),
                ClockRead::Wall(zero + ms(end + 1), ms(1)),
            ]
        },
        ((end + 1) as f64, (end + 1) as f64, 1_000),
    )
}

#[test]
fn a_slow_turn_after_a_wait_may_pass_the_limit() {
    let times = a_slow_middle_turn(0);
    assert_eq!((times.parked_ms, times.counted_ms()), (1_110.0, 1_110.0));
}

#[test]
#[should_panic(expected = "counted 1135 ms before a turn, past a wall limit of 1000 ms")]
fn a_wait_past_the_limit_fails_behind_a_slow_turn() {
    a_slow_middle_turn(25);
}

/// A run whose last turn took 35 ms and was billed for `billed_ms`; its wall
/// time was read 2 ms after that turn.
fn left_before_the_wall_was_read(billed_ms: u64) -> Times {
    let ms = Duration::from_millis;
    times_of(
        |zero| {
            vec![
                ClockRead::Start(zero),
                ClockRead::Billed(ms(1)),
                ClockRead::Leave(zero + ms(1)),
                ClockRead::Waited(ms(99)),
                ClockRead::Enter(zero + ms(100)),
                ClockRead::Billed(ms(billed_ms)),
                ClockRead::Leave(zero + ms(135)),
                ClockRead::Wall(zero + ms(137), ms(2)),
            ]
        },
        (136.0, 107.0, 1_000),
    )
}

#[test]
fn a_pause_that_was_not_billed_is_not_taken_off() {
    assert_eq!(left_before_the_wall_was_read(5).counted_ms(), 100.0);
}

#[test]
fn a_one_off_run_that_left_its_last_turn_did_not_park() {
    let times = left_before_the_wall_was_read(5);
    assert_eq!(times.turn_end(times.start), None);
}

#[test]
#[should_panic(expected = "counted only 100 ms before its last turn, but 125 ms were its own")]
fn a_wait_left_out_by_25_ms_fails() {
    left_before_the_wall_was_read(5).check_counted_least(Duration::from_millis(125));
}

#[test]
#[should_panic(expected = "billed 40ms for 35ms")]
fn a_turn_billed_for_longer_than_it_took_fails() {
    left_before_the_wall_was_read(40);
}

#[test]
#[should_panic(expected = "a wall time of 325 ms, but its turns and waits add up to 350 ms")]
fn a_wall_25_ms_too_short_fails_in_every_order() {
    read_times(650.0, 325.0, 250);
}

#[test]
#[should_panic(expected = "a wall time of 375 ms, but its turns and waits add up to 350 ms")]
fn a_wall_25_ms_too_long_fails_in_every_order() {
    read_times(650.0, 375.0, 5_000);
}

#[test]
fn a_turn_open_as_the_wait_began_counts_to_its_end() {
    let times = read_times(650.0, 350.0, 250);
    let at = |ms| times.start + Duration::from_millis(ms);
    let open = [20, 40, 305, 650].map(|ms| times.open_until(at(ms)));
    assert_eq!(open, [at(40), at(40), at(310), at(650)]);
}

#[test]
fn a_late_answer_does_not_count() {
    let (held, wait) = wait_with(|ms| ms[7] = 1_701);
    let times = times_with(&held, 1_502, 501.0);
    assert_eq!(
        held.check_uncounted(&times, &wait).unwrap_err(),
        "the answer took long"
    );
    let times = times_with(&held, 1_502, 1_001.0);
    assert_eq!(
        held.check_at_wall(&times, &wait).unwrap_err(),
        "the answer took long"
    );
}

#[test]
fn a_slow_last_turn_does_not_count() {
    let (held, wait) = wait_with(|_| {});
    let times = times_with(&held, 1_521, 520.0);
    assert_eq!(
        held.check_uncounted(&times, &wait).unwrap_err(),
        "the run's last turn was slow"
    );
    let times = times_with(&held, 1_521, 1_020.0);
    assert_eq!(
        held.check_at_wall(&times, &wait).unwrap_err(),
        "the run's last turn was slow"
    );
}

#[test]
#[should_panic(expected = "a duration of 730 ms")]
fn a_duration_30_ms_too_long_fails() {
    read_times(730.0, 350.0, 250);
}

#[test]
#[should_panic(expected = "a duration of 570 ms")]
fn a_duration_30_ms_too_short_fails() {
    read_times(570.0, 350.0, 250);
}

#[test]
#[should_panic(expected = "a wall time of 725 ms, 700 ms after")]
fn a_wall_longer_than_the_run_fails_in_every_order() {
    read_times(650.0, 725.0, 5_000);
}

#[test]
fn a_run_that_had_not_parked_does_not_count() {
    check_wrong_order(|ms| ms[2] = 101, "the run had not parked");
}

#[test]
fn a_core_taken_too_late_or_given_back_too_early_does_not_count() {
    check_wrong_order(|ms| ms[0] = 501, "the core was taken too late");
    check_wrong_order(|ms| ms[1] = 1_499, "the core was given back too early");
}

#[test]
fn a_wait_that_was_over_before_it_mattered_does_not_count() {
    check_wrong_order(|ms| ms[4] = 1_501, "the wait was over too early");
}

#[test]
fn a_message_queued_after_the_hold_does_not_count() {
    check_wrong_order(|ms| ms[3] = 2_001, "a message was queued too late");
}

#[test]
fn a_run_that_ended_before_the_core_was_taken_does_not_count() {
    check_wrong_order(|ms| ms[7] = 99, "the run ended before the wait");
}

#[test]
#[should_panic(expected = "ended while another held the only core")]
fn a_run_that_ended_during_its_wait_for_the_core_fails() {
    let (held, wait) = wait_with(|ms| ms[7] = 1_499);
    held.proves(&wait).ok();
}

/// Checks a failed end at `at` ms of a run submitted at 0 and aborted at 500 ms.
fn check_end(error: RunError, wall_time_ms: f64, at: u64) {
    let zero = Instant::now();
    let failure = FailureOutput {
        wall_time_ms,
        error,
        stdout: Vec::new(),
        stderr: Vec::new(),
        duration_ms: 0.0,
        cpu_time_ms: 0.0,
        bridge_calls: Vec::new(),
    };
    MayEnd {
        at_wall: Some((zero, 1_000)),
        aborted: Some(zero + Duration::from_millis(500)),
        ..Default::default()
    }
    .check::<()>(&Err(failure), zero + Duration::from_millis(at));
}

#[test]
#[should_panic(expected = "the run ended only 5s later")]
fn a_run_that_goes_on_after_five_seconds_fails() {
    let from = Instant::now();
    Ended(from + LATE).soon_after(from);
}

#[test]
#[should_panic(expected = "the run ended only 5s later")]
fn an_abort_answered_after_five_seconds_fails() {
    check_end(RunError::Aborted, 400.0, 5_500);
}

#[test]
fn a_right_end_passes_in_every_order() {
    check_end(RunError::Aborted, 400.0, 501);
    check_end(RunError::WallTimeout, 1_000.0, 1_001);
}

#[test]
#[should_panic(expected = "wrong end: Aborted")]
fn an_abort_before_it_was_sent_fails() {
    check_end(RunError::Aborted, 400.0, 499);
}

#[test]
#[should_panic(expected = "wrong end: WallTimeout")]
fn a_wall_timeout_before_the_limit_fails() {
    check_end(RunError::WallTimeout, 1_000.0, 999);
}

#[test]
#[should_panic(expected = "wrong end: WallTimeout, wall 970 ms")]
fn a_wall_timeout_with_wall_left_fails() {
    check_end(RunError::WallTimeout, 970.0, 1_500);
}

#[test]
#[should_panic(expected = "wrong end: CpuTimeout")]
fn an_end_nothing_allows_fails() {
    check_end(RunError::CpuTimeout, 1_000.0, 1_500);
}

#[test]
#[should_panic(expected = "succeeded, which nothing allows")]
fn a_success_nothing_allows_fails() {
    MayEnd::default().check(&Ok(()), Instant::now());
}

#[test]
#[should_panic(expected = "counted 250 ms before a turn, past a wall limit of 225 ms")]
fn more_than_the_wall_limit_fails_in_every_order() {
    read_times(650.0, 350.0, 225);
}

#[test]
fn a_slow_first_turn_does_not_count() {
    let (held, wait) = wait_with(|_| {});
    let slow = |wall_ms| Times {
        first_end: held.began - Duration::from_millis(80),
        ..times_with(&held, 1_502, wall_ms)
    };
    assert_eq!(
        held.check_uncounted(&slow(501.0), &wait).unwrap_err(),
        "the run's first turn was slow"
    );
    assert_eq!(
        held.check_at_wall(&slow(1_001.0), &wait).unwrap_err(),
        "the run's first turn was slow"
    );
}

#[test]
fn a_short_wait_does_not_count() {
    let (held, wait) = wait_with(|ms| ms[4] = 1_011);
    let times = times_with(&held, 1_502, 1_012.0);
    assert_eq!(
        held.check_uncounted(&times, &wait).unwrap_err(),
        "the wait was short"
    );
}

#[test]
fn attempts_go_on_until_one_counts() {
    let mut made = 0;
    until_in_order(|| {
        made += 1;
        again_if(made < 20, "too early")
    });
    assert_eq!(made, 20);
}

#[test]
#[should_panic(expected = "none of 20 attempts counted")]
fn a_test_without_an_attempt_that_counts_fails() {
    until_in_order(|| Err("never".to_string()));
}
