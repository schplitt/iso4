//! The instance loop: a warm instance as one unit on the core loops,
//! serving its queue of calls, suspended runs, deadlines, completions, and
//! the taint sweep, one turn at a time.
#![expect(
    clippy::expect_used,
    reason = "not yet reworked: expect() still stands in for returned errors"
)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::errors::{failure, reason_error, termination_or};
use crate::link::{Addr, HostLink, Inbound, LinkError, Outbound};
use crate::prefix::PrefixData;
use crate::types::{self, MemberId};
use crate::v8::bridge::{install_prefix_bridge_placeholders, BridgeCallLog, StubSlots};
use crate::v8::cores::WarmEvents;
use crate::v8::guard::{GuardTarget, InstanceGuard};
use crate::v8::isolate::{
    create_instance_core_announced, elapsed_ms, finish_reading, idle_settle_after, memory_reading,
    set_soft_line, settle_heap, LogBuffers, ReasonCell, SharedCore, TerminationReason,
};
use crate::v8::runloop::{
    announce_start, begin_call, boundary_close, boundary_deadline, conclude_grace_wall,
    counted_wall_ms, earliest_timer, end_error, end_turn, enter_turn, grace_wall_instant,
    handle_loop_event, instance_tainted, leave_turn, next_deadline, queued_failure,
    stream_idle_turn, wall_before_event, CallPhaseCtx, LoopEvent, NotAnnounced, RunEntry, RunFacts,
    RunPhase, RunState, ScanOutcome, Step, TablePtr,
};
use crate::v8::runtable::RunCallState;
use crate::v8::streams::{close_out_streams, close_run_streams, out_idle_deadline};
use crate::v8::timers::{timer_turn, TimerTable};
use crate::v8::{
    alloc_run_token, CallJob, CallOutcome, CpuBudget, FailureOutput, GraceReport, GraceStatus,
    InstanceLoad, OomRecord, OomRun, OomRunLabel, OutStreamTable, Output, PendingWork, PrefixSpec,
    ResetCause, RoutedEvent, RunError, RunEvent, RunIo, RunTable, StreamTable,
};

// ── The instance loop ────────────────────────────────────────────────────────

/// One suspended run on the instance loop.
struct LiveRun {
    rs: LiveState,
    member: MemberId,
    job: Box<CallJob>,
    /// A sweep answered it: none of its JS runs again, and its end message
    /// concludes it without a second answer.
    answered: bool,
}

/// A suspended run's state, moved between loop threads with its unit.
struct LiveState(RunState);

impl std::ops::Deref for LiveState {
    type Target = RunState;
    fn deref(&self) -> &RunState {
        &self.0
    }
}

impl std::ops::DerefMut for LiveState {
    fn deref_mut(&mut self) -> &mut RunState {
        &mut self.0
    }
}

/// Finish one run: stamp its telemetry, close its streams, drop its table
/// entry, then release it and answer the host (`finish_job`).
fn conclude_run(
    isolate: &mut v8::Isolate,
    run_table: &RunTable,
    mut live: LiveRun,
    mut result: Result<Output, FailureOutput>,
    tainted: bool,
) {
    let cpu_time_ms = live.rs.cpu_budget.elapsed_ms_precise();
    let wall_time_ms = counted_wall_ms(&live.rs);
    let records = live
        .rs
        .bridge_log
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .finalize(elapsed_ms(live.rs.start));
    match &mut result {
        Ok(output) => {
            output.cpu_time_ms = cpu_time_ms;
            output.wall_time_ms = wall_time_ms;
            output.bridge_calls = records;
        }
        Err(f) => {
            f.cpu_time_ms = cpu_time_ms;
            f.wall_time_ms = wall_time_ms;
            f.bridge_calls = records;
        }
    }
    close_run_streams(live.rs.0.streams.0);
    close_out_streams(live.rs.0.out_streams.0, "run ended");
    run_table.runs.borrow_mut().remove(&live.rs.token);
    run_table.call_concluded.set(true);
    // Between turns: nothing may carry an unconsumed terminate into later work.
    isolate.cancel_terminate_execution();
    let (finish, tainted) = finish_reading(isolate, live.rs.finish_memory, tainted);
    let outcome = CallOutcome {
        result,
        tainted,
        memory_bytes: Some(finish.memory),
        prefix_failed: false,
        started: true,
        swept: false,
    };
    finish_job(&mut live.job, live.rs.link.take(), outcome);
}

/// Conclude a job through [`finish_run`], its release hook as the
/// bookkeeping.
pub fn finish_job(job: &mut CallJob, link: Option<Arc<dyn HostLink>>, outcome: CallOutcome) {
    drop(job.place.take());
    let run_id = job.epilogue.map(|e| e.run_id).unwrap_or(0);
    if !job.announced {
        if let Some(link) = &link {
            link.withdraw_started(Addr::Run(run_id));
        }
    }
    let msg = link
        .as_ref()
        .map(|_| completion_message(&outcome.result, outcome.memory_bytes, outcome.prefix_failed));
    let release = job.release.take();
    finish_run(link.as_deref(), run_id, msg, || {
        if let Some(release) = release {
            release(outcome);
        }
    });
}

/// A call that ended before it touched its instance, which stays good.
fn unstarted_outcome(failure: FailureOutput) -> CallOutcome {
    CallOutcome {
        result: Err(failure),
        tainted: false,
        memory_bytes: None,
        prefix_failed: false,
        started: false,
        swept: true,
    }
}

/// Answer a job that never started with `failure`.
fn refuse_job(job: &mut CallJob, failure: FailureOutput, prefix_failed: bool) {
    drop(job.place.take());
    let link = job.io.link();
    let outcome = CallOutcome {
        result: Err(failure),
        tainted: true,
        memory_bytes: Some(0),
        prefix_failed,
        started: false,
        swept: false,
    };
    finish_job(job, link, outcome);
}

/// A job dropped unanswered (its instance ended with it queued) still
/// answers, so its caller and the registry's in-flight count never hang.
impl Drop for CallJob {
    fn drop(&mut self) {
        if self.release.is_some() {
            let link = self.io.link();
            finish_job(self, link, dead_instance_outcome());
        }
    }
}

pub(crate) fn dead_instance_outcome() -> CallOutcome {
    CallOutcome {
        result: Err(FailureOutput {
            error: RunError::Internal("warm instance ended before completing the call".to_string()),
            stdout: Vec::new(),
            stderr: Vec::new(),
            duration_ms: 0.0,
            wall_time_ms: 0.0,
            cpu_time_ms: 0.0,
            bridge_calls: Vec::new(),
        }),
        tainted: true,
        memory_bytes: Some(0),
        prefix_failed: false,
        started: true,
        swept: false,
    }
}

/// Conclude a run: the frontend drops its route, the registry bookkeeping
/// runs (the instance is back before the host can see the answer), then the
/// completion goes out.
pub fn finish_run(
    link: Option<&dyn HostLink>,
    run_id: u32,
    msg: Option<Outbound>,
    release: impl FnOnce(),
) {
    if let Some(link) = link {
        link.finished(Addr::Run(run_id));
    }
    release();
    if let (Some(link), Some(msg)) = (link, msg) {
        send_completion(link, run_id, msg);
    }
}

