//! The core loops: `cores` threads share one ready queue of one-off runs.
//! A thread takes the next run, locks its isolate, runs one turn and parks
//! the run until an event, a deadline or a closed channel wakes it.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Instant;

use crate::v8::runloop::{OneoffRun, RoutedEvent, Step};

/// One-offs that may wait for their first turn before new ones are refused
/// with `ERR_CAPACITY_CPU`.
pub const MAX_WAITING: usize = 1024;

/// The loop threads and their shared queue. Never shut down: the threads
/// hold it for the process's life.
pub struct Loops {
    state: Mutex<State>,
    /// Loop threads wait here for a ready run.
    ready: Condvar,
    /// The timer thread waits here for an earlier deadline.
    timer: Condvar,
    max_waiting: usize,
}

struct State {
    /// Runs back from a wait: served before `fresh`.
    returning: VecDeque<Box<OneoffRun>>,
    /// Runs waiting for their first turn.
    fresh: VecDeque<Box<OneoffRun>>,
    /// Runs in `fresh` plus reserved places not yet submitted.
    waiting: usize,
    parked: HashMap<u64, Parked>,
    /// Parked deadlines by run token; an entry is live only while it equals
    /// its run's `Parked::at`.
    deadlines: BinaryHeap<Reverse<(Instant, u64)>>,
}