/// A run's completion as the host receives it: the final `Result`, or the
/// `RunComplete` when the early Result already went out during grace.
pub fn completion_message(
    result: &Result<Output, FailureOutput>,
    memory_bytes: Option<u64>,
    prefix_stage: bool,
) -> Outbound {
    match result {
        Ok(output) => match &output.background {
            Some(bg) if bg.early_result_sent => Outbound::RunComplete { report: bg.clone() },
            _ => Outbound::Result {
                completion: types::RunCompletion::Success(types::RunSuccessPayload {
                    exports: output.exports.clone(),
                    skipped_exports: output.skipped_exports.clone(),
                    stdout: output.stdout.clone(),
                    stderr: output.stderr.clone(),
                    duration_ms: output.duration_ms,
                    wall_time_ms: output.wall_time_ms,
                    cpu_time_ms: output.cpu_time_ms,
                    bridge_calls: output.bridge_calls.clone(),
                    memory_bytes,
                    background_flags: 0,
                }),
            },
        },
        Err(failure) => Outbound::Result {
            completion: types::RunCompletion::Failure(types::RunFailurePayload {
                error: types::RunErrorPayload {
                    prefix_stage,
                    ..failure.error.to_payload()
                },
                stdout: failure.stdout.clone(),
                stderr: failure.stderr.clone(),
                duration_ms: failure.duration_ms,
                wall_time_ms: failure.wall_time_ms,
                cpu_time_ms: failure.cpu_time_ms,
                bridge_calls: failure.bridge_calls.clone(),
                memory_bytes,
            }),
        },
    }
}

/// Send a completion, substituting a minimal one when the host cannot carry
/// it: a guest-authored oversized rejection message (or an unbounded record
/// list under `maxBridgeCalls: 0`) costs its telemetry, never the answer.
/// Other failures are logged: the run's own events report the dead host.
pub fn send_completion(link: &dyn HostLink, run_id: u32, msg: Outbound) {
    let report_status = match &msg {
        Outbound::RunComplete { report } => Some(report.status),
        _ => None,
    };
    let outcome = match link.send(Addr::Run(run_id), msg) {
        Err(LinkError::TooLarge(detail)) if report_status.is_none() => {
            crate::log!(
                "[iso4-v8] Result for run {run_id} too large to send ({detail}) — \
                 replacing it with ERR_INTERNAL"
            );
            // stdout/stderr are dropped too: unbounded, and this payload has
            // to be small by construction.
            let completion = types::RunCompletion::Failure(types::RunFailurePayload::bare(
                RunError::Internal(format!(
                    "the run's result was too large to send to the host ({detail}). \
                     A thrown error's message, stack and properties are reported \
                     verbatim, so a very large one cannot be delivered."
                ))
                .to_payload(),
            ));
            link.send(Addr::Run(run_id), Outbound::Result { completion })
        }
        Err(LinkError::TooLarge(detail)) => {
            crate::log!(
                "[iso4-v8] RunComplete for run {run_id} too large to send ({detail}) — \
                 substituting a minimal report"
            );
            let report = GraceReport {
                status: report_status.unwrap_or(GraceStatus::Settled),
                duration_ms: 0.0,
                wall_time_ms: 0.0,
                cpu_time_ms: 0.0,
                stdout: Vec::new(),
                stderr: Vec::new(),
                bridge_calls: Vec::new(),
                error: Some((
                    "Error".to_string(),
                    "the grace report was too large to send; its telemetry was dropped".to_string(),
                )),
                early_result_sent: true,
            };
            link.send(Addr::Run(run_id), Outbound::RunComplete { report })
        }
        other => other,
    };
    if let Err(e) = outcome {
        crate::log!("[iso4-v8] failed to send completion for run {run_id}: {e}");
    }
}

/// The multi-run loop's deadline heap: `(deadline, run token)`, nearest
/// first. Lazily deleted — an entry is stale when it no longer equals its
/// run's [`next_deadline`]. Each turn re-queues the owner plus at most one
/// entry per touched run, so the heap grows with turns, never with timer calls.
type DeadlineHeap = std::collections::BinaryHeap<std::cmp::Reverse<(std::time::Instant, u64)>>;

/// A warm instance during one turn: its isolate locked by this thread.
struct Turn<'a> {
    isolate: &'a mut v8::Isolate,
    context: &'a v8::Global<v8::Context>,
    prefix_module: &'a v8::Global<v8::Module>,
    run_table: &'a RunTable,
    reason: &'a Arc<ReasonCell>,
    stub_slots: &'a mut StubSlots,
    guard: &'a InstanceGuard,
    warmup_logs_pending: &'a mut bool,
    last_culprit: &'a mut (MemberId, u32),
    oom: &'a OomRecord,
}

/// Every member's deadline heap. An empty one is reused for the next member.
#[derive(Default)]
struct Deadlines(Vec<(MemberId, DeadlineHeap)>);

impl Deadlines {
    fn push(&mut self, member: MemberId, at: std::time::Instant, token: u64) {
        let heaps = &mut self.0;
        let i = heaps
            .iter()
            .position(|h| h.0 == member)
            .or_else(|| heaps.iter().position(|h| h.1.is_empty()))
            .unwrap_or_else(|| {
                heaps.push((member, DeadlineHeap::new()));
                heaps.len() - 1
            });
        heaps[i].0 = member;
        heaps[i].1.push(std::cmp::Reverse((at, token)));
    }

    /// Take the nearest live deadline of `member` out, if it is due by `cutoff`.
    fn pop_due(
        &mut self,
        member: MemberId,
        live: &[LiveRun],
        cutoff: std::time::Instant,
    ) -> Option<(std::time::Instant, u64)> {
        let (_, heap) = self.0.iter_mut().find(|h| h.0 == member)?;
        let due = peek_valid_deadline(live, heap).filter(|(at, _)| *at <= cutoff)?;
        heap.pop();
        Some(due)
    }
}

/// The nearest live deadline, discarding stale heap tops on the way.
fn peek_valid_deadline(
    live: &[LiveRun],
    deadlines: &mut DeadlineHeap,
) -> Option<(std::time::Instant, u64)> {
    loop {
        let std::cmp::Reverse((at, token)) = *deadlines.peek()?;
        let valid = live
            .iter()
            .find(|l| l.rs.token == token)
            .is_some_and(|l| !l.answered && next_deadline(&l.rs) == Some(at));
        if valid {
            return Some((at, token));
        }
        deadlines.pop();
    }
}

/// Re-queue deadlines for runs whose timer set changed during the last
/// turn (see [`RunTable::timers_touched`]), one entry per run.
fn drain_touched_timers(table: &RunTable, live: &[LiveRun], deadlines: &mut Deadlines) {
    for token in std::mem::take(&mut *table.timers_touched.borrow_mut()) {
        if let Some(l) = live.iter().find(|l| l.rs.token == token && !l.answered) {
            if let Some(at) = next_deadline(&l.rs) {
                deadlines.push(l.member, at, token);
            }
        }
    }
}

/// Serve every deadline of `member` at or before `cutoff`: due TIMERS fire (a real
/// turn — guest JS, so taint can arise; `true` = tainted, caller sweeps
/// and returns), expired BOUNDARIES conclude their runs (no JS). A timer
/// tying with its run's boundary fires first.
///
/// The cutoff is what makes deadlines fire in ARRIVAL order rather than
/// processing order: the event paths pass the event's demux arrival stamp,
/// so a deadline concludes its run only once every event that arrived
/// before it has been delivered — a settling frame that reached the demux
/// in time is never beaten by the deadline just because the loop was busy —
/// while events arriving after the deadline cannot delay it. The idle path
/// (no message of the member) passes `now`: nothing arrived-but-undelivered
/// exists. Other members' deadlines wait for a turn of theirs: a message of
/// theirs that came first may still be waiting.
#[must_use]
fn sweep_expired_deadlines(
    t: &mut Turn<'_>,
    live: &mut Vec<LiveRun>,
    deadlines: &mut Deadlines,
    member: MemberId,
    cutoff: std::time::Instant,
) -> bool {
    while let Some((at, token)) = deadlines.pop_due(member, live, cutoff) {
        let idx = live
            .iter()
            .position(|l| l.rs.token == token)
            .expect("peek_valid_deadline checked liveness");
        // None of its code may start any more; its end message concludes it.
        if t.guard.host_gone(token) {
            continue;
        }
        // Which deadline surfaced: the run's earliest timer, or its
        // phase boundary.
        if earliest_timer(&live[idx].rs) == Some(at) {
            let mut l = live.swap_remove(idx);
            note_turn_owner(t, l.member, &l.job);
            // The wait ended at the timer's due instant, not its late fire.
            enter_turn(&mut l.rs, at);
            let outcome = {
                let facts = RunFacts {
                    call: Some(&l.job.call),
                    reason: t.reason,
                    guard: t.guard,
                    cancel_handle: t.guard.handle(),
                };
                let outcome = timer_turn(t.isolate, t.context, &facts, &mut l.rs);
                end_turn(t.isolate, &facts, &mut l.rs, outcome)
            };
            let tainted_now = instance_tainted(t.reason, t.isolate);
            match outcome {
                ScanOutcome::Finished(result) => {
                    conclude_run(t.isolate, t.run_table, l, *result, tainted_now);
                }
                ScanOutcome::Continue => {
                    if tainted_now {
                        // Bare terminate mid-turn: classify and conclude
                        // here (the event arm's rule).
                        let failure = l.rs.fail(reason_error(t.reason));
                        conclude_run(t.isolate, t.run_table, l, Err(failure), true);
                    } else {
                        leave_turn(&mut l.rs);
                        if let Some(next) = next_deadline(&l.rs) {
                            deadlines.push(member, next, token);
                        }
                        live.push(l);
                    }
                }
            }
            drain_touched_timers(t.run_table, live, deadlines);
            if tainted_now {
                return true;
            }
            continue;
        }
        let mut l = live.swap_remove(idx);
        if matches!(l.rs.phase, RunPhase::Grace(_)) {
            let now = std::time::Instant::now();
            // Whichever is due first; the idle allowance on a tie.
            let wall = grace_wall_instant(&l.rs).filter(|b| *b <= now);
            if let Some(d) =
                out_idle_deadline(&l.rs).filter(|d| *d <= now && wall.is_none_or(|b| *d <= b))
            {
                // Stream idle allowance: a real turn (guest cancel cleanup).
                note_turn_owner(t, l.member, &l.job);
                enter_turn(&mut l.rs, d);
                let outcome = {
                    let facts = RunFacts {
                        call: Some(&l.job.call),
                        reason: t.reason,
                        guard: t.guard,
                        cancel_handle: t.guard.handle(),
                    };
                    let outcome = stream_idle_turn(t.isolate, t.context, &facts, &mut l.rs);
                    end_turn(t.isolate, &facts, &mut l.rs, outcome)
                };
                let tainted_now = instance_tainted(t.reason, t.isolate);
                match outcome {
                    ScanOutcome::Finished(result) => {
                        conclude_run(t.isolate, t.run_table, l, *result, tainted_now);
                    }
                    ScanOutcome::Continue => {
                        if tainted_now {
                            let failure = l.rs.fail(reason_error(t.reason));
                            conclude_run(t.isolate, t.run_table, l, Err(failure), true);
                        } else {
                            leave_turn(&mut l.rs);
                            if let Some(next) = next_deadline(&l.rs) {
                                deadlines.push(member, next, token);
                            }
                            live.push(l);
                        }
                    }
                }
                drain_touched_timers(t.run_table, live, deadlines);
                if tainted_now {
                    return true;
                }
                continue;
            }
            // waitUntil wall: bookkeeping — the phase may stay open for
            // streams.
            if let Some(b) = wall {
                // Counted grace time reaches its cap exactly here.
                note_turn_owner(t, l.member, &l.job);
                enter_turn(&mut l.rs, b);
                match conclude_grace_wall(&mut l.rs) {
                    Some(output) => {
                        conclude_run(t.isolate, t.run_table, l, Ok(output), false);
                    }
                    None => {
                        leave_turn(&mut l.rs);
                        if let Some(next) = next_deadline(&l.rs) {
                            deadlines.push(member, next, token);
                        }
                        live.push(l);
                    }
                }
                continue;
            }
            // Stale entry (activity moved the deadline): requeue.
            if let Some(next) = next_deadline(&l.rs) {
                deadlines.push(member, next, token);
            }
            live.push(l);
            continue;
        }
        // Counted wall reaches its cap exactly at the boundary instant.
        note_turn_owner(t, l.member, &l.job);
        enter_turn(&mut l.rs, at);
        let result = boundary_deadline(&mut l.rs);
        conclude_run(t.isolate, t.run_table, l, result, false);
    }
    false
}

/// A warm instance as the core loops hold it: its one ordered channel
/// (jobs, run-tagged events and the registry's Retire), and its isolate
/// once the first job created it. One loop thread at a time runs its turns.
pub struct WarmBody {
    events: WarmEvents,
    prefix: Arc<PrefixData>,
    hard_memory_mb: u32,
    brand_key: String,
    load: Arc<InstanceLoad>,
    stage: Stage,
    /// Jobs whose `Started` waits to leave the process.
    aside: Vec<Aside>,
    /// An isolate was disposed in a turn that kept the body.
    disposed: bool,
    /// What the last [`Self::look_ahead`] found, one entry per member.
    wants: Vec<Want>,
}

/// What a warm instance waits for on behalf of one member.
pub(super) struct Want {
    pub(super) member: MemberId,
    /// When what its next turn serves arrived or fell due.
    pub(super) ready: Option<std::time::Instant>,
    /// Its next deadline, not due yet.
    pub(super) later: Option<std::time::Instant>,
}

/// A job set aside at [`NotAnnounced::Queued`]: none of its code ran. It
/// keeps its first-turn place and what arrived for it.
pub(super) struct Aside {
    member: MemberId,
    token: u64,
    job: Box<CallJob>,
    held: Vec<RoutedEvent>,
}

enum Stage {
    /// Waiting for the first job, which creates the isolate.
    Unstarted,
    /// Warm-up failed: every job is answered with this failure.
    Failed {
        failure: FailureOutput,
        prefix_failed: bool,
    },
    Serving(Box<Serving>),
}

/// A started instance between turns.
struct Serving {
    live: Vec<LiveRun>,
    deadlines: Deadlines,
    /// Every member's next deadline after the last turn.
    due: Vec<(MemberId, std::time::Instant)>,
    retired: bool,
    /// Whether the current idle stretch has had its settle GC.
    settled: bool,
    /// Where the idle settle counts from: the last message, or the last
    /// turn that had runs in flight.
    idle_from: std::time::Instant,
    core: SharedCore,
}

impl WarmBody {
    pub fn new(
        events: WarmEvents,
        prefix: Arc<PrefixData>,
        hard_memory_mb: u32,
        brand_key: String,
        load: Arc<InstanceLoad>,
    ) -> Self {
        Self {
            events,
            prefix,
            hard_memory_mb,
            brand_key,
            load,
            stage: Stage::Unstarted,
            aside: Vec::new(),
            disposed: false,
            wants: Vec::new(),
        }
    }