struct Parked {
    run: Box<OneoffRun>,
    at: Option<Instant>,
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
    pub fn submit(mut self, run: OneoffRun) {
        let loops = self.loops.take().expect("a ticket is submitted once");
        run.wake_on(&loops);
        let mut st = loops.lock();
        st.fresh.push_back(Box::new(run));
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

/// The process's loops: `cores` threads, started once after V8.
pub fn global() -> Arc<Loops> {
    static LOOPS: OnceLock<Arc<Loops>> = OnceLock::new();
    Arc::clone(LOOPS.get_or_init(|| {
        crate::v8::init_platform();
        Loops::start(crate::v8::core_count(), MAX_WAITING)
    }))
}

impl Loops {
    /// Start `threads` loop threads and the timer thread. V8 must be
    /// initialized first: a thread that locks an isolate must be created
    /// after `V8::initialize`.
    pub fn start(threads: usize, max_waiting: usize) -> Arc<Self> {
        let loops = Arc::new(Self {
            state: Mutex::new(State {
                returning: VecDeque::new(),
                fresh: VecDeque::new(),
                waiting: 0,
                parked: HashMap::new(),
                deadlines: BinaryHeap::new(),
            }),
            ready: Condvar::new(),
            timer: Condvar::new(),
            max_waiting,
        });
        for i in 0..threads.max(1) {
            let me = Arc::clone(&loops);
            std::thread::Builder::new()
                .name(format!("iso4-core-{i}"))
                .spawn(move || me.serve())
                .expect("spawn core loop thread");
        }
        let me = Arc::clone(&loops);
        std::thread::Builder::new()
            .name("iso4-core-timer".to_string())
            .spawn(move || me.time())
            .expect("spawn core timer thread");
        loops
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Count one more run waiting for its first turn; `None` once
    /// `max_waiting` wait.
    pub fn reserve(self: &Arc<Self>) -> Option<Ticket> {
        let mut st = self.lock();
        if st.waiting >= self.max_waiting {
            return None;
        }
        st.waiting += 1;
        Some(Ticket {
            loops: Some(Arc::clone(self)),
        })
    }

    /// Requeue `token` if it is parked; a run that is queued or in a turn
    /// sees the news when it next parks.
    fn wake(&self, token: u64) {
        let mut st = self.lock();
        if let Some(p) = st.parked.remove(&token) {
            st.returning.push_back(p.run);
            self.ready.notify_one();
        }
    }

    fn park(&self, run: Box<OneoffRun>, at: Option<Instant>) {
        let mut st = self.lock();
        // Under the lock: a send or close after this check finds the run parked.
        if run.has_news() || at.is_some_and(|at| at <= Instant::now()) {
            st.returning.push_back(run);
            self.ready.notify_one();
            return;
        }
        let token = run.token();
        // Past twice the parked runs plus 1024 entries, keep one live entry per
        // parked run: the heap stays O(parked) and compaction amortized O(1).
        if st.deadlines.len() > 2 * st.parked.len() + 1024 {
            let State {
                deadlines, parked, ..
            } = &mut *st;
            let mut kept = HashSet::new();
            deadlines.retain(|&Reverse((at, t))| {
                parked.get(&t).is_some_and(|p| p.at == Some(at)) && kept.insert(t)
            });
        }
        if let Some(at) = at {
            let earlier = st.deadlines.peek().is_none_or(|Reverse((e, _))| at < *e);
            st.deadlines.push(Reverse((at, token)));
            if earlier {
                self.timer.notify_one();
            }
        }
        st.parked.insert(token, Parked { run, at });
    }

    fn serve(self: Arc<Self>) {
        loop {
            let mut run = {
                let mut st = self.lock();
                loop {
                    if let Some(run) = st.returning.pop_front() {
                        break run;
                    }
                    if let Some(run) = st.fresh.pop_front() {
                        st.waiting -= 1;
                        break run;
                    }
                    st = self.ready.wait(st).unwrap_or_else(|p| p.into_inner());
                }
            };
            match run.turn() {
                Step::Park(at) => self.park(run, at),
                Step::Done => drop(run),
            }
        }
    }

    fn time(self: Arc<Self>) {
        let mut st = self.lock();
        loop {
            let now = Instant::now();
            while let Some(&Reverse((at, token))) = st.deadlines.peek() {
                if at > now {
                    break;
                }
                st.deadlines.pop();
                if st.parked.get(&token).is_some_and(|p| p.at == Some(at)) {
                    let p = st.parked.remove(&token).expect("checked above");
                    st.returning.push_back(p.run);
                    self.ready.notify_one();
                }
            }
            st = match st.deadlines.peek() {
                Some(&Reverse((at, _))) => {
                    self.timer
                        .wait_timeout(st, at.saturating_duration_since(now))
                        .unwrap_or_else(|p| p.into_inner())
                        .0
                }
                None => self.timer.wait(st).unwrap_or_else(|p| p.into_inner()),
            };
        }
    }
}

// ── A one-off run's event channel ───────────────────────────────────────────

/// Where the senders of one run's channel find the run once it is queued.
#[derive(Default)]
struct WakeCell {
    target: OnceLock<(Weak<Loops>, u64)>,
    /// When the last sender went.
    closed_at: OnceLock<Instant>,
}

impl WakeCell {
    fn wake(&self) {
        if let Some((loops, token)) = self.target.get() {
            if let Some(loops) = loops.upgrade() {
                loops.wake(*token);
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
        if self.tx.send(event).is_ok() {
            self.close.0.wake();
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
    use crate::link::{Inbound, NoopObserver, Outbound};
    use crate::testval::TestValue as WireValue;
    use crate::types::{HostGlobalDef, TerminateMode};
    use crate::v8::testsupport::{bridge_resp_ok, get_default, test_io, TestHost};
    use crate::v8::{init_platform, FailureOutput, Limits, OneoffRun, Output, RunError, RunIo};

    type Ended = (Result<Output, FailureOutput>, Option<u64>, Instant);

    const WAIT: Duration = Duration::from_secs(30);

    fn loops(threads: usize, max_waiting: usize) -> Arc<Loops> {
        init_platform();
        Loops::start(threads, max_waiting)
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
            Arc::new(NoopObserver),
            None,
            None,
            Box::new(move |result, memory| {
                tx.send((result, memory, Instant::now())).ok();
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
        (submit(loops, code, limits, io), host)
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

    fn expect_cpu_kill(done: &crossbeam_channel::Receiver<Ended>) -> Instant {
        let (result, _, at) = done
            .recv_timeout(WAIT)
            .expect("the hog ends at its CPU limit");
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
    fn an_abort_while_queued_for_a_first_turn_ends_the_run_before_it_starts() {
        let loops = loops(1, MAX_WAITING);
        let hog = start_hog(&loops, 400);
        let (queued, host) = submit_io(&loops, "export default await myTool()", limits(5_000));
        host.send(Inbound::Terminate {
            mode: TerminateMode::Soft,
        });
        expect_cpu_kill(&hog);
        let (result, memory, _) = queued.recv_timeout(WAIT).unwrap();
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

    #[test]
    fn an_abort_while_parked_lands_once_the_run_gets_a_core() {
        let loops = loops(1, MAX_WAITING);
        let (parked, host) = submit_io(&loops, "export default await myTool()", limits(5_000));
        call_id(&host);
        let hog = start_hog(&loops, 400);
        host.send(Inbound::Terminate {
            mode: TerminateMode::Soft,
        });
        let hog_end = expect_cpu_kill(&hog);
        let (result, _, at) = parked.recv_timeout(WAIT).unwrap();
        assert!(at >= hog_end, "the abort ran without a core");
        let failure = result.unwrap_err();
        assert!(
            matches!(failure.error, RunError::Aborted),
            "{:?}",
            failure.error
        );
    }

    #[test]
    fn runs_are_refused_once_max_waiting_wait_for_a_first_turn() {
        let loops = loops(1, 2);
        let hog = start_hog(&loops, 300);
        let first = submit(&loops, "export default 1", limits(5_000), RunIo::None);
        let second = submit(&loops, "export default 2", limits(5_000), RunIo::None);
        assert!(
            loops.reserve().is_none(),
            "a third waiting run must be refused"
        );
        expect_cpu_kill(&hog);
        ok(first.recv_timeout(WAIT).unwrap());
        ok(second.recv_timeout(WAIT).unwrap());
        let ticket = loops.reserve().expect("room again once the runs started");
        drop(ticket);
        assert!(loops.reserve().is_some());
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
                Box::new(|_, _| {}),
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
    fn a_dropped_ticket_frees_its_place() {
        let loops = loops(1, 1);
        let ticket = loops.reserve().expect("room");
        assert!(loops.reserve().is_none());
        drop(ticket);
        assert!(loops.reserve().is_some());
    }

    #[test]
    fn returning_runs_go_before_new_ones() {
        let loops = loops(1, MAX_WAITING);
        let (returning, host) = submit_io(&loops, "export default await myTool()", limits(5_000));
        let id = call_id(&host);
        let hog = start_hog(&loops, 300);
        // Queued first, while the hog holds the only core.
        let fresh = submit(&loops, "export default 2", limits(5_000), RunIo::None);
        host.send(bridge_resp_ok(id, &WireValue::Number(1.0)));
        expect_cpu_kill(&hog);
        let returned_at = returning.recv_timeout(WAIT).unwrap().2;
        let fresh_at = fresh.recv_timeout(WAIT).unwrap().2;
        assert!(
            returned_at < fresh_at,
            "the new run went before the returning one"
        );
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
            "fresh runs did not start in arrival order"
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
}