    /// When the next message of `member` arrived; `None` when none waits.
    pub(super) fn next_at(&self, member: MemberId) -> Option<std::time::Instant> {
        self.events.next_at(member)
    }

    /// After a turn of `member` that parked until `at`: collect in
    /// [`Self::wants`] what the instance waits for. Returns whether any of it
    /// is ready for a turn. Without messages a Retire, the `closed` channel
    /// and the idle settle count for `member`.
    pub(super) fn look_ahead(
        &mut self,
        member: MemberId,
        at: Option<std::time::Instant>,
        closed: Option<std::time::Instant>,
    ) -> bool {
        let now = std::time::Instant::now();
        let wants = &mut self.wants;
        wants.clear();
        let mut add = |member, at| {
            let i = wants.iter().position(|w| w.member == member);
            let i = i.unwrap_or_else(|| {
                wants.push(Want {
                    member,
                    ready: None,
                    later: None,
                });
                wants.len() - 1
            });
            let w = &mut wants[i];
            let slot = if at <= now {
                &mut w.ready
            } else {
                &mut w.later
            };
            *slot = Some(slot.map_or(at, |old| old.min(at)));
        };
        let mut messages = false;
        let retire = self.events.each_next(|member, at| {
            messages = true;
            add(member, at.min(now));
        });
        if !messages {
            for at in [retire, closed].into_iter().flatten() {
                add(member, at.min(now));
            }
        }
        let due = match &self.stage {
            Stage::Serving(serving) => &serving.due[..],
            _ => &[],
        };
        for &(member, at) in due {
            add(member, at);
        }
        if let (true, Some(settle)) = (due.is_empty(), at) {
            add(member, settle);
        }
        self.wants.iter().any(|w| w.ready.is_some())
    }

    /// See [`Self::look_ahead`].
    pub(super) fn wants(&self) -> &[Want] {
        &self.wants
    }

    /// No message was taken out of the channel early.
    #[cfg(test)]
    pub(super) fn taken_none(&self) -> bool {
        self.events.taken_none()
    }

    /// The next message of `member` for the instance. Those of a job set aside
    /// stay with it; its end answers it, and [`Inbound::StartedOut`] makes it
    /// the next job.
    fn next_message(
        &mut self,
        member: MemberId,
    ) -> Result<RoutedEvent, crossbeam_channel::TryRecvError> {
        loop {
            let routed = self.events.try_recv(member)?;
            if !matches!(routed.event, RunEvent::Host(_)) {
                return Ok(routed);
            }
            let Some(i) = self.aside.iter().position(|a| a.token == routed.token) else {
                return Ok(routed);
            };
            if let Some(error) = end_error(&routed.event) {
                let mut a = self.aside.swap_remove(i);
                let link = a.job.io.link();
                finish_job(&mut a.job, link, unstarted_outcome(queued_failure(error)));
            } else if matches!(routed.event, RunEvent::Host(Inbound::StartedOut)) {
                let Aside {
                    member,
                    token,
                    mut job,
                    held,
                } = self.aside.swap_remove(i);
                job.announced = true;
                self.events.put_back(member, held, routed.at);
                return Ok(RoutedEvent {
                    token,
                    event: RunEvent::Job(job),
                    at: routed.at,
                    member,
                });
            } else {
                self.aside[i].held.push(routed);
            }
        }
    }

    /// Answer every job set aside: its instance is over.
    fn refuse_aside(&mut self) {
        for mut a in self.aside.drain(..) {
            let (failure, prefix_failed) = match &self.stage {
                Stage::Failed {
                    failure,
                    prefix_failed,
                } => (failure.clone(), *prefix_failed),
                Stage::Serving(serving) => {
                    let core = &serving.core;
                    let error = reset_error(&core.reason, core.last_culprit, a.member);
                    (queued_failure(error), false)
                }
                Stage::Unstarted => {
                    let error =
                        RunError::Internal("warm instance ended before the call".to_string());
                    (queued_failure(error), false)
                }
            };
            refuse_job(&mut a.job, failure, prefix_failed);
        }
    }

    /// Answer every job still in the channel or set aside that a Terminate
    /// or a lost connection ended, without starting it.
    pub(super) fn sweep_ended(&mut self) {
        for i in (0..self.aside.len()).rev() {
            if let Some(error) = self.events.take_end(self.aside[i].token) {
                let mut a = self.aside.swap_remove(i);
                let link = a.job.io.link();
                finish_job(&mut a.job, link, unstarted_outcome(queued_failure(error)));
            }
        }
        for (mut job, error) in self.events.take_ended() {
            let link = job.io.link();
            finish_job(&mut job, link, unstarted_outcome(queued_failure(error)));
        }
        // A parked run is answered now too; its end message stays for the
        // turn that concludes it without a second answer.
        let Stage::Serving(serving) = &mut self.stage else {
            return;
        };
        let answerable = |token: u64| {
            serving.live.iter().any(|l| {
                l.rs.token == token && !l.answered && !matches!(l.rs.phase, RunPhase::Grace(_))
            })
        };
        for (token, error, at, first) in self.events.take_before_end(answerable) {
            let l = serving
                .live
                .iter_mut()
                .find(|l| l.rs.token == token)
                .expect("answerable checked it");
            l.answered = true;
            let outcome = CallOutcome {
                result: Err(l.rs.fail_parked(error, Some(at), first)),
                tainted: false,
                memory_bytes: None,
                prefix_failed: false,
                started: true,
                swept: true,
            };
            let link = l.rs.link.take();
            finish_job(&mut l.job, link, outcome);
        }
    }

    /// Whether a turn since the last call disposed of an isolate.
    pub(super) fn take_disposal(&mut self) -> bool {
        std::mem::take(&mut self.disposed)
    }

    /// The engine's number for its prefix.
    pub(super) fn alias(&self) -> u64 {
        self.prefix.id
    }

    /// The isolate was created and kept: dropping the body disposes it.
    pub(super) fn had_isolate(&self) -> bool {
        matches!(self.stage, Stage::Serving(_))
    }

    /// One turn for `member`: take one message of it, or serve its due
    /// deadlines or the idle settle. `Park` carries the next time-based wake.
    pub(super) fn turn(&mut self, member: MemberId) -> Step {
        let step = self.take_turn(member);
        if matches!(step, Step::Done) || matches!(self.stage, Stage::Failed { .. }) {
            self.refuse_aside();
        }
        step
    }

    fn take_turn(&mut self, member: MemberId) -> Step {
        match &mut self.stage {
            Stage::Unstarted => self.start(member),
            Stage::Failed {
                failure,
                prefix_failed,
            } => {
                // Answer every run that joined this instance the same way
                // until the registry drops the handle and the channel closes.
                loop {
                    match self.events.try_recv_any() {
                        Ok(routed) => {
                            if let RunEvent::Job(mut job) = routed.event {
                                refuse_job(&mut job, failure.clone(), *prefix_failed);
                            }
                        }
                        Err(crossbeam_channel::TryRecvError::Empty) => return Step::Park(None),
                        Err(crossbeam_channel::TryRecvError::Disconnected) => return Step::Done,
                    }
                }
            }
            Stage::Serving(serving) => {
                if serving.live.is_empty() && serving.retired && self.aside.is_empty() {
                    return Step::Done;
                }
                let received = self.next_message(member);
                let Stage::Serving(serving) = &mut self.stage else {
                    unreachable!("matched above");
                };
                serving.turn(
                    member,
                    received,
                    &self.events,
                    &self.prefix,
                    &self.load,
                    &mut self.aside,
                )
            }
        }
    }

    /// The first job creates the isolate on this thread, shares it and
    /// starts the job. A creation failure is that call's result.
    fn start(&mut self, member: MemberId) -> Step {
        let (token, mut first_job, at) = match self.next_message(member) {
            Ok(RoutedEvent {
                token,
                event: RunEvent::Job(job),
                at,
                ..
            }) => (token, job, at),
            // Evicted before ever serving.
            Ok(RoutedEvent {
                event: RunEvent::Retire,
                ..
            }) => return Step::Done,
            // Late: its call was answered without starting the instance.
            Ok(_) => return Step::Park(None),
            Err(crossbeam_channel::TryRecvError::Empty) => return Step::Park(None),
            Err(crossbeam_channel::TryRecvError::Disconnected) => return Step::Done,
        };
        let mut disposed = false;
        let link = first_job.io.link();
        let epilogue = first_job.epilogue;
        let mut not_announced = None;
        let mut announce = || {
            announce_start(link.as_deref(), epilogue, &mut first_job.announced)
                .map(|()| drop(first_job.place.take()))
                .map_err(|e| {
                    not_announced = Some(e);
                    RunError::Internal("no prefix code ran".to_string())
                })
        };
        let prefix = &self.prefix;
        let spec = PrefixSpec {
            code: &prefix.code,
            filename: prefix.filename.as_deref().unwrap_or("<prefix>"),
            globals: &prefix.globals,
            code_cache: prefix.code_cache.get().map(|c| &c[..]),
        };
        let created = create_instance_core_announced(
            spec,
            &prefix.declared_imports,
            self.hard_memory_mb,
            OomRunLabel {
                prefix_id: Some(prefix.id),
                run: OomRun::ColdStart(epilogue.map(|e| e.run_id).unwrap_or(0)),
            },
            // Host-type descriptors deserialized in the instance — call args,
            // bridge responses, the cold-start replay of stored data globals —
            // rehydrate only when stamped with this key.
            Some(self.brand_key.clone()),
            &mut announce,
        )
        .map_err(|f| {
            // Only the prefix's own, repeatable failures mark it broken;
            // the warm-up budget and the heap cap depend on load.
            let prefix_failed = matches!(
                f.error,
                RunError::RuntimeError(_)
                    | RunError::ModuleNotFound(_)
                    | RunError::Import(_)
                    | RunError::PrefixBridgeCall(_)
                    | RunError::PrefixDidNotSettle(_)
            );
            (f, prefix_failed)
        })
        .and_then(|mut core| {
            set_soft_line(&mut core.isolate, prefix.heap.soft_memory_mb);
            core.into_shared().map_err(|detail| {
                // `into_shared` disposed of the isolate.
                disposed = true;
                let f = failure(
                    RunError::Internal(detail),
                    &LogBuffers::default(),
                    std::time::Instant::now(),
                );
                (f, false)
            })
        });
        self.disposed = disposed || not_announced.is_some();
        // No prefix code ran: the instance stays unstarted for the next call.
        match not_announced {
            Some(NotAnnounced::HostGone(error)) => {
                let outcome = unstarted_outcome(queued_failure(error));
                finish_job(&mut first_job, link, outcome);
                return Step::Park(None);
            }
            Some(NotAnnounced::Queued) => {
                self.aside.push(Aside {
                    member,
                    token,
                    job: first_job,
                    held: Vec::new(),
                });
                return Step::Park(None);
            }
            None => {}
        }
        self.load.clear_starting();
        let core = match created {
            Ok(core) => core,
            Err((mut failure, prefix_failed)) => {
                refuse_job(&mut first_job, failure.clone(), prefix_failed);
                // The output is the first call's alone, also if its host is gone.
                failure.stdout.clear();
                failure.stderr.clear();
                self.stage = Stage::Failed {
                    failure,
                    prefix_failed,
                };
                return Step::Park(None);
            }
        };
        let mut serving = Box::new(Serving {
            live: Vec::new(),
            deadlines: Deadlines::default(),
            due: Vec::new(),
            retired: false,
            settled: false,
            idle_from: std::time::Instant::now(),
            core,
        });
        let routed = RoutedEvent {
            token,
            event: RunEvent::Job(first_job),
            at,
            member,
        };
        let step = serving.turn(
            member,
            Ok(routed),
            &self.events,
            &self.prefix,
            &self.load,
            &mut self.aside,
        );
        self.stage = Stage::Serving(serving);
        step
    }
}

impl Serving {
    /// One turn of `member` under the isolate's lock: serve `received`, or a
    /// due deadline or idle settle when it had no message. `Park` carries the
    /// next time-based wake.
    fn turn(
        &mut self,
        member: MemberId,
        received: Result<RoutedEvent, crossbeam_channel::TryRecvError>,
        events: &WarmEvents,
        prefix: &PrefixData,
        load: &InstanceLoad,
        aside: &mut Vec<Aside>,
    ) -> Step {
        let busy = received.is_ok() || !self.live.is_empty();
        if received.is_ok() {
            self.settled = false;
        }
        let Serving {
            live,
            deadlines,
            due,
            retired,
            settled,
            idle_from,
            core,
        } = self;
        let (done, next) = {
            let mut locker = core.isolate.lock();
            core.alloc_state.relocked();
            crate::native::request_code_install(&mut locker);
            let mut t = Turn {
                isolate: &mut locker,
                context: &core.context,
                prefix_module: &core.prefix_module,
                run_table: &core.run_table,
                reason: &core.reason,
                stub_slots: &mut core.stub_slots,
                guard: &core.guard,
                warmup_logs_pending: &mut core.warmup_logs_pending,
                last_culprit: &mut core.last_culprit,
                oom: &core.oom,
            };
            t.oom.set_run(OomRun::None);
            let done = serve_message(
                &mut t, live, deadlines, events, prefix, load, member, received, retired, settled,
                *idle_from, aside,
            );
            t.guard
                .retain_ended(|token| live.iter().any(|l| l.rs.token == token));
            // After the replies: the cache then holds the code the calls compiled.
            // Reading the memory can set the reason after `done` was decided.
            if busy
                && !done
                && live.is_empty()
                && t.run_table.call_concluded.get()
                && !instance_tainted(t.reason, t.isolate)
                && prefix.code_cache.get().is_none()
            {
                v8::scope!(let scope, &mut *t.isolate);
                let context = v8::Local::new(scope, t.context);
                let scope = &mut v8::ContextScope::new(scope, context);
                let module = v8::Local::new(scope, t.prefix_module);
                if let Some(cache) = module.get_unbound_module_script(scope).create_code_cache() {
                    prefix.code_cache.set(Box::from(&cache[..])).ok();
                }
            }
            due.clear();
            for (member, heap) in &mut deadlines.0 {
                due.extend(peek_valid_deadline(live, heap).map(|(at, _)| (*member, at)));
            }
            let next = due.iter().map(|(_, at)| *at).min();
            // Nothing carries into the next turn, which may run elsewhere.
            t.run_table.current_token.set(0);
            t.oom.set_run(OomRun::None);
            (done, next)
        };
        if busy {
            self.idle_from = std::time::Instant::now();
        }
        if done || (self.live.is_empty() && self.retired && aside.is_empty()) {
            return Step::Done;
        }
        // Nothing pending and the last run's garbage still held: wake once
        // to settle the heap, then park until a message.
        Step::Park(next.or_else(|| {
            (self.live.is_empty() && !self.settled)
                .then(idle_settle_after)
                .flatten()
                .map(|after| self.idle_from + after)
        }))
    }
}

/// Serve one message of `member`, or what is due when it had none. Returns
/// whether the instance is done: the taint path, or the channel closed.
///
/// Deadlines fire in ARRIVAL order, not processing order (see
/// [`sweep_expired_deadlines`]): each delivered event first concludes its
/// member's deadlines that expired before it arrived, and a turn without a
/// message concludes the member's expired as of now. The demux enqueues a
/// run's job before it can route any of that run's frames, so its member's
/// order guarantees a run is live before its events are delivered: an event
/// whose token is not live is LATE (its run concluded), never early.
///
/// On the taint path — a turn interrupted mid-JS — the turn owner fails with
/// its classified error and every other in-flight run fails with
/// `ERR_INSTANCE_RESET` carrying the cause class and, inside the culprit's
/// member, its wire run id. The instance dies with it.
#[allow(
    clippy::too_many_arguments,
    reason = "the turn's state, borrowed piecewise"
)]
fn serve_message(
    t: &mut Turn<'_>,
    live: &mut Vec<LiveRun>,
    deadlines: &mut Deadlines,
    events: &WarmEvents,
    prefix: &PrefixData,
    load: &InstanceLoad,
    member: MemberId,
    received: Result<RoutedEvent, crossbeam_channel::TryRecvError>,
    retired: &mut bool,
    settled: &mut bool,
    idle_from: std::time::Instant,
    aside: &mut Vec<Aside>,
) -> bool {
    match received {
        Err(crossbeam_channel::TryRecvError::Empty) if live.is_empty() => {
            let due = !*settled
                && !events.waiting()
                && idle_settle_after()
                    .is_some_and(|after| idle_from + after <= std::time::Instant::now());
            if !due {
                return false;
            }
            *settled = true;
            settle_heap(t.isolate);
            // The settle GC fired the near-heap callback: the raise is spent
            // and a terminate is pending, so this instance must not serve again.
            if t.reason.get().is_some() {
                load.mark_retired();
                // No run caused it: jobs that raced in name no culprit.
                t.last_culprit.1 = 0;
                taint_sweep(t, live, events);
                return true;
            }
            load.publish_settled_memory(memory_reading(t.isolate).memory);
        }
        Err(crossbeam_channel::TryRecvError::Empty) => {
            // No message of the member waits, so nothing arrived-but-undelivered
            // can beat its due deadlines.
            if sweep_expired_deadlines(t, live, deadlines, member, std::time::Instant::now()) {
                taint_sweep(t, live, events);
                return true;
            }
        }
        Err(crossbeam_channel::TryRecvError::Disconnected) => {
            // Every sender is gone. The handle's Retire precedes its own
            // sender dropping, so runs still live here mean a panicked
            // feeder dropped its routes without the usual connection-lost
            // delivery. Nothing can ever wake them: fail them cleanly
            // instead of stranding them.
            while let Some(mut l) = live.pop() {
                let result = boundary_close(
                    &mut l.rs,
                    io::Error::new(io::ErrorKind::BrokenPipe, "demux gone"),
                );
                conclude_run(t.isolate, t.run_table, l, result, false);
            }
            return true;
        }
        Ok(RoutedEvent {
            event: RunEvent::Retire,
            ..
        }) => {
            *retired = true;
        }
        Ok(RoutedEvent {
            token,
            event: RunEvent::Job(msg),
            at,
            ..
        }) => {
            // Deadlines/timers due before this job arrived fire first —
            // overdue work beats admitting new runs.
            if sweep_expired_deadlines(t, live, deadlines, member, at)
                || dispatch_job(
                    t,
                    &prefix.globals,
                    &prefix.declared_imports,
                    live,
                    deadlines,
                    member,
                    msg,
                    |job| {
                        aside.push(Aside {
                            member,
                            token,
                            job,
                            held: Vec::new(),
                        })
                    },
                )
            {
                taint_sweep(t, live, events);
                return true;
            }
        }
        Ok(RoutedEvent {
            token, event, at, ..
        }) => {
            // Deadlines that expired BEFORE this event arrived precede
            // it; anything later must not delay it (or be delayed by
            // it).
            if sweep_expired_deadlines(t, live, deadlines, member, at) {
                taint_sweep(t, live, events);
                return true;
            }
            let Some(idx) = live.iter().position(|l| l.rs.token == token) else {
                // Its member's FIFO + the demux's job-before-frames order make this
                // LATE by construction: the run concluded while the
                // event sat in the queue. Discard like the demux's own
                // late-frame rule, but loudly.
                match &event {
                    RunEvent::Host(msg) => {
                        crate::log!("[iso4-v8] discarding late {msg} (run already concluded)")
                    }
                    RunEvent::Job(_) | RunEvent::Retire => {}
                }
                return false;
            };
            // What came before the end of its connection is not run any more.
            let end = matches!(&event, RunEvent::Host(Inbound::ConnectionLost { .. }));
            if !end && !live[idx].answered && t.guard.host_gone(token) {
                return false;
            }
            let mut l = live.swap_remove(idx);
            if l.answered {
                // Its end message: conclude it without running its JS.
                let failure = l.rs.fail(RunError::Aborted);
                conclude_run(t.isolate, t.run_table, l, Err(failure), false);
                return false;
            }
            let event = match event {
                RunEvent::Host(Inbound::ConnectionLost { detail }) => {
                    LoopEvent::SourceClosed(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        detail.unwrap_or_else(|| "connection closed".to_string()),
                    ))
                }
                RunEvent::Host(msg) => LoopEvent::Host(msg),
                RunEvent::Job(_) | RunEvent::Retire => unreachable!("consumed above"),
            };
            note_turn_owner(t, l.member, &l.job);
            // The deadline as the heap knows it; a change during this
            // turn (settle → grace, a timer armed/fired/cleared)
            // re-queues below. Captured before the wait is folded.
            let queued_deadline = next_deadline(&l.rs);
            if let Some(b) = wall_before_event(&l.rs, at) {
                // Counted wall reaches its cap before this event arrived.
                enter_turn(&mut l.rs, b);
                let concluded = if matches!(l.rs.phase, RunPhase::Grace(_)) {
                    conclude_grace_wall(&mut l.rs).map(Ok)
                } else {
                    Some(boundary_deadline(&mut l.rs))
                };
                if let Some(result) = concluded {
                    conclude_run(t.isolate, t.run_table, l, result, false);
                    drain_touched_timers(t.run_table, live, deadlines);
                    return false;
                }
                leave_turn(&mut l.rs);
            }
            // The wait ended when the event ARRIVED; the delivery lag
            // (a wait for a core included) was the loop's, not this run's.
            enter_turn(&mut l.rs, at);
            let outcome = {
                let facts = RunFacts {
                    call: Some(&l.job.call),
                    reason: t.reason,
                    guard: t.guard,
                    cancel_handle: t.guard.handle(),
                };
                handle_loop_event(t.isolate, t.context, &facts, &mut l.rs, event)
            };
            let tainted_now = instance_tainted(t.reason, t.isolate);
            match outcome {
                Some(result) => {
                    conclude_run(t.isolate, t.run_table, l, result, tainted_now);
                }
                None => {
                    if tainted_now {
                        // Bare terminate mid-turn (a routed abort landed
                        // while this run's own turn ran): the owner is
                        // still live — classify and conclude it here.
                        let failure = l.rs.fail(reason_error(t.reason));
                        conclude_run(t.isolate, t.run_table, l, Err(failure), true);
                    } else {
                        leave_turn(&mut l.rs);
                        let current = next_deadline(&l.rs);
                        if current != queued_deadline {
                            if let Some(at) = current {
                                deadlines.push(member, at, token);
                            }
                        }
                        live.push(l);
                    }
                }
            }
            drain_touched_timers(t.run_table, live, deadlines);
            if tainted_now {
                taint_sweep(t, live, events);
                return true;
            }
        }
    }
    false
}

/// Start one job on the instance. Returns whether the instance came out of
/// the dispatch tainted (mid-JS interruption during the start turn). A job
/// that suspends is pushed onto `live` with its boundary deadline (if any)
/// queued on `deadlines`; one whose `Started` has to wait goes to `set_aside`.
#[allow(
    clippy::too_many_arguments,
    reason = "the turn's state, borrowed piecewise"
)]
fn dispatch_job(
    t: &mut Turn<'_>,
    prefix_globals: &[types::HostGlobalDef],
    imports: &[types::ImportBinding],
    live: &mut Vec<LiveRun>,
    deadlines: &mut Deadlines,
    member: MemberId,
    mut job: Box<CallJob>,
    set_aside: impl FnOnce(Box<CallJob>),
) -> bool {
    let link = job.io.link();
    match announce_start(link.as_deref(), job.epilogue, &mut job.announced) {
        Ok(()) => {}
        Err(NotAnnounced::Queued) => {
            set_aside(job);
            return false;
        }
        Err(NotAnnounced::HostGone(error)) => {
            let outcome = unstarted_outcome(queued_failure(error));
            finish_job(&mut job, link, outcome);
            return false;
        }
    }
    // Its wait for a first turn ends here.
    drop(job.place.take());
    if let Some(slot) = &job.ctl_slot {
        let mut slot = slot.lock().unwrap_or_else(|p| p.into_inner());
        slot.fill(t.guard.ctl(), job.token);
    }
    // The first call waits here for the whole evaluation.
    if t.guard.host_gone(job.token) {
        // What the prefix printed is this call's, so nobody gets it now.
        if std::mem::take(t.warmup_logs_pending) {
            t.run_table.setup_logs.take();
        }
        let error = RunError::Internal("the host is gone".to_string());
        finish_job(&mut job, link, unstarted_outcome(queued_failure(error)));
        return false;
    }
    note_turn_owner(t, member, &job);

    // Jobs interleave. The reason cell may only be reset while nothing else
    // is in flight; when runs are live it is guaranteed clear (a set reason
    // ends the instance).
    if live.is_empty() {
        t.reason.reset();
    }
    let token = if job.token != 0 {
        job.token
    } else {
        alloc_run_token()
    };
    let start = std::time::Instant::now();
    let cpu_budget = Arc::new(CpuBudget::new());
    let bridge_log: Arc<Mutex<BridgeCallLog>> = Arc::new(Mutex::new(BridgeCallLog::default()));

    // The run's table entry (see run_call_on_core — the same prelude).
    let entry = RunCallState::new(
        job.limits.max_stdout_bytes,
        job.limits.max_stderr_bytes,
        Arc::clone(&job.observer),
        Addr::Run(job.epilogue.map_or(0, |e| e.run_id)),
    );
    if *t.warmup_logs_pending {
        *t.warmup_logs_pending = false;
        let mut setup = t.run_table.setup_logs.borrow_mut();
        let mut logs = entry.logs.borrow_mut();
        logs.stdout = std::mem::take(&mut setup.stdout);
        logs.stderr = std::mem::take(&mut setup.stderr);
        logs.stdout_bytes = std::mem::take(&mut setup.stdout_bytes);
        logs.stderr_bytes = std::mem::take(&mut setup.stderr_bytes);
    }
    let logs_ptr: *const RefCell<LogBuffers> = std::ptr::addr_of!(*entry.logs);
    let pending_ptr: *const PendingWork = std::ptr::addr_of!(*entry.pending);
    let streams_ptr: *const StreamTable = std::ptr::addr_of!(*entry.streams);
    let out_streams_ptr: *const OutStreamTable = std::ptr::addr_of!(*entry.out_streams);
    let timers_ptr: *const RefCell<TimerTable> = std::ptr::addr_of!(*entry.timers);
    t.run_table.runs.borrow_mut().insert(token, entry);

    // Guard up before anything touches the retained context.
    t.guard.set_for(
        GuardTarget {
            budget: Arc::clone(&cpu_budget),
            cpu_cap_ms: job.limits.cpu_time_ms,
            wall_deadline: (job.limits.wall_time_ms > 0)
                .then(|| start + Duration::from_millis(job.limits.wall_time_ms as u64)),
        },
        token,
    );

    let placeholder_result = {
        v8::scope!(let scope, &mut *t.isolate);
        let context = v8::Local::new(scope, t.context);
        let scope = &mut v8::ContextScope::new(scope, context);
        install_prefix_bridge_placeholders(scope, prefix_globals, imports)
    };
    let cancel_handle = t.guard.handle().clone();
    let table: *const RunTable = t.run_table;
    let started = match placeholder_result {
        Err(error) => {
            t.guard.clear();
            let f = failure(
                termination_or(t.reason, error),
                // SAFETY: the entry inserted into `t.run_table` above stays until
                // `conclude_run` removes it; its `logs` Box keeps this address.
                &unsafe { &*logs_ptr }.borrow(),
                start,
            );
            Err(f)
        }
        Ok(()) => {
            let io = std::mem::replace(&mut job.io, RunIo::None);
            let mut ctx = CallPhaseCtx {
                token,
                table,
                limits: &job.limits,
                globals: &job.globals,
                imports,
                io,
                call_id_counter: Arc::clone(&job.call_id_counter),
                call: Some(&job.call),
                start,
                cpu_budget: &cpu_budget,
                bridge_log: &bridge_log,
                reason: t.reason,
                logs: logs_ptr,
                pending: pending_ptr,
                streams: streams_ptr,
                out_streams: out_streams_ptr,
                timers: timers_ptr,
                epilogue: job.epilogue,
                announced: job.announced,
                cancel_handle: &cancel_handle,
            };
            Ok(begin_call(
                t.isolate,
                t.context,
                RunEntry::Prefix(t.prefix_module),
                t.stub_slots,
                t.guard,
                &mut ctx,
            ))
        }
    };

    let tainted_now = instance_tainted(t.reason, t.isolate);
    match started {
        Err(f) => {
            let l = LiveRun {
                rs: LiveState(RunState {
                    token,
                    table: TablePtr(table),
                    limits: job.limits,
                    start,
                    epilogue: job.epilogue,
                    source: None,
                    link: job.io.link(),
                    announced: job.announced,
                    set_aside: false,
                    cpu_budget,
                    bridge_log,
                    bridge_error: Arc::new(OnceLock::new()),
                    resolvers: Arc::new(Mutex::new(HashMap::new())),
                    logs: TablePtr(logs_ptr),
                    pending: TablePtr(pending_ptr),
                    streams: TablePtr(streams_ptr),
                    out_streams: TablePtr(out_streams_ptr),
                    timers: TablePtr(timers_ptr),
                    phase: RunPhase::Starting,
                    counted: Duration::ZERO,
                    parked_at: start,
                    turn_began: (start, start),
                    backlog_from: start,
                    turn_entered: Some(start),
                    finish_memory: None,
                }),
                member,
                job,
                answered: false,
            };
            conclude_run(t.isolate, t.run_table, l, Err(f), tainted_now);
        }
        Ok((rs, outcome)) => {
            let l = LiveRun {
                rs: LiveState(rs),
                member,
                job,
                answered: false,
            };
            match outcome {
                ScanOutcome::Finished(result) => {
                    conclude_run(t.isolate, t.run_table, l, *result, tainted_now);
                }
                ScanOutcome::Continue => {
                    if tainted_now {
                        let f = l.rs.fail(reason_error(t.reason));
                        conclude_run(t.isolate, t.run_table, l, Err(f), true);
                    } else {
                        // Covers a settling run's wall deadline, a run that
                        // entered grace within its start turn, and any
                        // timer the start turn armed.
                        if let Some(at) = next_deadline(&l.rs) {
                            deadlines.push(member, at, l.rs.token);
                        }
                        live.push(l);
                    }
                }
            }
        }
    }
    // A start turn can touch a co-resident's timers like any other turn.
    drain_touched_timers(t.run_table, live, deadlines);
    tainted_now
}

/// The taint path: every other in-flight run on the instance fails with
/// `ERR_INSTANCE_RESET` (see [`reset_error`]), and queued jobs that never started are failed loudly.
/// The caller returns afterwards; the instance dies with it.
fn taint_sweep(t: &mut Turn<'_>, live: &mut Vec<LiveRun>, events: &WarmEvents) {
    // The culprit was concluded by the caller before the sweep, so it is
    // the one run NOT in `live`; it is in `last_culprit`.
    let culprit = *t.last_culprit;
    let error = |victim| reset_error(t.reason, culprit, victim);
    for l in live.drain(..) {
        let f = l.rs.fail(error(l.member));
        conclude_run(t.isolate, t.run_table, l, Err(f), true);
    }
    // Jobs already queued but never started: answer them instead of letting
    // their callers hang on a dropped channel. Queued events belong to runs
    // failed above (or concluded earlier) — dropped with the instance.
    while let Ok(routed) = events.try_recv_any() {
        let RunEvent::Job(mut job) = routed.event else {
            continue;
        };
        let f = failure(
            error(routed.member),
            &LogBuffers::default(),
            std::time::Instant::now(),
        );
        refuse_job(&mut job, f, false);
    }
}

/// What a dying instance answers a run of `victim` that did not end it with.
/// Run ids are unique within one member: the culprit's is 0 for the others.
fn reset_error(reason: &ReasonCell, culprit: (MemberId, u32), victim: MemberId) -> RunError {
    let cause = match reason.get() {
        Some(TerminationReason::Cpu) => ResetCause::Cpu,
        Some(TerminationReason::Memory) => ResetCause::Memory,
        Some(TerminationReason::Wall) => ResetCause::Wall,
        Some(TerminationReason::Import(_)) => ResetCause::Unsupported,
        Some(TerminationReason::Abort) | None => ResetCause::Abort,
    };
    RunError::InstanceReset {
        cause,
        culprit_run_id: if culprit.0 == victim { culprit.1 } else { 0 },
    }
}

/// A turn starts for `job`: record it as the sweep culprit and as the run
/// executing in the isolate.
fn note_turn_owner(t: &mut Turn<'_>, member: MemberId, job: &CallJob) {
    let run_id = job.epilogue.map(|e| e.run_id).unwrap_or(0);
    *t.last_culprit = (member, run_id);
    t.oom.set_run(OomRun::Run(run_id));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::NoopObserver;
    use crate::testval::{self, TestValue};
    use crate::v8::create_instance_core;
    use crate::v8::Limits;

    #[test]
    fn code_cache_waits_for_a_concluded_call_and_no_live_runs() {
        crate::v8::init_platform();
        let prefix = PrefixData {
            id: 0,
            code: "export async function slow() {
                       await new Promise(resolve => setTimeout(resolve, 60000));
                   }
                   export function fast() { return 1 }"
                .to_string(),
            filename: None,
            hash: [0; 16],
            heap: Default::default(),
            globals: Vec::new(),
            declared_globals: Vec::new(),
            declared_imports: Vec::new(),
            code_cache: OnceLock::new(),
        };
        let core = create_instance_core(
            PrefixSpec {
                code: &prefix.code,
                filename: "<prefix>",
                globals: &[],
                code_cache: None,
            },
            &[],
            0,
            OomRunLabel {
                prefix_id: Some(prefix.id),
                run: OomRun::None,
            },
            None,
        )
        .expect("evaluate prefix")
        .into_shared()
        .expect("share the isolate");
        let now = std::time::Instant::now();
        let mut serving = Serving {
            live: Vec::new(),
            deadlines: Deadlines::default(),
            due: Vec::new(),
            retired: false,
            settled: false,
            idle_from: now,
            core,
        };
        let (_sender, receiver) = crossbeam_channel::unbounded();
        let events = WarmEvents::new(receiver);
        let load = InstanceLoad::new();
        let mut turn = |event: RoutedEvent| {
            serving.turn(
                event.member,
                Ok(event),
                &events,
                &prefix,
                &load,
                &mut Vec::new(),
            )
        };
        let late = || RunEvent::Host(Inbound::ConnectionLost { detail: None });

        // A busy turn with no live or concluded call exercises call_concluded.
        let _ = turn(RoutedEvent::new(0, late()));
        assert!(prefix.code_cache.get().is_none());

        let (done_tx, done_rx) = crossbeam_channel::unbounded();
        let job = |export_path: &str| {
            let tx = done_tx.clone();
            let token = alloc_run_token();
            RoutedEvent::new(
                token,
                RunEvent::Job(Box::new(CallJob {
                    token,
                    limits: Limits {
                        wall_time_ms: 120_000,
                        ..Limits::default()
                    },
                    globals: Vec::new(),
                    io: RunIo::None,
                    observer: Arc::new(NoopObserver),
                    call_id_counter: Arc::default(),
                    call: types::CallSpec {
                        export_path: export_path.to_string(),
                        args_blob: testval::to_blob(&TestValue::Array(Vec::new())),
                    },
                    epilogue: None,
                    release: Some(Box::new(move |outcome| {
                        tx.send(outcome).ok();
                    })),
                    announced: false,
                    ctl_slot: None,
                    place: None,
                })),
            )
        };

        let _ = turn(job("slow"));
        let Step::Park(Some(due)) = turn(job("fast")) else {
            panic!("the slow call should still be waiting for its timer");
        };
        let fast = done_rx.try_recv().expect("fast call concluded");
        let fast = fast.result.expect("fast call succeeded");
        assert_eq!(testval::from_blob(&fast.exports), TestValue::Number(1.0));
        assert!(prefix.code_cache.get().is_none());

        // The arrival stamp makes the timer due without a real-time wait.
        let _ = turn(RoutedEvent {
            token: 0,
            event: late(),
            at: due,
            member: MemberId([0; 16]),
        });
        assert!(done_rx
            .try_recv()
            .expect("slow call concluded")
            .result
            .is_ok());
        assert!(prefix.code_cache.get().is_some());
    }
}
