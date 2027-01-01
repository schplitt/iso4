//! The run loop: entry points, run I/O, the turn loop that drives one run,
//! and output assembly.
#![expect(
    clippy::expect_used,
    reason = "not yet reworked: expect() still stands in for returned errors"
)]

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::atomic::AtomicU32;
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::blob;
use crate::errors::{codec_error_to_run_error, failure, reason_error, termination_or};
use crate::link::{Addr, HostLink, Inbound, Observer, Outbound};
use crate::types;
use crate::types::{HostGlobalDef, ImportBinding};
#[cfg(test)]
use crate::v8::bridge::install_prefix_bridge_placeholders;
use crate::v8::bridge::{
    collect_import_handles, host_bridge_error_from_rejection, host_bridge_error_to_v8,
    install_bridge_globals, invoke_requested_call, owned_bridge_error, public_record_name,
    serialize_call_result, BridgeCallLog, BridgeStubSpec, PendingResolver, PendingResolvers,
    StubSlots, BRIDGE_DISPATCH_GLOBAL,
};
use crate::v8::cores::OneoffReceiver;
use crate::v8::exceptions::{
    error_message_from_value, error_name_from_value, exception_fields, exception_message,
    exception_name, exception_stack, runtime_error_from_value, syntax_error,
};
use crate::v8::globals::install_value_globals;
use crate::v8::guard::{GuardTarget, InstanceGuard};
#[cfg(test)]
use crate::v8::init_platform;
use crate::v8::isolate::{
    elapsed_ms, heap_check, memory_reading, new_capped_isolate, LogBuffers, MemoryReading,
    NearHeapData, ReasonCell, TerminationReason,
};
use crate::v8::modules::{
    extract_module_exports, install_resolver, module_resolver_callback, take_resolver,
    ResolverContext,
};
use crate::v8::oom_label::{OomRecord, OomRun, OomRunLabel};
use crate::v8::runtable::{install_cped_rider, Asked, RunCallState};
use crate::v8::streams::{
    cancel_all_out_streams, cancel_out_stream, close_out_streams, close_run_streams,
    deliver_stream_frame, drive_out_streams, note_out_activity, note_out_credit, out_idle_deadline,
    out_streams_open, set_brought_by, stream_frame_asked, OutTableState, StreamTableState,
};
use crate::v8::timers::{timer_turn, TimerTable};
use crate::v8::{
    alloc_run_token, CpuBudget, FailureOutput, GuardCtl, Limits, OutStreamTable, PendingWork,
    RunError, RunTable, RuntimeErrorData, StreamTable,
};
#[cfg(test)]
use crate::v8::{create_instance_core, InstanceCore, PrefixSpec};

// ── Output types ─────────────────────────────────────────────────────────────

/// The result of a successful JavaScript execution.
#[derive(Debug)]
pub struct Output {
    /// All exports as **one** V8 serialization blob holding a plain
    /// `{ name: value }` object. The `default` export (if any) appears as the
    /// `"default"` key alongside named exports. An empty module produces a
    /// blob holding `{}`.
    ///
    /// When the run carried a `call`, this is the called function's
    /// return value instead — still exactly one blob; the host knows which it
    /// asked for.
    pub exports: Vec<u8>,

    /// Export names absent from `exports` because their value cannot cross
    /// the boundary (a function, an unresolved Promise, or a value whose
    /// serialization failed). Never fatal; reported so nothing is
    /// silently hidden. Always empty for a call run.
    pub skipped_exports: Vec<String>,

    /// Lines written to console.log / console.debug / console.info.
    pub stdout: Vec<String>,

    /// Lines written to console.warn / console.error.
    pub stderr: Vec<String>,

    /// Wall-clock time from start of execution to result, in milliseconds
    /// with microsecond resolution (three decimal places).
    pub duration_ms: f64,

    /// The run's own logic time: execution plus async waits, each wait
    /// counted until its answer arrived — engine time (turns for co-resident
    /// runs, delivery backlog) is excluded. `cpu ≤ wall ≤ duration`.
    pub wall_time_ms: f64,

    /// Active V8 execution time (bridge waits excluded), in milliseconds
    /// with microsecond resolution.
    pub cpu_time_ms: f64,

    /// The `waitUntil` epilogue's outcome, when the run registered
    /// background work and `limits.grace_ms` allowed a grace phase. `None`
    /// for every run that registered nothing — the common case, which pays
    /// nothing.
    pub background: Option<GraceReport>,

    /// One record per bridge call the sandbox attempted, in attempt order —
    /// including attempts blocked Rust-side (limit exceeded, oversized
    /// payload, function arguments) that never reached the host.
    pub bridge_calls: Vec<types::BridgeCallRecord>,
}

// ── waitUntil ─────────────────────────────────────────────────

/// How a `waitUntil` grace phase ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraceStatus {
    /// Every registered promise settled (fulfilled) within the budget.
    Settled,
    /// The grace budget (wall at a turn boundary, or the CPU guard mid-turn),
    /// another error of the run, a host `Terminate` or a reset of the shared
    /// instance cut the work short.
    Truncated,
    /// At least one registered promise rejected; the rest were driven to
    /// completion. A normal outcome — the code finished via its error path.
    Failed,
}

/// Telemetry of one grace phase, carried on the `RunComplete` frame.
#[derive(Debug, Clone)]
pub struct GraceReport {
    pub status: GraceStatus,
    /// Wall time of the grace phase (after the Result shipped), ms.
    pub duration_ms: f64,
    /// Counted grace logic time — see `Output::wall_time_ms`.
    pub wall_time_ms: f64,
    /// Active V8 execution time during grace, ms.
    pub cpu_time_ms: f64,
    /// Console lines written during grace (the run's own lines already
    /// shipped on the Result).
    pub stdout: Vec<String>,
    pub stderr: Vec<String>,
    /// Bridge calls attempted during grace.
    pub bridge_calls: Vec<types::BridgeCallRecord>,
    /// `name`/`message` of the first rejection when `status == Failed`, or of
    /// the fatal error that ended a truncated phase, when one is recorded.
    pub error: Option<(String, String)>,
    /// Whether the early Result was sent by the run flow. Always true on
    /// the session paths; false only in direct-API use without a link or
    /// epilogue spec (tests), where grace ran before returning.
    pub early_result_sent: bool,
}

/// Per-run identity the run flow needs to write the early Result frame
/// itself. Passed per run: an argument on the one-off path, on `CallJob`
/// for warm calls. `None` (direct API, tests) means grace runs in hold
/// mode: work is driven before the run returns.
#[derive(Clone, Copy)]
pub struct EpilogueSpec {
    /// The run's wire id, echoed on the early Result and the RunComplete.
    pub run_id: u32,
    /// Whether the early Result reports `memoryBytes`.
    pub report_memory: bool,
}

// ── Entry point ──────────────────────────────────────────────────────────────

/// Execute a sandboxed run and return the full output.
///
/// `globals` is the list of declared host globals, each tagged by how it is
/// installed natively (`HostGlobalDef`): bridge stubs send `BridgeCall`s on
/// the run's link and suspend until the matching `BridgeResponse` arrives on
/// its events; string/data globals are evaluated/materialised in-isolate and
/// need no host. Pass `RunIo::None` when no global installs a bridge stub.
#[cfg(test)]
#[allow(clippy::too_many_arguments, reason = "mirrors execute_with_io")]
pub fn execute(
    code: &str,
    filename: Option<&str>,
    limits: Limits,
    globals: &[HostGlobalDef],
    imports: &[ImportBinding],
    io: RunIo,
    call_id_counter: Arc<AtomicU32>,
    call: Option<&types::CallSpec>,
) -> Result<Output, FailureOutput> {
    execute_with_io(
        code,
        filename,
        limits,
        globals,
        imports,
        io,
        0,
        call_id_counter,
        call,
        None,
        Arc::new(crate::link::NoopObserver),
        None,
        None,
    )
    .0
}

/// `execute` with an explicit run I/O mode, on the process's core loops.
/// `token` is the run's table token (0 = allocate one); pass the token the
/// run's handle carries, or mid-turn aborts never land. `epilogue` is `None`
/// for hold mode. Also returns the run's memory bytes.
#[cfg(test)]
#[allow(
    clippy::too_many_arguments,
    reason = "one run's parts, as the callers hold them"
)]
pub fn execute_with_io(
    code: &str,
    filename: Option<&str>,
    limits: Limits,
    globals: &[HostGlobalDef],
    imports: &[ImportBinding],
    io: RunIo,
    token: u64,
    call_id_counter: Arc<AtomicU32>,
    call: Option<&types::CallSpec>,
    ctl_slot: Option<Arc<OnceLock<GuardCtl>>>,
    observer: Arc<dyn Observer>,
    epilogue: Option<EpilogueSpec>,
    brand_key: Option<String>,
) -> (Result<Output, FailureOutput>, u64) {
    init_platform();
    run_module(
        code,
        filename.unwrap_or("<iso4>"),
        limits,
        globals,
        imports,
        io,
        token,
        call_id_counter,
        call,
        ctl_slot,
        observer,
        epilogue,
        brand_key,
    )
}

/// Call an export of a prepared prefix on a fresh, throwaway instance.
///
/// The prefix source is evaluated into the fresh context first (under the
/// warm-up budget), then `globals` — all `HostGlobalDef::Bridge` stubs bound
/// to the run's link — overwrite the prefix-time placeholders, then
/// the call runs. String/data globals and shim wrappers are replayed from
/// `prefix.globals` and are not re-sent per run.
#[cfg(test)]
pub fn execute_with_prefix(
    prefix: PrefixSpec<'_>,
    limits: Limits,
    globals: &[HostGlobalDef],
    imports: &[ImportBinding],
    io: RunIo,
    call_id_counter: Arc<AtomicU32>,
    call: &types::CallSpec,
) -> Result<Output, FailureOutput> {
    init_platform();
    // Cold start of a warm-capable instance: warm-up (isolate boot + prefix
    // evaluation) runs under its own fixed budget, never the caller's limits
    // — a prefix that loops reports ERR_WARMUP_LIMIT, not the run's
    // timeout. The call itself then gets fresh guards from dispatch to
    // settle. The warm registry keeps the core alive between calls; this
    // one-shot wrapper drops it.
    let mut core = create_instance_core(
        prefix,
        imports,
        limits.hard_memory_mb,
        OomRunLabel::NONE,
        None,
    )?;
    run_call_on_core(
        &mut core,
        prefix.globals,
        limits,
        globals,
        imports,
        io,
        call_id_counter,
        call,
    )
    .result
}

/// One-off ESM run on the process's core loops, waited for: compile source
/// as a module, instantiate it, evaluate it, then inspect the module
/// namespace object for `default` and named exports (or the `call`'s return
/// value). Also returns the memory bytes read before the isolate drops.
#[cfg(test)]
#[allow(
    clippy::too_many_arguments,
    reason = "one run's parts, as the callers hold them"
)]
pub(super) fn run_module(
    code: &str,
    filename: &str,
    limits: Limits,
    globals: &[HostGlobalDef],
    imports: &[ImportBinding],
    io: RunIo,
    token: u64,
    call_id_counter: Arc<AtomicU32>,
    call: Option<&types::CallSpec>,
    ctl_slot: Option<Arc<OnceLock<GuardCtl>>>,
    observer: Arc<dyn Observer>,
    epilogue: Option<EpilogueSpec>,
    brand_key: Option<String>,
) -> (Result<Output, FailureOutput>, u64) {
    let (done_tx, done_rx) = crossbeam_channel::bounded(1);
    let run = OneoffRun::new(
        code.to_string(),
        filename.to_string(),
        limits,
        globals.to_vec(),
        imports.to_vec(),
        io,
        token,
        call_id_counter,
        call.map(|c| types::CallSpec {
            export_path: c.export_path.clone(),
            args_blob: c.args_blob.clone(),
        }),
        ctl_slot,
        observer,
        epilogue,
        brand_key,
        Box::new(move |result, memory, _| {
            done_tx.send((result, memory.unwrap_or(0))).ok();
            None
        }),
    );
    let loops = match crate::v8::cores::global() {
        Ok(loops) => loops,
        Err(e) => return (Err(queued_failure(RunError::Internal(e))), 0),
    };
    let ticket = match loops.reserve() {
        Ok(ticket) => ticket,
        Err(why) => return (Err(queued_failure(RunError::CapacityCpu(why))), 0),
    };
    ticket.submit(run);
    done_rx.recv().expect("the core loops finish every run")
}

// ── One-off runs on the core loops ───────────────────────────────────────────

/// Called once when a one-off is answered: the result, the memory read before
/// teardown (`None` when it never got an isolate or was answered without a
/// turn), and how it ended. When its isolate is not gone yet, the returned
/// [`OnFreed`] runs once it is.
pub type OnDone = Box<
    dyn FnOnce(Result<Output, FailureOutput>, Option<u64>, OneoffEnd) -> Option<OnFreed> + Send,
>;

/// How a one-off ended, beside its result.
pub struct OneoffEnd {
    /// An error ended it, also one that a sent Result keeps out of the result.
    /// Not set when its own limit, an abort or `import()` cut its background work.
    pub failed: bool,
    /// Its isolate is gone already.
    pub torn_down: bool,
}

/// Runs once an answered one-off's isolate is torn down.
pub type OnFreed = Box<dyn FnOnce() + Send>;

/// What a turn on the core loops left the run as.
pub(super) enum Step {
    /// Waiting: for an event, a closed channel, or this deadline.
    Park(Option<std::time::Instant>),
    /// Ended and answered.
    Done,
}

enum Turned {
    Park(Option<std::time::Instant>),
    Done {
        result: Box<Result<Output, FailureOutput>>,
        memory: u64,
        /// See [`OneoffEnd::failed`].
        failed: bool,
    },
}

/// A one-off run as the core loops hold it: its request until the first
/// turn, then its isolate and run state between turns.
pub struct OneoffRun {
    code: String,
    filename: String,
    limits: Limits,
    globals: Vec<HostGlobalDef>,
    imports: Vec<ImportBinding>,
    call: Option<types::CallSpec>,
    /// `None` = no I/O: a pure compute run.
    events: Option<OneoffReceiver>,
    link: Option<Arc<dyn HostLink>>,
    /// Taken off the channel, not delivered yet.
    held: VecDeque<RoutedEvent>,
    token: u64,
    call_ids: Arc<AtomicU32>,
    ctl: Option<Arc<OnceLock<GuardCtl>>>,
    observer: Arc<dyn Observer>,
    epilogue: Option<EpilogueSpec>,
    brand_key: Option<String>,
    live: Option<Live>,
    on_done: Option<OnDone>,
    /// Set while an answered run waits for its teardown.
    on_freed: Option<OnFreed>,
    /// The run's cap, counted as starting until its first turn ends.
    starting: Option<crate::v8::Starting>,
}

/// A started one-off between turns. Field order is drop order: what points
/// into the run table and the Globals first, then the isolate, then what V8
/// reads until teardown.
struct Live {
    context: v8::Global<v8::Context>,
    turn: TurnState,
    guard: InstanceGuard,
    cancel_handle: v8::IsolateHandle,
    isolate: v8::SharedIsolate,
    alloc: Arc<crate::v8::isolate::BudgetAllocState>,
    _near_heap: Box<NearHeapData>,
    _oom: Box<OomRecord>,
    reason: Arc<ReasonCell>,
    _table: TableBox,
}

struct TurnState {
    rs: RunState,
    _stub_slots: StubSlots,
}

/// A pointer into a run table, whose Box moves with the run or instance and
/// keeps its heap address.
pub(super) struct TablePtr<T>(pub(super) *const T);

// SAFETY: read only by the thread holding the isolate's Locker (a turn), by
// the thread that owns the run while it is in no queue, or by one holding
// the warm unit's body Mutex while no turn runs (a sweep on a sender).
unsafe impl<T> Send for TablePtr<T> {}

struct TableBox {
    _table: Box<RunTable>,
}

// SAFETY: the table (its `Cell`s, `RefCell`s and the `Rc<GlobalCallbackData>`
// in each run entry) is touched only by native callbacks and turn code under
// the isolate's Locker; every `Rc` clone lives in the table or as a
// temporary inside one callback, so none stays behind on another thread.
unsafe impl Send for TableBox {}

/// The error a Terminate or a lost connection ends its run with.
pub(super) fn end_error(event: &RunEvent) -> Option<RunError> {
    match event {
        RunEvent::Host(Inbound::Terminate { .. }) => Some(RunError::Aborted),
        RunEvent::Host(Inbound::ConnectionLost { detail }) => Some(RunError::Internal(format!(
            "poll loop socket read: {}",
            detail.as_deref().unwrap_or("connection closed")
        ))),
        _ => None,
    }
}

/// A failure for a run that never got an isolate: no output, no clocks.
pub(super) fn queued_failure(error: RunError) -> FailureOutput {
    FailureOutput {
        error,
        stdout: Vec::new(),
        stderr: Vec::new(),
        duration_ms: 0.0,
        wall_time_ms: 0.0,
        cpu_time_ms: 0.0,
        bridge_calls: Vec::new(),
    }
}

impl OneoffRun {
    /// `token` 0 allocates one. `io` is a private channel or none.
    #[allow(
        clippy::too_many_arguments,
        reason = "one run's parts, as the callers hold them"
    )]
    pub fn new(
        code: String,
        filename: String,
        limits: Limits,
        globals: Vec<HostGlobalDef>,
        imports: Vec<ImportBinding>,
        io: RunIo,
        token: u64,
        call_ids: Arc<AtomicU32>,
        call: Option<types::CallSpec>,
        ctl: Option<Arc<OnceLock<GuardCtl>>>,
        observer: Arc<dyn Observer>,
        epilogue: Option<EpilogueSpec>,
        brand_key: Option<String>,
        on_done: OnDone,
    ) -> Self {
        let (events, link) = match io {
            RunIo::Channel { events, link } => (Some(events), Some(link)),
            RunIo::Instance { .. } => unreachable!("a one-off owns no instance channel"),
            RunIo::None => (None, None),
        };
        Self {
            code,
            filename,
            limits,
            globals,
            imports,
            call,
            events,
            link,
            held: VecDeque::new(),
            token: if token != 0 { token } else { alloc_run_token() },
            call_ids,
            ctl,
            observer,
            epilogue,
            brand_key,
            live: None,
            on_done: Some(on_done),
            on_freed: None,
            starting: None,
        }
    }

    /// Count the run's cap as starting until its first turn.
    pub fn with_starting(mut self, starting: Option<crate::v8::Starting>) -> Self {
        self.starting = starting;
        self
    }

    pub(super) fn token(&self) -> u64 {
        self.token
    }

    /// Route the channel's wakes to `loops`.
    pub(super) fn wake_on(&self, loops: &Arc<crate::v8::cores::Loops>) {
        if let Some(events) = &self.events {
            events.wake_on(loops, self.token);
        }
    }

    /// An event waits or the channel closed: parking would sleep through it.
    pub(super) fn has_news(&self) -> bool {
        !self.held.is_empty() || self.events.as_ref().is_some_and(OneoffReceiver::has_news)
    }

    /// When what its next turn serves arrived: the first waiting event, the
    /// close, or `deadline` once due; else now.
    pub(super) fn arrival(&mut self, deadline: Option<std::time::Instant>) -> std::time::Instant {
        if let Some(events) = &self.events {
            if self.held.is_empty() {
                self.held.extend(events.rx.try_recv().ok());
            }
        }
        let now = std::time::Instant::now();
        [
            self.held.front().map(|routed| routed.at),
            self.events.as_ref().and_then(OneoffReceiver::closed_at),
            deadline.filter(|&d| d <= now),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(now)
    }

    /// One turn: the first creates the isolate and starts the run, later
    /// ones deliver one event or deadline.
    pub(super) fn turn(&mut self) -> Step {
        if self.on_done.is_none() {
            // Answered without a turn: only the teardown is left.
            if let Some(live) = self.live.as_mut() {
                let _locker = live.isolate.lock();
                live.guard.clear();
                close_run_streams(live.turn.rs.streams.0);
                close_out_streams(live.turn.rs.out_streams.0, "run ended");
            }
            self.live = None;
            if let Some(freed) = self.on_freed.take() {
                freed();
            }
            return Step::Done;
        }
        let turned = if self.live.is_some() {
            self.next_turn(std::time::Instant::now())
        } else if let Some(error) = self.ending() {
            return self.end(Err(queued_failure(error)), None, true);
        } else {
            let turned = self.first_turn();
            self.starting = None;
            turned
        };
        match turned {
            Turned::Park(at) => Step::Park(at),
            Turned::Done {
                result,
                memory,
                failed,
            } => {
                self.live = None;
                self.end(*result, Some(memory), failed)
            }
        }
    }

    fn end(
        &mut self,
        result: Result<Output, FailureOutput>,
        memory: Option<u64>,
        failed: bool,
    ) -> Step {
        // Before the answer: the host may retry on it.
        self.starting = None;
        if let Some(done) = self.on_done.take() {
            let torn_down = self.live.is_none();
            self.on_freed = done(result, memory, OneoffEnd { failed, torn_down });
        }
        Step::Done
    }

    /// The error a Terminate or a lost connection on the channel ends the run
    /// with, before anything else it waits for; `None` in grace, where an
    /// abort is a turn.
    pub(super) fn ending(&mut self) -> Option<RunError> {
        if let Some(live) = &self.live {
            if matches!(live.turn.rs.phase, RunPhase::Grace(_)) {
                return None;
            }
        }
        let events = self.events.as_ref()?;
        if !events.ended() {
            return None;
        }
        self.held.extend(events.rx.try_iter());
        self.held.iter().find_map(|routed| end_error(&routed.event))
    }

    /// Answer a run that [`Self::ending`] ended, now and without a core.
    /// `true` when its isolate still needs a teardown turn.
    pub(super) fn answer(&mut self, error: RunError) -> bool {
        if self.on_done.is_none() {
            // Answered already; only the teardown is left.
            return self.live.is_some();
        }
        let failure = match self.live.as_mut() {
            None => queued_failure(error),
            Some(live) => {
                let rs = &mut live.turn.rs;
                let at = self
                    .held
                    .iter()
                    .find(|routed| end_error(&routed.event).is_some())
                    .map(|routed| routed.at);
                let first_held = self
                    .held
                    .front()
                    .filter(|routed| end_error(&routed.event).is_none())
                    .map(|routed| (routed.at, free_core_arrival(rs, routed)));
                rs.fail_parked(error, at, first_held)
            }
        };
        self.end(Err(failure), None, true);
        self.live.is_some()
    }

    /// Create the isolate, share it, and run setup plus the start turn
    /// under its lock.
    fn first_turn(&mut self) -> Turned {
        let start = std::time::Instant::now();
        #[cfg(test)]
        self.observer
            .clock_read(crate::link::ClockRead::Start(start));
        let cpu_budget = Arc::new(CpuBudget::new());
        let bridge_log: Arc<Mutex<BridgeCallLog>> = Arc::new(Mutex::new(BridgeCallLog::default()));
        let limits = self.limits;
        let token = self.token;
        // A single-entry run table: the same routing warm instances use.
        let run_table = RunTable::boxed();
        let entry = RunCallState::new(
            limits.max_stdout_bytes,
            limits.max_stderr_bytes,
            Arc::clone(&self.observer),
            Addr::Run(self.epilogue.map_or(0, |e| e.run_id)),
        );
        let logs_ptr: *const RefCell<LogBuffers> = std::ptr::addr_of!(*entry.logs);
        let pending_ptr: *const PendingWork = std::ptr::addr_of!(*entry.pending);
        let streams_ptr: *const StreamTable = std::ptr::addr_of!(*entry.streams);
        let out_streams_ptr: *const OutStreamTable = std::ptr::addr_of!(*entry.out_streams);
        let timers_ptr: *const RefCell<TimerTable> = std::ptr::addr_of!(*entry.timers);
        run_table.runs.borrow_mut().insert(token, entry);
        run_table.current_token.set(token);

        // Before the isolate: the allocator in its CreateParams shares it.
        let reason = Arc::new(ReasonCell::new());
        let oom = OomRecord::new(OomRunLabel {
            prefix_id: None,
            run: self
                .epilogue
                .map_or(OomRun::None, |e| OomRun::Run(e.run_id)),
        });
        let near_heap = NearHeapData::new(&reason, limits.hard_memory_mb);
        let (mut isolate, alloc_state) =
            new_capped_isolate(limits.hard_memory_mb, &reason, &oom, &near_heap);
        if let Some(key) = self.brand_key.take() {
            crate::webcodec::set_brand_key(&mut isolate, key);
        }
        let cancel_handle = isolate.thread_safe_handle();
        let guard = InstanceGuard::new(cancel_handle.clone(), Arc::clone(&reason), &alloc_state);
        if let Some(slot) = &self.ctl {
            slot.set(guard.ctl()).ok();
        }

        // Rule for code that runs on a shared isolate: no v8::Weak, no cppgc.
        // SAFETY: the isolate was created on this thread a moment ago. What
        // hangs off it is Send or touched only under its Locker: the slots
        // (BrandKey, HeapLine, the Arc'd ReasonCell and allocator state, the
        // RunTableSlot pointing into `run_table`, FrozenClock with its cell),
        // and the callback data (`oom`, `near_heap`, the allocator state),
        // all owned by this run and moved with it.
        let shared = match unsafe { isolate.try_into_shared() } {
            Ok(shared) => shared,
            Err(e) => {
                let detail = format!("could not share the run's isolate: {e}");
                drop(e.into_isolate());
                return Turned::Done {
                    result: Box::new(Err(failure(
                        RunError::Internal(detail),
                        // SAFETY: the local `run_table` still holds the entry this points into.
                        &unsafe { &*logs_ptr }.borrow(),
                        start,
                    ))),
                    memory: 0,
                    failed: true,
                };
            }
        };
        let mut locker = shared.lock();
        alloc_state.relocked();
        crate::native::request_code_install(&mut locker);

        // Setup runs under the run's budgets too, so a guard firing mid-setup
        // reports the timeout, not the step it interrupted.
        guard.set_for(
            GuardTarget {
                budget: Arc::clone(&cpu_budget),
                cpu_cap_ms: limits.cpu_time_ms,
                wall_deadline: (limits.wall_time_ms > 0)
                    .then(|| start + Duration::from_millis(limits.wall_time_ms as u64)),
            },
            token,
        );
        let booted = {
            v8::scope!(let scope, &mut *locker);
            let context = v8::Context::new(scope, Default::default());
            let scope = &mut v8::ContextScope::new(scope, context);
            crate::snapshot::boot_context(scope, &*run_table)
                .map(|()| v8::Global::new(scope, context))
        };
        let context = match booted {
            Ok(context) => context,
            Err(e) => {
                let failed = failure(
                    termination_or(&reason, RunError::Internal(e)),
                    // SAFETY: the local `run_table` still holds the entry this points into.
                    &unsafe { &*logs_ptr }.borrow(),
                    start,
                );
                let (result, memory) = conclude(
                    &mut locker,
                    &guard,
                    streams_ptr,
                    out_streams_ptr,
                    &cpu_budget,
                    &bridge_log,
                    start,
                    (Err(failed), None),
                );
                return Turned::Done {
                    result: Box::new(result),
                    memory,
                    failed: true,
                };
            }
        };

        // The context dies with the isolate, so the slot table stays with the run.
        let mut stub_slots = StubSlots::new();
        let io = match (&self.events, &self.link) {
            (Some(events), Some(link)) => RunIo::Channel {
                events: events.clone(),
                link: Arc::clone(link),
            },
            _ => RunIo::None,
        };
        let (mut rs, outcome) = begin_call(
            &mut locker,
            &context,
            RunEntry::Module {
                code: &self.code,
                filename: &self.filename,
            },
            &mut stub_slots,
            &guard,
            &mut CallPhaseCtx {
                token,
                table: std::ptr::addr_of!(*run_table),
                limits: &limits,
                globals: &self.globals,
                imports: &self.imports,
                io,
                call_id_counter: Arc::clone(&self.call_ids),
                call: self.call.as_ref(),
                start,
                cpu_budget: &cpu_budget,
                bridge_log: &bridge_log,
                reason: &reason,
                logs: logs_ptr,
                pending: pending_ptr,
                streams: streams_ptr,
                out_streams: out_streams_ptr,
                timers: timers_ptr,
                epilogue: self.epilogue,
                cancel_handle: &cancel_handle,
            },
        );
        let ended = match outcome {
            ScanOutcome::Finished(result) => Some(*result),
            ScanOutcome::Continue => after_turn(
                &RunFacts {
                    call: self.call.as_ref(),
                    reason: &reason,
                    guard: &guard,
                    cancel_handle: &cancel_handle,
                },
                &mut rs,
            ),
        };
        if let Some(result) = ended {
            return conclude_run(&mut locker, &guard, &mut rs, result);
        }
        let at = next_deadline(&rs);
        drop(locker);
        self.live = Some(Live {
            context,
            turn: TurnState {
                rs,
                _stub_slots: stub_slots,
            },
            guard,
            cancel_handle,
            isolate: shared,
            alloc: alloc_state,
            _near_heap: near_heap,
            _oom: oom,
            reason,
            _table: TableBox { _table: run_table },
        });
        Turned::Park(at)
    }

    /// Deliver the next event that arrived by the run's deadline, or the
    /// deadline due by `cutoff`, under the isolate's lock.
    fn next_turn(&mut self, cutoff: std::time::Instant) -> Turned {
        let live = self.live.as_mut().expect("a started run");
        let rs = &mut live.turn.rs;
        let mut locker = live.isolate.lock();
        live.alloc.relocked();
        crate::native::request_code_install(&mut locker);
        let facts = RunFacts {
            call: self.call.as_ref(),
            reason: &live.reason,
            guard: &live.guard,
            cancel_handle: &live.cancel_handle,
        };
        let outcome = deliver_next(
            &mut locker,
            &live.context,
            &facts,
            rs,
            &mut self.held,
            self.events.as_ref(),
            cutoff,
        );
        match outcome.or_else(|| after_turn(&facts, rs)) {
            Some(result) => conclude_run(&mut locker, &live.guard, rs, result),
            None => Turned::Park(next_deadline(rs)),
        }
    }
}

/// Deliver a single run's next event that arrived by its deadline, or serve
/// its first deadline due by `cutoff`, an instant before this call: what
/// arrives after the queue was read cannot lose to one. `Some` = the run
/// finished.
fn deliver_next(
    isolate: &mut v8::Isolate,
    context: &v8::Global<v8::Context>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
    held: &mut VecDeque<RoutedEvent>,
    events: Option<&OneoffReceiver>,
    cutoff: std::time::Instant,
) -> Option<Result<Output, FailureOutput>> {
    // Read before the queue: nothing comes after the close.
    let closed_at = events.and_then(OneoffReceiver::closed_at);
    if let Some(events) = events {
        if held.is_empty() {
            held.extend(events.rx.try_recv().ok());
        }
    }
    let next = match held.front() {
        Some(routed) => Some((routed.at, free_core_arrival(rs, routed))),
        None => closed_at.map(|at| (at, free_core_end(rs, at))),
    };
    if let Some(b) = next.and_then(|(at, free)| wall_before_event(rs, at, free)) {
        // Counted wall reaches its cap before the event or the close came.
        enter_turn(rs, b);
        if !matches!(rs.phase, RunPhase::Grace(_)) {
            return Some(boundary_deadline(rs));
        }
        if let Some(output) = conclude_grace_wall(rs) {
            return Some(Ok(output));
        }
        leave_turn(rs);
    }
    let deadline = next_deadline(rs);
    match next_event(held, events, deadline) {
        // Cut the wait at the arrival, before any wait for a core.
        Some((event, woke_at)) => {
            let woke_at = match &event {
                LoopEvent::Host(msg) => free_core_message(rs, woke_at, msg),
                LoopEvent::SourceClosed(_) => free_core_end(rs, woke_at),
            };
            enter_turn(rs, woke_at);
            let outcome = handle_loop_event(isolate, context, facts, rs, event);
            leave_turn(rs);
            outcome
        }
        None => {
            // A held event or close goes before the deadlines due after it.
            let cut = held
                .front()
                .map(|routed| routed.at)
                .or_else(|| events.and_then(OneoffReceiver::closed_at))
                .map_or(cutoff, |at| at.min(cutoff));
            deadline_hit(isolate, context, facts, rs, cut)
        }
    }
}

/// The next event for a one-off that arrived by `deadline` (any one without
/// a deadline), the channel's close counting as one. Returns it with its
/// arrival, where the wait's counted time cuts off.
fn next_event(
    held: &mut VecDeque<RoutedEvent>,
    events: Option<&OneoffReceiver>,
    deadline: Option<std::time::Instant>,
) -> Option<(LoopEvent, std::time::Instant)> {
    let events = events?;
    let routed = match held.pop_front() {
        Some(routed) => routed,
        None => match events.rx.try_recv() {
            Ok(routed) => routed,
            Err(crossbeam_channel::TryRecvError::Empty) => return None,
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                let at = events.closed_at().unwrap_or_else(std::time::Instant::now);
                if deadline.is_some_and(|d| at > d) {
                    return None;
                }
                let gone = io::Error::new(io::ErrorKind::BrokenPipe, "demux gone");
                return Some((LoopEvent::SourceClosed(gone), at));
            }
        },
    };
    if deadline.is_some_and(|d| routed.at > d) {
        held.push_front(routed);
        return None;
    }
    let event = match routed.event {
        RunEvent::Host(Inbound::ConnectionLost { detail }) => {
            LoopEvent::SourceClosed(io::Error::new(
                io::ErrorKind::BrokenPipe,
                detail.unwrap_or_else(|| "connection closed".to_string()),
            ))
        }
        RunEvent::Host(msg) => LoopEvent::Host(msg),
        // Instance-loop message kinds; a one-off's private channel never carries them.
        RunEvent::Job(_) | RunEvent::Retire => {
            debug_assert!(false, "Job/Retire on a one-off run's private channel");
            LoopEvent::SourceClosed(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected instance message on a private run channel",
            ))
        }
    };
    Some((event, routed.at))
}

/// After a turn that left the run in flight: its result when a mid-turn
/// kill ended it or nothing can wake it anymore.
fn after_turn(facts: &RunFacts<'_>, rs: &mut RunState) -> Option<Result<Output, FailureOutput>> {
    if facts.reason.get().is_some() {
        return Some(if matches!(rs.phase, RunPhase::Grace(_)) {
            Ok(finish_killed_grace(facts, rs))
        } else {
            Err(rs.fail(reason_error(facts.reason)))
        });
    }
    // The touched-run stamps are an instance-loop concern.
    rs.table().timers_touched.borrow_mut().clear();
    // `scan` fails a sourceless pending run without timers, so only
    // hold-mode grace gets here.
    if rs.source.is_none() && earliest_timer(rs).is_none() {
        return Some(Ok(finish_post_phase(rs)));
    }
    None
}

/// [`conclude`] for a run with state: its counted wall time stamped first.
fn conclude_run(
    isolate: &mut v8::Isolate,
    guard: &InstanceGuard,
    rs: &mut RunState,
    result: Result<Output, FailureOutput>,
) -> Turned {
    let failed = result.is_err();
    let result = rs.keep_sent_result(result);
    let (result, memory) = conclude(
        isolate,
        guard,
        rs.streams.0,
        rs.out_streams.0,
        &rs.cpu_budget,
        &rs.bridge_log,
        rs.start,
        stamp_wall(rs, result),
    );
    Turned::Done {
        result: Box::new(result),
        memory,
        failed,
    }
}

/// End a one-off under its isolate's lock: guard down, streams closed, the
/// memory read, CPU time and bridge records stamped.
#[allow(
    clippy::too_many_arguments,
    reason = "the run's state, borrowed piecewise"
)]
fn conclude(
    isolate: &mut v8::Isolate,
    guard: &InstanceGuard,
    streams: *const StreamTable,
    out_streams: *const OutStreamTable,
    cpu_budget: &CpuBudget,
    bridge_log: &Mutex<BridgeCallLog>,
    start: std::time::Instant,
    (mut result, finish): (Result<Output, FailureOutput>, Option<MemoryReading>),
) -> (Result<Output, FailureOutput>, u64) {
    guard.clear();
    // Idempotent: failure paths skip the run's own stream cleanup.
    close_run_streams(streams);
    close_out_streams(out_streams, "run ended");
    // A run whose early Result went out ends with RunComplete: nothing reports this.
    let early =
        matches!(&result, Ok(o) if o.background.as_ref().is_some_and(|b| b.early_result_sent));
    let memory = if early {
        0
    } else {
        finish.unwrap_or_else(|| memory_reading(isolate)).memory
    };
    let cpu_time_ms = cpu_budget.elapsed_ms_precise();
    let records = bridge_log
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .finalize(elapsed_ms(start));
    match &mut result {
        Ok(output) => {
            output.cpu_time_ms = cpu_time_ms;
            output.bridge_calls = records;
        }
        Err(failure) => {
            failure.cpu_time_ms = cpu_time_ms;
            failure.bridge_calls = records;
        }
    }
    (result, memory)
}

// ── Run I/O ──────────────────────────────────────────────────────────────────

/// One message on an instance's single ordered channel. A run's job is
/// enqueued before any of its events can be, so an event whose token is not
/// live can only be late, never early.
pub enum RunEvent {
    /// A new run for the instance's turn loop. One-off runs never see this
    /// variant (their private channel carries only their own events).
    Job(Box<CallJob>),
    /// A host message addressed to this run (bridge response, stream
    /// traffic, terminate, connection loss).
    Host(Inbound),
    /// The registry dropped the instance's handle: accept no new work, exit
    /// once the in-flight runs drain. Sent by `InstanceHandle::drop`, so a
    /// leaked sender clone can never strand a retired instance.
    Retire,
}

/// One event routed to a run, tagged with the run's table token and stamped
/// with its arrival time at the demux.
///
/// The stamp decides deadline ordering in the multi-run loop: a run's
/// boundary deadline concludes it only once every event that ARRIVED before
/// that deadline has been delivered — so a settling frame that reached the
/// demux in time is never beaten by the deadline just because the loop was
/// busy — while events arriving after the deadline cannot delay it. (Two
/// connections feeding one instance can interleave stamps out of order by
/// the stamp-to-send race, a few µs — the same boundary blur any transport
/// has; within one connection stamps are monotone.)
pub struct RoutedEvent {
    pub token: u64,
    pub event: RunEvent,
    pub at: std::time::Instant,
}

impl RoutedEvent {
    /// Stamp `event` for `token` with the current time — called at the
    /// routing site, so the stamp is the event's arrival.
    pub fn new(token: u64, event: RunEvent) -> Self {
        Self {
            token,
            event,
            at: std::time::Instant::now(),
        }
    }
}

/// Where a run's host messages come from and where its own go.
pub enum RunIo {
    /// A private event channel (one-off runs): the frontend feeds this
    /// run's events; outbound messages go through its link.
    Channel {
        events: OneoffReceiver,
        link: Arc<dyn HostLink>,
    },
    /// A run on a warm instance: events arrive on the instance's shared
    /// channel (owned by its turn loop), so the run carries only the link.
    Instance { link: Arc<dyn HostLink> },
    /// No I/O: a pure compute run (no bridge, no host to answer).
    None,
}

impl RunIo {
    pub fn link(&self) -> Option<Arc<dyn HostLink>> {
        match self {
            RunIo::Channel { link, .. } | RunIo::Instance { link } => Some(Arc::clone(link)),
            RunIo::None => None,
        }
    }
}

/// The read half of [`RunIo`], as the drive loops hold it.
pub(super) enum RunSource {
    /// A one-off's private channel, read by its driver on the core loops.
    Channel,
    /// Events arrive on the owning instance's shared channel — the run can
    /// be woken (it is NOT sourceless), it just owns no receiver itself.
    Instance,
}

// ── The turn loop ────────────────────────────────────────────────────────────
//
// One instance serves its in-flight runs as a sequence of TURNS: enter the
// isolate on behalf of exactly one run, do one unit of work (start it,
// deliver one frame to it, observe a deadline), run a microtask checkpoint,
// scan the run's root promise, and leave. Nobody holds the isolate between
// turns — a run's continuation state lives in [`RunState`], not on the
// stack — so any number of runs can be suspended on one instance while it
// waits for the next event.

/// Per-call parameters for [`begin_call`] — bundled so one-off runs
/// (`OneoffRun`) and warm instances (`dispatch_job`) drive
/// the identical machinery with their own state lifetimes.
pub(super) struct CallPhaseCtx<'a> {
    /// This run's table token — the identity every native callback
    /// attributes by.
    pub(super) token: u64,
    /// The instance's run table.
    pub(super) table: *const RunTable,
    pub(super) limits: &'a Limits,
    pub(super) globals: &'a [HostGlobalDef],
    pub(super) imports: &'a [ImportBinding],
    pub(super) io: RunIo,
    pub(super) call_id_counter: Arc<AtomicU32>,
    pub(super) call: Option<&'a types::CallSpec>,
    pub(super) start: std::time::Instant,
    pub(super) cpu_budget: &'a Arc<CpuBudget>,
    pub(super) bridge_log: &'a Arc<Mutex<BridgeCallLog>>,
    pub(super) reason: &'a Arc<ReasonCell>,
    /// The run's console buffers (in its table entry) for failure snapshots.
    /// A raw pointer; only transient borrows are taken, never across JS
    /// execution.
    pub(super) logs: *const RefCell<LogBuffers>,
    /// The run's `waitUntil` registration set — in its table entry.
    pub(super) pending: *const PendingWork,
    /// The run's streamed-body registry — in its table entry.
    pub(super) streams: *const StreamTable,
    /// The run's outbound streamed-body registry — in its table entry.
    pub(super) out_streams: *const OutStreamTable,
    /// The run's pending timers — in its table entry.
    pub(super) timers: *const RefCell<TimerTable>,
    /// Per-run identity for the early Result frame; `None` = hold mode.
    pub(super) epilogue: Option<EpilogueSpec>,
    pub(super) cancel_handle: &'a v8::IsolateHandle,
}

/// How far a run has gotten; what the next event means for it.
pub(super) enum RunPhase {
    /// The start turn has not armed a root yet.
    Starting,
    /// The root promise is pending; frames and deadlines drive it.
    Settling {
        root: v8::Global<v8::Promise>,
        /// The module whose namespace the exports come from. `None` for a
        /// call whose return promise is already the root.
        module: Option<v8::Global<v8::Module>>,
        /// A requested call still has to be invoked once `root` (the module
        /// evaluation promise) fulfils.
        call_pending: bool,
        /// The root's value IS the run result (a call's return promise) —
        /// serialize it instead of walking module exports.
        root_is_call_result: bool,
    },
    /// The value settled and (in session mode) the early Result shipped;
    /// the registered `waitUntil` work is being driven under grace budgets.
    /// Boxed: the settled Output rides in it, and most runs never grace.
    Grace(Box<GraceState>),
}

/// Loop-side state of one in-flight run.
pub(super) struct RunState {
    pub(super) token: u64,
    pub(super) table: TablePtr<RunTable>,
    pub(super) limits: Limits,
    pub(super) start: std::time::Instant,
    pub(super) epilogue: Option<EpilogueSpec>,
    /// Where this run's events come from; `None` = nothing can wake it.
    pub(super) source: Option<RunSource>,
    /// Outbound messages (the early Result at grace start). Bridge stubs
    /// and stream credit carry their own clone via the table entry.
    pub(super) link: Option<Arc<dyn HostLink>>,
    pub(super) cpu_budget: Arc<CpuBudget>,
    pub(super) bridge_log: Arc<Mutex<BridgeCallLog>>,
    pub(super) bridge_error: Arc<OnceLock<RunError>>,
    pub(super) resolvers: PendingResolvers,
    // Pointers into this run's table entry — valid while the entry lives
    // (the callers remove the entry only after the drive returns).
    pub(super) logs: TablePtr<RefCell<LogBuffers>>,
    pub(super) pending: TablePtr<PendingWork>,
    pub(super) streams: TablePtr<StreamTable>,
    pub(super) out_streams: TablePtr<OutStreamTable>,
    pub(super) timers: TablePtr<RefCell<TimerTable>>,
    pub(super) phase: RunPhase,
    /// Counted logic time of the current phase: own turns + waits-to-arrival.
    /// Frozen for the run phase once grace begins (grace bills its own).
    pub(super) counted: Duration,
    /// When the run last parked; the next wait is counted from here.
    pub(super) parked_at: std::time::Instant,
    /// When the current or last turn began, and when on a free core
    /// ([`free_core_at`]).
    pub(super) turn_began: (std::time::Instant, std::time::Instant),
    /// Where the last turn ended on a free core ([`free_core_at`]): a wait for
    /// what came before that turn ended counts from here.
    pub(super) backlog_from: std::time::Instant,
    /// Set while a turn for this run executes on the thread.
    pub(super) turn_entered: Option<std::time::Instant>,
    /// The end-of-turn memory reading of the turn that finished the run.
    pub(super) finish_memory: Option<MemoryReading>,
}

/// Post-Result bookkeeping: the `waitUntil` grace part and the
/// outbound-streaming part — the phase ends when BOTH are done. Stream state
/// itself lives in the run's [`OutStreamTable`] entry; this holds the
/// waitUntil side.
pub(super) struct GraceState {
    /// The settled run value; `background` is stamped at grace end.
    output: Output,
    grace_start: std::time::Instant,
    /// The waitUntil wall budget — `None` for a phase entered only for
    /// streaming. Erodes on counted grace time; the boundary instant while
    /// parked is where counted time reaches `cap` ([`counted_reaches`]).
    wall_cap: Option<Duration>,
    /// Counted grace logic time (the run's `counted` freezes at grace entry).
    counted: Duration,
    /// Where [`counted_clock`] stood at grace entry.
    entered_at: Duration,
    /// The waitUntil part's outcome once decided; the phase outlives it
    /// while outbound streams are still open.
    grace_status: Option<GraceStatus>,
    grace_cpu: Arc<CpuBudget>,
    grace_cpu_cap: u32,
    pub(super) error: Option<(String, String)>,
    early_result_sent: bool,
    /// Bridge records that belong to the run phase (already shipped on the
    /// early Result); grace reports only what comes after.
    run_record_count: usize,
}

impl RunState {
    /// The instance's run table.
    pub(super) fn table(&self) -> &RunTable {
        // SAFETY: `table` points at the instance-lifetime RunTable Box.
        unsafe { &*self.table.0 }
    }

    #[cfg(test)]
    fn tell(&self, read: crate::link::ClockRead) {
        if let Some(run) = self.table().runs.borrow().get(&self.token) {
            run.observer.clock_read(read);
        }
    }

    /// The stamp for what the run asks for now.
    pub(super) fn asking(&self) -> Option<Asked> {
        let state = self.table().state_ptr(self.token);
        // SAFETY: a non-null entry pointer is valid until the turn ends.
        unsafe { state.as_ref() }.and_then(|state| state.asking.get())
    }

    fn set_asking(&self, asked: Option<Asked>) {
        let state = self.table().state_ptr(self.token);
        // SAFETY: a non-null entry pointer is valid until the turn ends.
        if let Some(state) = unsafe { state.as_ref() } {
            state.asking.set(asked);
            state.fired.set(None);
        }
    }

    /// Note in a timer's turn the counted time its clock stands at.
    pub(super) fn set_fired(&self, at: Duration) {
        let state = self.table().state_ptr(self.token);
        // SAFETY: a non-null entry pointer is valid until the turn ends.
        if let Some(state) = unsafe { state.as_ref() } {
            state.fired.set(Some(at));
        }
    }

    /// The counted time at `at`, real or on a free core, seen from the turn
    /// that just began.
    pub(super) fn counted_in_turn(&self, at: std::time::Instant) -> Duration {
        Asked {
            began: self.turn_began.1,
            counted: counted_clock(self),
        }
        .counted_at(at)
    }

    /// Snapshot the run's console buffers for a failure result.
    pub(super) fn fail(&self, error: RunError) -> FailureOutput {
        // SAFETY: `logs` points into the run's live table entry.
        failure(error, &unsafe { &*self.logs.0 }.borrow(), self.start)
    }

    /// A run whose Result was sent never gets a second one: an error only ends
    /// its background work, which reports it. An error replaces a result that
    /// was held back; an `Ok` is left as it is. Runs answered without a turn
    /// are not in grace and skip this.
    pub(super) fn keep_sent_result(
        &mut self,
        result: Result<Output, FailureOutput>,
    ) -> Result<Output, FailureOutput> {
        let RunPhase::Grace(g) = &mut self.phase else {
            return result;
        };
        match result {
            Err(f) if g.early_result_sent => {
                if g.grace_status.is_none() {
                    let name = f.error.name().to_string();
                    g.error = Some(capped_grace_error(name, f.error.message()));
                }
                Ok(finish_post_phase(self))
            }
            result => result,
        }
    }

    /// The failure a parked run ends with when a Terminate or a lost
    /// connection that arrived at `at` is answered without a turn. The first
    /// of a due timer, an earlier message (`first_held`: its arrival, also on
    /// a free core) and the end itself decides: `error`, counted to that
    /// item, or the wall timeout when its boundary comes before the item.
    pub(super) fn fail_parked(
        &mut self,
        error: RunError,
        at: Option<std::time::Instant>,
        first_held: Option<(std::time::Instant, std::time::Instant)>,
    ) -> FailureOutput {
        let (error, at) = match at {
            Some(end) => {
                let (at, free) = due_timer(self)
                    .into_iter()
                    .chain(first_held)
                    .chain([(end, free_core_end(self, end))])
                    .min_by_key(|(at, _)| *at)
                    .unwrap_or((end, end));
                match wall_remaining(self).and_then(|r| reached_before(self, r, at, free)) {
                    Some(b) => (RunError::WallTimeout, Some(b)),
                    None => (error, Some(free)),
                }
            }
            None => (error, None),
        };
        if let Some(at) = at {
            enter_turn(self, at);
        }
        let mut failure = self.fail(error);
        failure.wall_time_ms = counted_wall_ms(self);
        failure.cpu_time_ms = self.cpu_budget.elapsed_ms_precise();
        failure.bridge_calls = self
            .bridge_log
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .finalize(elapsed_ms(self.start));
        if at.is_some() {
            leave_turn(self);
        }
        failure
    }

    /// The budget the current phase bills JS execution to.
    pub(super) fn active_budget(&self) -> Arc<CpuBudget> {
        match &self.phase {
            RunPhase::Grace(g) => Arc::clone(&g.grace_cpu),
            _ => Arc::clone(&self.cpu_budget),
        }
    }
}

/// Fold the wait that ended at `woke_at` into the phase's counted time and
/// mark a turn as executing. Waits count only to the waking event's arrival
/// (or a timer's due instant) — the delivery lag is the engine's. What the
/// run asked for in a late turn comes here with its [`free_core_at`].
pub(super) fn enter_turn(rs: &mut RunState, woke_at: std::time::Instant) {
    enter_turn_at(rs, woke_at, std::time::Instant::now());
}

fn enter_turn_at(rs: &mut RunState, woke_at: std::time::Instant, now: std::time::Instant) {
    // Behind a core wait, what came before the last turn ended waited from
    // that turn's end on a free core, not from its late park.
    let from = if woke_at < rs.parked_at {
        rs.backlog_from
    } else {
        rs.parked_at
    };
    let wait = woke_at.saturating_duration_since(from);
    match &mut rs.phase {
        RunPhase::Grace(g) => g.counted += wait,
        _ => rs.counted += wait,
    }
    #[cfg(test)]
    rs.tell(crate::link::ClockRead::Waited(wait));
    let free_core = woke_at.max(from);
    rs.turn_began = (now, free_core);
    rs.turn_entered = Some(now);
    rs.set_asking(Some(Asked {
        began: now,
        counted: counted_clock(rs),
    }));
    #[cfg(test)]
    rs.tell(crate::link::ClockRead::Enter(now));
}

/// Fold the finished turn's execution into the phase's counted time and park.
pub(super) fn leave_turn(rs: &mut RunState) {
    leave_turn_at(rs, std::time::Instant::now());
}

fn leave_turn_at(rs: &mut RunState, now: std::time::Instant) {
    if let Some(t) = rs.turn_entered.take() {
        let exec = now.saturating_duration_since(t);
        match &mut rs.phase {
            RunPhase::Grace(g) => g.counted += exec,
            _ => rs.counted += exec,
        }
        #[cfg(test)]
        rs.tell(crate::link::ClockRead::Billed(exec));
    }
    let (began, free_core) = rs.turn_began;
    rs.backlog_from = free_core + now.saturating_duration_since(began);
    rs.parked_at = now;
    #[cfg(test)]
    rs.tell(crate::link::ClockRead::Leave(now));
    rs.set_asking(None);
}

/// The time the run has counted since its start, grace included: one line
/// for [`Asked`] stamps from before and after the Result.
fn counted_clock(rs: &RunState) -> Duration {
    match &rs.phase {
        RunPhase::Grace(g) => g.entered_at + g.counted,
        _ => rs.counted,
    }
}

/// Where something that arrived or came due at `at` counts, called "on a free
/// core" here: before the park where the run's counted time reaches `due`, but
/// never later than `at`. Without a `due`, or after the park: `at` itself.
/// Only a position in the run's counted time and no replay: turns keep the
/// order they really had.
fn free_core_at(
    rs: &RunState,
    at: std::time::Instant,
    due: Option<Duration>,
) -> std::time::Instant {
    match due {
        Some(due) if at < rs.parked_at => {
            at.min(rs.backlog_from + due.saturating_sub(counted_clock(rs)))
        }
        _ => at,
    }
}

/// [`free_core_at`] for a message to this run.
pub(super) fn free_core_arrival(rs: &RunState, routed: &RoutedEvent) -> std::time::Instant {
    match &routed.event {
        RunEvent::Host(msg) => free_core_message(rs, routed.at, msg),
        RunEvent::Job(_) | RunEvent::Retire => routed.at,
    }
}

fn free_core_message(rs: &RunState, at: std::time::Instant, msg: &Inbound) -> std::time::Instant {
    if at >= rs.parked_at {
        return at;
    }
    match msg {
        Inbound::Terminate { .. } | Inbound::ConnectionLost { .. } => free_core_end(rs, at),
        msg => free_core_at(rs, at, asked_for(rs, msg).map(|asked| asked.counted_at(at))),
    }
}

/// When an end that came at `at` counts: nobody asked for it, so one that
/// came before the park adds no wait.
fn free_core_end(rs: &RunState, at: std::time::Instant) -> std::time::Instant {
    if at < rs.parked_at {
        rs.backlog_from
    } else {
        at
    }
}

/// The turn that asked for what `msg` brings; `None` in doubt.
fn asked_for(rs: &RunState, msg: &Inbound) -> Option<Asked> {
    match msg {
        Inbound::BridgeResponse { call_id, .. } => rs
            .resolvers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(call_id)
            .and_then(|pending| pending.asked),
        msg => stream_frame_asked(rs, msg),
    }
}

/// The run's earliest timer: when it is due, and when on a free core.
fn due_timer(rs: &RunState) -> Option<(std::time::Instant, std::time::Instant)> {
    // SAFETY: `timers` points into the run's live table entry.
    let (due, counted) = unsafe { &*rs.timers.0 }.borrow_mut().peek_deadline()?;
    Some((due, free_core_at(rs, due, counted)))
}

/// When a parked run's counted time grows by `remaining`: in the backlog
/// if it gets there before a timer that was already due when the last turn
/// ended, else that long after the park.
fn counted_reaches(rs: &RunState, remaining: Duration) -> std::time::Instant {
    due_timer(rs)
        .filter(|(due, _)| *due < rs.parked_at)
        .and_then(|(due, free)| reached_before(rs, remaining, due, free))
        .unwrap_or(rs.parked_at + remaining)
}

/// Where counted time grows by `remaining`, if that is before the item that
/// came at `at`, on a free core at `free`.
fn reached_before(
    rs: &RunState,
    remaining: Duration,
    at: std::time::Instant,
    free: std::time::Instant,
) -> Option<std::time::Instant> {
    let from = if at < rs.parked_at {
        rs.backlog_from
    } else {
        rs.parked_at
    };
    let reached = from + remaining;
    (reached < free).then_some(reached)
}

/// What is left of the phase's wall budget (the waitUntil wall in grace).
fn wall_remaining(rs: &RunState) -> Option<Duration> {
    match &rs.phase {
        RunPhase::Starting | RunPhase::Settling { .. } => {
            let cap = Duration::from_millis(rs.limits.wall_time_ms as u64);
            Some(cap.saturating_sub(rs.counted))
        }
        RunPhase::Grace(g) if g.grace_status.is_none() => {
            g.wall_cap.map(|cap| cap.saturating_sub(g.counted))
        }
        RunPhase::Grace(_) => None,
    }
}

/// The phase's wall boundary, when it falls before an event that arrived at
/// `at` (on a free core at `free`) during the last turn or its core wait:
/// the phase ends there before the event. A timer due before the event is
/// the first item and is served, or ends the phase, on its own.
pub(super) fn wall_before_event(
    rs: &RunState,
    at: std::time::Instant,
    free: std::time::Instant,
) -> Option<std::time::Instant> {
    if at >= rs.parked_at || earliest_timer(rs).is_some_and(|due| due < at) {
        return None;
    }
    reached_before(rs, wall_remaining(rs)?, at, free)
}

/// Whether the deadline `at` is the earliest timer's and it fires: where its
/// wait ends on a free core. `None` when the wall boundary comes first.
pub(super) fn timer_to_fire(rs: &RunState, at: std::time::Instant) -> Option<std::time::Instant> {
    let (due, free) = due_timer(rs)?;
    (due == at && wall_before_event(rs, due, free).is_none()).then_some(free)
}

/// The live (not yet folded) counted segment: the turn so far when
/// executing, the wait so far when parked — callers that must cut a wait
/// earlier than "now" call [`enter_turn`] with the cutoff first.
fn live_segment(rs: &RunState) -> Duration {
    match rs.turn_entered {
        Some(t) => t.elapsed(),
        None => rs.parked_at.elapsed(),
    }
}

/// The RUN phase's counted logic time as of now, for stamping a concluding
/// result. Frozen once grace began — grace bills its own accumulator.
pub(super) fn counted_wall_ms(rs: &RunState) -> f64 {
    // The line below calls this one in tests, so that they see its reading.
    #[cfg(test)]
    let live_segment = |rs: &RunState| {
        let live = live_segment(rs);
        rs.tell(crate::link::ClockRead::Wall(
            std::time::Instant::now(),
            live,
        ));
        live
    };
    match rs.phase {
        RunPhase::Grace(_) => dur_ms(rs.counted),
        _ => dur_ms(rs.counted + live_segment(rs)),
    }
}

/// Duration → ms rounded to microsecond resolution (matches `elapsed_ms`).
fn dur_ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1_000_000.0).round() / 1_000.0
}

/// Borrowed per-run facts the turn functions need beside the mutable state.
pub(super) struct RunFacts<'a> {
    pub(super) call: Option<&'a types::CallSpec>,
    pub(super) reason: &'a Arc<ReasonCell>,
    pub(super) guard: &'a InstanceGuard,
    pub(super) cancel_handle: &'a v8::IsolateHandle,
}

/// What a scan decided about one run.
pub(super) enum ScanOutcome {
    /// Still in flight — wait for the next event.
    Continue,
    /// The run is over; this is its result.
    Finished(Box<Result<Output, FailureOutput>>),
}

pub(super) fn finished(r: Result<Output, FailureOutput>) -> ScanOutcome {
    ScanOutcome::Finished(Box::new(r))
}

/// One event delivered to the loop while runs are suspended.
pub(super) enum LoopEvent {
    Host(Inbound),
    /// The event source is gone (connection lost / channel closed).
    SourceClosed(io::Error),
}

/// What a run executes: a one-off module compiled in its start turn, or an
/// export of the instance's prefix module.
#[derive(Clone, Copy)]
pub(super) enum RunEntry<'a> {
    Module { code: &'a str, filename: &'a str },
    Prefix(&'a v8::Global<v8::Module>),
}

/// The per-call half of a run on a retained instance (`run_call_on_core`),
/// driven to its end on the calling thread: bridge stubs in, the prefix
/// export called and settled, value blob out, grace driven — as turns over
/// [`RunState`]. Turns go through [`deliver_next`], as a one-off's on the
/// loops; only the blocking wait between them is this driver's own.
///
/// The caller owns the guard target for the START turn (it must already
/// cover the pre-phase placeholder install); this function clears it when
/// the run first suspends and every later turn re-arms it.
#[cfg(test)]
fn run_call_phase(
    isolate: &mut v8::Isolate,
    context: &v8::Global<v8::Context>,
    entry: RunEntry<'_>,
    stub_slots: &mut StubSlots,
    guard: &InstanceGuard,
    mut ctx: CallPhaseCtx<'_>,
) -> (Result<Output, FailureOutput>, Option<MemoryReading>) {
    let events = match &ctx.io {
        RunIo::Channel { events, .. } => Some(events.clone()),
        _ => None,
    };
    let (mut rs, start_outcome) = begin_call(isolate, context, entry, stub_slots, guard, &mut ctx);
    if let ScanOutcome::Finished(result) = start_outcome {
        return stamp_wall(&rs, *result);
    }
    let facts = RunFacts {
        call: ctx.call,
        reason: ctx.reason,
        guard,
        cancel_handle: ctx.cancel_handle,
    };
    let mut held: VecDeque<RoutedEvent> = VecDeque::new();
    loop {
        if let Some(result) = after_turn(&facts, &mut rs) {
            return stamp_wall(&rs, result);
        }
        let deadline = next_deadline(&rs);
        let by_deadline = |at: std::time::Instant| deadline.is_none_or(|d| at <= d);
        // Arrival order: a held event goes before anything on the channel.
        let ready = match held.front() {
            Some(routed) => by_deadline(routed.at),
            None => events.as_ref().is_some_and(|events| {
                !events.rx.is_empty() || events.closed_at().is_some_and(by_deadline)
            }),
        } || deadline.is_some_and(|d| d <= std::time::Instant::now());
        let outcome = if ready {
            deliver_next(
                isolate,
                context,
                &facts,
                &mut rs,
                &mut held,
                events.as_ref(),
                std::time::Instant::now(),
            )
        } else {
            // Nothing is due: block for the next event or deadline.
            match (events.as_ref(), deadline) {
                (Some(events), Some(d)) => match events.rx.recv_deadline(d) {
                    Ok(routed) => held.push_back(routed),
                    // A close after `d` is not delivered before it: sleep to `d`.
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected)
                        if events.closed_at().is_some_and(|c| c <= d) => {}
                    Err(_) => {
                        std::thread::sleep(d.saturating_duration_since(std::time::Instant::now()))
                    }
                },
                (Some(events), None) => {
                    if let Ok(routed) = events.rx.recv() {
                        held.push_back(routed);
                    }
                }
                (None, Some(d)) => {
                    std::thread::sleep(d.saturating_duration_since(std::time::Instant::now()))
                }
                (None, None) => {
                    unreachable!("a run with no event source and no deadline ends in after_turn")
                }
            }
            None
        };
        if let Some(result) = outcome {
            return stamp_wall(&rs, result);
        }
    }
}

/// Stamp the counted logic time onto a concluding single-run result (the
/// instance loop's counterpart is in `conclude_run`), paired with the
/// finishing turn's heap reading.
fn stamp_wall(
    rs: &RunState,
    mut result: Result<Output, FailureOutput>,
) -> (Result<Output, FailureOutput>, Option<MemoryReading>) {
    let wall = counted_wall_ms(rs);
    match &mut result {
        Ok(output) => output.wall_time_ms = wall,
        Err(f) => f.wall_time_ms = wall,
    }
    (result, rs.finish_memory)
}

/// Build the run's state and execute its start turn: install this call's
/// bridge surface, evaluate the one-off module (or invoke the call),
/// checkpoint, scan. Finishes the run outright in the common no-bridge case. The caller
/// pre-armed the guard target (it must cover the placeholder install);
/// this releases it — and the budget epoch — however the turn ends.
#[allow(
    clippy::too_many_arguments,
    reason = "the run's state, borrowed piecewise"
)]
pub(super) fn begin_call(
    isolate: &mut v8::Isolate,
    context: &v8::Global<v8::Context>,
    entry: RunEntry<'_>,
    stub_slots: &mut StubSlots,
    guard: &InstanceGuard,
    ctx: &mut CallPhaseCtx<'_>,
) -> (RunState, ScanOutcome) {
    let facts = RunFacts {
        call: ctx.call,
        reason: ctx.reason,
        guard,
        cancel_handle: ctx.cancel_handle,
    };
    let (source, link) = match std::mem::replace(&mut ctx.io, RunIo::None) {
        RunIo::Channel { link, .. } => (Some(RunSource::Channel), Some(link)),
        RunIo::Instance { link } => (Some(RunSource::Instance), Some(link)),
        RunIo::None => (None, None),
    };
    let mut rs = RunState {
        token: ctx.token,
        table: TablePtr(ctx.table),
        limits: *ctx.limits,
        start: ctx.start,
        epilogue: ctx.epilogue,
        source,
        link,
        cpu_budget: Arc::clone(ctx.cpu_budget),
        bridge_log: Arc::clone(ctx.bridge_log),
        bridge_error: Arc::new(OnceLock::new()),
        resolvers: Arc::new(Mutex::new(HashMap::new())),
        logs: TablePtr(ctx.logs),
        pending: TablePtr(ctx.pending),
        streams: TablePtr(ctx.streams),
        out_streams: TablePtr(ctx.out_streams),
        timers: TablePtr(ctx.timers),
        phase: RunPhase::Starting,
        counted: Duration::ZERO,
        parked_at: ctx.start,
        turn_began: (ctx.start, ctx.start),
        backlog_from: ctx.start,
        turn_entered: Some(ctx.start),
        finish_memory: None,
    };
    let start_outcome = start_turn(isolate, context, entry, stub_slots, ctx, &facts, &mut rs);
    rs.cpu_budget.leave();
    guard.clear();
    // After the guard is down: a late fire cannot race the memory verdict.
    let start_outcome = end_turn(isolate, &facts, &mut rs, start_outcome);
    leave_turn(&mut rs);
    (rs, start_outcome)
}

/// Deliver one loop event to a suspended run. `Some` = the run finished.
pub(super) fn handle_loop_event(
    isolate: &mut v8::Isolate,
    context: &v8::Global<v8::Context>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
    event: LoopEvent,
) -> Option<Result<Output, FailureOutput>> {
    match event {
        LoopEvent::Host(msg) => {
            let outcome = frame_turn(isolate, context, facts, rs, msg);
            match end_turn(isolate, facts, rs, outcome) {
                ScanOutcome::Finished(result) => Some(*result),
                ScanOutcome::Continue => None,
            }
        }
        LoopEvent::SourceClosed(e) => {
            if matches!(rs.phase, RunPhase::Grace(_)) && out_streams_open(rs) {
                conn_lost_stream_turn(isolate, context, facts, rs);
                if let ScanOutcome::Finished(result) =
                    end_turn(isolate, facts, rs, ScanOutcome::Continue)
                {
                    return Some(*result);
                }
            }
            Some(boundary_close(rs, e))
        }
    }
}

/// End of a turn: collects past the external step (capped or not); capped memory
/// left over its line fails the run and taints the instance (V8 never size-checks
/// a young large object).
pub(super) fn end_turn(
    isolate: &mut v8::Isolate,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
    outcome: ScanOutcome,
) -> ScanOutcome {
    if facts.reason.get().is_some() {
        return outcome;
    }
    let Some((used, over)) = heap_check(isolate, facts.reason) else {
        return outcome;
    };
    if !over {
        rs.finish_memory = matches!(outcome, ScanOutcome::Finished(_)).then_some(used);
        return outcome;
    }
    facts.reason.set(TerminationReason::Memory);
    rs.finish_memory = Some(used);
    match (&rs.phase, outcome) {
        // The Result already went out: end the tail the way a guard kill does.
        (RunPhase::Grace(_), ScanOutcome::Continue) => finished(Ok(finish_killed_grace(facts, rs))),
        (RunPhase::Grace(_), done) => done,
        _ => finished(Err(rs.fail(RunError::MemoryLimit))),
    }
}

/// The single-run wait timed out: serve the first deadline due by `cut`: a
/// timer fires (a timer tying with the boundary first), a boundary ends the
/// phase. `None` = still in flight; the caller looks at the queue again
/// before the next deadline.
fn deadline_hit(
    isolate: &mut v8::Isolate,
    context: &v8::Global<v8::Context>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
    cut: std::time::Instant,
) -> Option<Result<Output, FailureOutput>> {
    let at = next_deadline(rs).filter(|at| *at <= cut)?;
    if let Some(free) = timer_to_fire(rs, at) {
        // The wait ended where the timer comes due on a free core.
        enter_turn(rs, free);
        let outcome = timer_turn(isolate, context, facts, rs);
        let outcome = end_turn(isolate, facts, rs, outcome);
        leave_turn(rs);
        return match outcome {
            ScanOutcome::Finished(result) => Some(*result),
            ScanOutcome::Continue => None,
        };
    }
    if matches!(rs.phase, RunPhase::Grace(_)) {
        // Two deadlines share the post-Result phase: the stream idle
        // allowance (a real turn — guest cancel cleanup runs) and the
        // waitUntil wall (bookkeeping — the phase may stay open for
        // streams).
        // Whichever is due first; the idle allowance on a tie.
        let wall = wall_instant(rs).filter(|b| *b <= cut);
        if let Some(d) = out_idle_deadline(rs).filter(|d| *d <= cut && wall.is_none_or(|b| *d <= b))
        {
            enter_turn(rs, d);
            let outcome = stream_idle_turn(isolate, context, facts, rs);
            let outcome = end_turn(isolate, facts, rs, outcome);
            leave_turn(rs);
            return match outcome {
                ScanOutcome::Finished(result) => Some(*result),
                ScanOutcome::Continue => None,
            };
        }
        // Counted grace time reaches its cap exactly here.
        enter_turn(rs, wall?);
        let concluded = conclude_grace_wall(rs);
        leave_turn(rs);
        return concluded.map(Ok);
    }
    // Counted wall reaches its cap exactly at the boundary instant.
    let b = wall_instant(rs).unwrap_or(at);
    enter_turn(rs, b);
    Some(boundary_deadline(rs))
}

/// The waitUntil wall expired: record the truncation. Returns the finished
/// Output when nothing else holds the phase open, `None` while outbound
/// streams still do.
pub(super) fn conclude_grace_wall(rs: &mut RunState) -> Option<Output> {
    if let RunPhase::Grace(g) = &mut rs.phase {
        g.grace_status = Some(GraceStatus::Truncated);
    }
    if out_streams_open(rs) {
        return None;
    }
    Some(finish_post_phase(rs))
}

/// The stream idle deadline fired: the host neither read nor cancelled for
/// the whole allowance — cancel every open stream WITH guest cleanup (one
/// turn; the reader-side `StreamEnd` names the timeout), then run the
/// normal phase-end scan.
pub(super) fn stream_idle_turn(
    isolate: &mut v8::Isolate,
    context: &v8::Global<v8::Context>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
) -> ScanOutcome {
    let _turn = TurnGuard::begin(facts.guard, rs);
    let _epoch = BudgetEpoch::enter(rs.active_budget());

    v8::scope!(let scope, isolate);
    let context_local = v8::Local::new(scope, context);
    let scope = &mut v8::ContextScope::new(scope, context_local);

    crate::webtypes::advance_frozen_clock(scope);
    rs.table().current_token.set(rs.token);
    install_cped_rider(scope, rs.token);

    v8::tc_scope!(let scope, scope);
    cancel_all_out_streams(scope, rs, "stream idle timeout");
    scope.perform_microtask_checkpoint();
    finish_turn(scope, facts, rs, true)
}

/// Connection death with outbound streams open: run their guest cleanup
/// (reason `"connection lost"`) as one turn before the boundary close — the
/// host is gone, but the guest's `finally`/cancel semantics hold (Q4).
fn conn_lost_stream_turn(
    isolate: &mut v8::Isolate,
    context: &v8::Global<v8::Context>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
) {
    let _turn = TurnGuard::begin(facts.guard, rs);
    let _epoch = BudgetEpoch::enter(rs.active_budget());

    v8::scope!(let scope, isolate);
    let context_local = v8::Local::new(scope, context);
    let scope = &mut v8::ContextScope::new(scope, context_local);

    crate::webtypes::advance_frozen_clock(scope);
    rs.table().current_token.set(rs.token);
    install_cped_rider(scope, rs.token);

    v8::tc_scope!(let scope, scope);
    cancel_all_out_streams(scope, rs, "connection lost");
    scope.perform_microtask_checkpoint();
}

/// A boundary deadline: wall expiry while suspended is a clean per-run
/// failure — nothing was interrupted mid-JS, so the instance keeps serving
/// (it does not taint). A grace deadline instead ends the run as truncation.
pub(super) fn boundary_deadline(rs: &mut RunState) -> Result<Output, FailureOutput> {
    match rs.phase {
        RunPhase::Starting | RunPhase::Settling { .. } => Err(rs.fail(RunError::WallTimeout)),
        RunPhase::Grace(_) => Ok(finish_post_phase(rs)),
    }
}

/// The run's event source died while it was suspended: fail this run alone,
/// cleanly, without tainting the instance.
pub(super) fn boundary_close(rs: &mut RunState, e: io::Error) -> Result<Output, FailureOutput> {
    match rs.phase {
        RunPhase::Starting | RunPhase::Settling { .. } => {
            Err(rs.fail(RunError::Internal(format!("poll loop socket read: {e}"))))
        }
        RunPhase::Grace(_) => {
            if let RunPhase::Grace(g) = &mut rs.phase {
                if g.error.is_none() {
                    g.error = Some(capped_grace_error(
                        "Error".to_string(),
                        format!("poll loop socket read: {e}"),
                    ));
                }
            }
            Ok(finish_post_phase(rs))
        }
    }
}

/// Where the phase's counted time reaches its wall cap (the waitUntil wall
/// in grace, while undecided). Wall budgets erode on COUNTED time, so the
/// instant is fixed per park and moves with each turn.
pub(super) fn wall_instant(rs: &RunState) -> Option<std::time::Instant> {
    wall_remaining(rs).map(|remaining| counted_reaches(rs, remaining))
}

/// The run's earliest pending-timer deadline, if any. Skips keys an id wrap
/// left behind on the way.
pub(super) fn earliest_timer(rs: &RunState) -> Option<std::time::Instant> {
    due_timer(rs).map(|(due, _)| due)
}

/// The instant the loop must next wake for this run: phase boundary or
/// earliest timer, whichever is sooner (timers participate in grace too —
/// `graceMs` caps them). Heap validity in the multi-run loop is defined
/// against THIS value. A boundary in the backlog before a due timer waits for
/// that timer's instant: an answer that came before the timer goes first.
pub(super) fn next_deadline(rs: &RunState) -> Option<std::time::Instant> {
    let wall = wall_remaining(rs).map(|remaining| rs.parked_at + remaining);
    let idle = match rs.phase {
        RunPhase::Grace(_) => out_idle_deadline(rs),
        _ => None,
    };
    [wall, idle, earliest_timer(rs)].into_iter().flatten().min()
}

/// The start turn. Returns `Continue` with `rs.phase` armed when the run
/// suspends, `Finished` when it completed (or failed) inside the turn.
#[allow(
    clippy::too_many_arguments,
    reason = "the run's state, borrowed piecewise"
)]
fn start_turn(
    isolate: &mut v8::Isolate,
    context: &v8::Global<v8::Context>,
    entry: RunEntry<'_>,
    stub_slots: &mut StubSlots,
    ctx: &CallPhaseCtx<'_>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
) -> ScanOutcome {
    // Every run path enters here: a zero CPU or wall limit is refused.
    for (field, value) in [
        ("cpuTimeMs", rs.limits.cpu_time_ms),
        ("wallTimeMs", rs.limits.wall_time_ms),
    ] {
        if value == 0 {
            return finished(Err(rs.fail(RunError::InvalidPayload(format!(
                "limits.{field} must be > 0"
            )))));
        }
    }

    v8::scope!(let scope, isolate);
    let context_local = v8::Local::new(scope, context);
    let scope = &mut v8::ContextScope::new(scope, context_local);

    // Each turn starts on freshly advanced frozen time — the clock moves
    // only when the runtime regains control at an event.
    crate::webtypes::advance_frozen_clock(scope);

    // This turn executes on the run's behalf: native callbacks attribute to
    // it, and continuations created from here carry its identity even when
    // driven during a co-resident run's turn (the CPED rider).
    rs.table().current_token.set(rs.token);
    install_cped_rider(scope, rs.token);

    // Split the tagged defs into the bridge stubs to install (plain functions,
    // shim handlers) and everything else. Value globals (string exprs,
    // constants, shim wrappers) are installed after the stubs so a shim
    // wrapper's handler stub already exists on globalThis. Each stub carries
    // the public name its bridge records report under: shim handler stubs
    // report under the public global name, everything else as-is.
    let mut bridge_stubs: Vec<BridgeStubSpec> = ctx
        .globals
        .iter()
        .filter_map(|g| {
            g.bridge_stub_name().map(|stub| BridgeStubSpec {
                stub_name: stub.to_string(),
                record_name: match g {
                    HostGlobalDef::Shim { name, .. } => name.clone(),
                    _ => public_record_name(stub).to_string(),
                },
                import_handles: None,
                // Internal stub names (shim handlers) are forced DONT_ENUM by
                // define_global regardless of this flag.
                enumerable: g.enumerable(),
            })
        })
        .collect();

    // Host-module function leaves dispatch through the reserved `__iso4_call`
    // stub. The runtime owns the handle table (id → specifier + path), so it
    // installs the dispatcher itself whenever the declared imports contain at
    // least one function leaf — the client never sends a def for it.
    let import_handles = collect_import_handles(ctx.imports);
    if !import_handles.is_empty() {
        bridge_stubs.push(BridgeStubSpec {
            stub_name: BRIDGE_DISPATCH_GLOBAL.to_string(),
            record_name: BRIDGE_DISPATCH_GLOBAL.to_string(),
            import_handles: Some(Arc::new(import_handles)),
            enumerable: true, // internal name — DONT_ENUM applies regardless
        });
    }

    if !bridge_stubs.is_empty() {
        let link = rs
            .link
            .clone()
            .expect("install_bridge_globals called with bridge-backed globals but no run I/O");
        if let Err(e) = install_bridge_globals(
            scope,
            &bridge_stubs,
            rs.token,
            ctx.table,
            rs.epilogue.map(|e| e.run_id).unwrap_or(0),
            link,
            Arc::clone(&ctx.call_id_counter),
            Arc::clone(&rs.bridge_error),
            rs.limits.max_bridge_call_bytes,
            Arc::new(AtomicU32::new(0)),
            rs.limits.max_bridge_calls,
            Arc::clone(&rs.resolvers),
            rs.start,
            Arc::clone(&rs.bridge_log),
            stub_slots,
        ) {
            return finished(Err(rs.fail(termination_or(facts.reason, e))));
        }
    }

    // Install the value globals (string exprs, constants, shim wrappers)
    // natively. A PrefixRun carrying one is refused by the engine, so for it
    // this is a no-op; its value globals were replayed from the prefix defs.
    if let Err(e) = install_value_globals(scope, ctx.globals) {
        return finished(Err(rs.fail(termination_or(facts.reason, e))));
    }

    // Setup is complete; everything that executes from here on is per-run
    // sandbox input. Disable code generation from strings (eval,
    // new Function) for it: code a prepared module builds at prepare() time
    // is reproducible from its stored source, while strings evaluated here
    // would be production code with no source of record (workerd draws
    // the same line between startup and run time). V8 throws a catchable
    // EvalError at the call site; the run itself continues. On a warm
    // instance the retained context simply stays denied across calls.
    context_local.set_allow_generation_from_strings(false);

    // Arm waitUntil for this run at the same boundary: setup code could
    // not register background work (the slot was None and the call threw);
    // run code now can.
    // SAFETY: `pending` points at the run entry's PendingWork Box.
    unsafe {
        *(*rs.pending.0).slot.borrow_mut() = Some(Vec::new());
    }
    // Arm the streamed-body registry for this run. The codec's rehydration
    // walk reaches it through the isolate's run table + current token.
    // SAFETY: `streams` points at the run entry's StreamTable Box.
    unsafe {
        *(*rs.streams.0).slot.borrow_mut() = Some(StreamTableState {
            streams: HashMap::new(),
            run_id: rs.epilogue.map(|e| e.run_id).unwrap_or(0),
            link: rs.link.clone(),
            brought_by: None,
        });
    }
    // Arm the OUTBOUND registry only for runs that can stream a result out:
    // an epilogue (the early Result carries the handle) and a link to send
    // chunks through. Hold-mode runs stay unarmed — registration fails and
    // the codec reports the existing cannot-cross error.
    if rs.epilogue.is_some() && rs.link.is_some() {
        // SAFETY: `out_streams` points at the run entry's OutStreamTable Box.
        unsafe {
            *(*rs.out_streams.0).slot.borrow_mut() = Some(OutTableState {
                streams: HashMap::new(),
                next_id: 1,
                run_id: rs.epilogue.map(|e| e.run_id).unwrap_or(0),
                link: rs.link.clone(),
                last_activity: std::time::Instant::now(),
            });
        }
    }

    v8::tc_scope!(let scope, scope);

    // A one-off compiles, instantiates and evaluates its module here; a
    // prefix run calls into the module evaluated at instance creation.
    match entry {
        RunEntry::Module { code, filename } => {
            let Some(source_string) = v8::String::new(scope, code) else {
                return finished(Err(rs.fail(RunError::Internal(
                    "failed to intern module source".to_string(),
                ))));
            };
            let Some(filename_str) = v8::String::new(scope, filename) else {
                return finished(Err(
                    rs.fail(RunError::Internal("failed to intern filename".to_string()))
                ));
            };
            let origin = v8::ScriptOrigin::new(
                scope,
                filename_str.into(),
                0,
                0,
                false,
                0,
                None,
                false,
                false,
                true,
                None,
            );
            let mut source = v8::script_compiler::Source::new(source_string, Some(&origin));

            let module = match v8::script_compiler::compile_module(scope, &mut source) {
                Some(m) => m,
                None => {
                    return finished(Err(
                        rs.fail(termination_or(facts.reason, syntax_error(scope)))
                    ));
                }
            };

            // Install the module resolver for this run. After
            // `instantiate_module` returns we inspect `resolve_error` for any
            // non-V8-throwable error recorded inside the resolver (e.g. a source
            // module that failed to compile).
            let _resolver_guard = install_resolver(ResolverContext {
                bindings: ctx.imports.to_vec(),
                module_cache: HashMap::new(),
                pending_meta: Vec::new(),
                resolve_error: None,
            });

            if module
                .instantiate_module(scope, module_resolver_callback)
                .is_none()
            {
                let err = take_resolver()
                    .and_then(|ctx| ctx.resolve_error)
                    .unwrap_or_else(|| RunError::Import(exception_message(scope)));
                return finished(Err(rs.fail(termination_or(facts.reason, err))));
            }

            rs.cpu_budget.enter(); // start measuring active CPU time (compile + scope setup excluded)
            let evaluation = match module.evaluate(scope) {
                Some(value) => value,
                None => {
                    if let Some(err) = rs.bridge_error.get() {
                        return finished(Err(
                            rs.fail(termination_or(facts.reason, owned_bridge_error(err)))
                        ));
                    }
                    let error = match facts.reason.get() {
                        Some(TerminationReason::Wall) => RunError::WallTimeout,
                        Some(TerminationReason::Cpu) => RunError::CpuTimeout,
                        Some(TerminationReason::Memory) => RunError::MemoryLimit,
                        // A hard abort's mid-turn kill (`GuardCtl::abort_executing`).
                        Some(TerminationReason::Abort) => RunError::Aborted,
                        Some(TerminationReason::Import(m)) => RunError::Import(m.to_string()),
                        // Belt-and-suspenders: a terminate with no reason at all.
                        None if facts.cancel_handle.is_execution_terminating() => RunError::Aborted,
                        None => RunError::RuntimeError(Box::new(RuntimeErrorData {
                            name: exception_name(scope),
                            message: exception_message(scope),
                            stack: exception_stack(scope),
                            fields: exception_fields(scope),
                        })),
                    };
                    // Reading the exception can run guest getters.
                    let error = rs.bridge_error.get().map_or(error, owned_bridge_error);
                    return finished(Err(rs.fail(termination_or(facts.reason, error))));
                }
            };

            // One checkpoint immediately after evaluate() so that purely
            // synchronous results settle now, synchronous bridge errors propagate
            // to the module's top-level promise now, and termination exceptions
            // propagate now. For pending bridge calls nothing changes — the
            // resolvers aren't set yet.
            scope.perform_microtask_checkpoint();
            if facts.reason.get().is_some() {
                return finished(Err(rs.fail(reason_error(facts.reason))));
            }

            // ESM Module::Evaluate() always returns a Promise. The try_from is a
            // belt-and-suspenders guard; failure would be an internal V8 bug.
            let Ok(promise) = v8::Local::<v8::Promise>::try_from(evaluation) else {
                return finished(Err(rs.fail(RunError::Internal(
                    "module evaluation did not return a Promise".into(),
                ))));
            };

            rs.phase = RunPhase::Settling {
                root: v8::Global::new(scope, promise),
                module: Some(v8::Global::new(scope, module)),
                call_pending: facts.call.is_some(),
                root_is_call_result: false,
            };
            scan(scope, facts, rs)
        }
        RunEntry::Prefix(prefix_module) => {
            // Prefix run: the prefix module evaluated at instance creation is
            // the call target. Enter the CPU budget here — the one-off path
            // enters it right before evaluate() — so path resolution and the
            // call itself are measured (a path segment can be an accessor).
            rs.cpu_budget.enter();
            let module = v8::Local::new(scope, prefix_module);
            match invoke_requested_call(scope, facts, rs, module) {
                Ok(ScanOutcome::Continue) => scan(scope, facts, rs),
                Ok(done) => done,
                Err(f) => finished(Err(f)),
            }
        }
    }
}

/// One event-driven turn: deliver `msg` to the run, checkpoint, scan.
fn frame_turn(
    isolate: &mut v8::Isolate,
    context: &v8::Global<v8::Context>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
    msg: Inbound,
) -> ScanOutcome {
    let in_grace = matches!(rs.phase, RunPhase::Grace(_));

    // Re-arm the guard and the phase budget for this turn: the delivery
    // below runs guest continuations. Both release on every exit path.
    let _turn = TurnGuard::begin(facts.guard, rs);
    let _epoch = BudgetEpoch::enter(rs.active_budget());

    v8::scope!(let scope, isolate);
    let context_local = v8::Local::new(scope, context);
    let scope = &mut v8::ContextScope::new(scope, context_local);

    // A message arrived — the runtime holds control, so this is an
    // observable I/O boundary: the frozen clock advances before anything of
    // it is delivered into JS, once per turn entry.
    crate::webtypes::advance_frozen_clock(scope);
    rs.table().current_token.set(rs.token);
    install_cped_rider(scope, rs.token);

    v8::tc_scope!(let scope, scope);

    match msg {
        Inbound::BridgeResponse { call_id, result } => {
            // Settle the call's bridge record: round-trip time on
            // the run clock plus the response value's serialized
            // size. Unknown callIds are ignored inside settle().
            let response_value_bytes = match &result {
                Ok(Some(blob)) => blob.len() as u32,
                Ok(None) | Err(_) => 0,
            };
            rs.bridge_log
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .settle(
                    call_id,
                    elapsed_ms(rs.start),
                    result.is_ok(),
                    response_value_bytes,
                );
            // Route to the matching resolver. An unknown callId
            // means a stale frame from a previous run — discard.
            let entry = rs
                .resolvers
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&call_id);
            if let Some(PendingResolver { resolver, asked }) = entry {
                let resolver = v8::Local::new(scope, resolver);
                match result {
                    Ok(value_blob) => {
                        set_brought_by(rs.streams.0, asked);
                        let decoded = match &value_blob {
                            // Absent value slot → the handler
                            // returned nothing.
                            None => Some(v8::undefined(scope).into()),
                            // Web-aware: a bridge handler may
                            // return a Request/Response.
                            Some(bytes) => crate::v8::isolate::deserialize_host_value(scope, bytes),
                        };
                        set_brought_by(rs.streams.0, None);
                        let Some(v8_val) = decoded else {
                            // Same outcome as a data global or call
                            // argument that cannot cross: the run fails.
                            let error = match blob::take_codec_error() {
                                Some(e) => codec_error_to_run_error(e),
                                None => RunError::Internal(
                                    "failed to deserialize response value".to_string(),
                                ),
                            };
                            return finished(Err(rs.fail(termination_or(facts.reason, error))));
                        };
                        resolver.resolve(scope, v8_val);
                    }
                    Err(bridge_err) => {
                        // Reject with a real Error carrying the
                        // handler's name/message/fields, tagged with
                        // a private symbol so the rejected-root arm
                        // can classify an *uncaught* one as
                        // HostBridge. Sandbox code may catch it and
                        // continue — host handler errors are not
                        // run-fatal.
                        let error_obj = host_bridge_error_to_v8(scope, &bridge_err);
                        // Fields too big for the cap end the run for memory.
                        if facts.reason.get().is_some() {
                            return finished(Err(rs.fail(reason_error(facts.reason))));
                        }
                        resolver.reject(scope, error_obj);
                    }
                }
            }
        }
        Inbound::Terminate { .. } => {
            // Mode is irrelevant here: a Terminate that reached the loop is
            // by definition landing at a turn boundary, where soft and hard
            // mean the same clean abandon (hard's extra power — the
            // mid-turn kill — was already applied by the frontend, or there
            // was nothing to kill).
            let run_id = rs.epilogue.map(|e| e.run_id).unwrap_or(0);
            if in_grace {
                // A host Terminate mid-grace (abort during the epilogue):
                // truncate the phase cleanly — the value already shipped.
                crate::log!("[iso4-v8] Terminate received for run {run_id} — truncating grace");
                return finished(Ok(finish_post_phase(rs)));
            }
            // Graceful abort = direct abandon:
            // the run simply stops existing. Its continuations are never
            // driven again, no cleanup slice runs, and nothing is
            // interrupted mid-JS — so the instance is NOT tainted and
            // co-resident runs are unaffected. The failure carries the real
            // telemetry collected so far.
            crate::log!("[iso4-v8] Terminate received for run {run_id} — abandoning");
            return finished(Err(rs.fail(RunError::Aborted)));
        }
        msg @ (Inbound::StreamChunk { .. } | Inbound::StreamEnd { .. }) => {
            if let Err(e) = deliver_stream_frame(scope, rs, msg) {
                return finished(Err(rs.fail(e)));
            }
        }
        Inbound::StreamPull { stream_id, credit } => {
            // Outbound credit grant: production resumes in this turn's scan.
            note_out_credit(rs, stream_id, credit);
        }
        Inbound::StreamCancel { stream_id, reason } => {
            // The host dropped an outbound stream: guest cleanup runs as
            // part of this turn (web-streams cancel semantics), never taint.
            note_out_activity(rs);
            cancel_out_stream(scope, rs, stream_id, &reason, false);
        }
        Inbound::ConnectionLost { .. } => {
            unreachable!("connection loss is a SourceClosed event, never a turn")
        }
    }

    // Advance all pending continuation chains: this is the only place
    // microtasks run (Explicit policy). The resumed code executes until it
    // hits its next await (sending another BridgeCall) or completes.
    scope.perform_microtask_checkpoint();

    finish_turn(scope, facts, rs, in_grace)
}

/// Shared turn tail (frame and timer turns): check for a guard that fired
/// during the checkpoint, then for errors set inside bridge callbacks — both
/// win over the scan.
pub(super) fn finish_turn(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
    in_grace: bool,
) -> ScanOutcome {
    if let Some(r) = facts.reason.get() {
        if in_grace {
            // A mid-turn kill during grace: the caller's taint verdict sees
            // the reason cell; end the phase now instead of idling out the
            // wall — the slot frees immediately.
            return finished(Ok(finish_killed_grace(facts, rs)));
        }
        let error = match r {
            TerminationReason::Wall => RunError::WallTimeout,
            TerminationReason::Cpu => RunError::CpuTimeout,
            TerminationReason::Memory => RunError::MemoryLimit,
            TerminationReason::Abort => RunError::Aborted,
            TerminationReason::Import(m) => RunError::Import(m.to_string()),
        };
        return finished(Err(rs.fail(error)));
    }
    if let Some(err) = rs.bridge_error.get() {
        if in_grace {
            let msg = format!("{err:?}");
            if let RunPhase::Grace(g) = &mut rs.phase {
                if g.error.is_none() {
                    g.error = Some(capped_grace_error("Error".to_string(), msg));
                }
            }
            return finished(Ok(finish_post_phase(rs)));
        }
        return finished(Err(
            rs.fail(termination_or(facts.reason, owned_bridge_error(err)))
        ));
    }

    scan(scope, facts, rs)
}

/// Look at the run's root promise (or grace set) and advance it as far as it
/// will go inside this turn.
fn scan(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
) -> ScanOutcome {
    loop {
        let (root, module, call_pending, root_is_call_result) = match &rs.phase {
            RunPhase::Grace(_) => return grace_scan(scope, facts, rs),
            RunPhase::Starting => unreachable!("scan before the start turn armed a phase"),
            RunPhase::Settling {
                root,
                module,
                call_pending,
                root_is_call_result,
            } => (
                root.clone(),
                module.clone(),
                *call_pending,
                *root_is_call_result,
            ),
        };
        let root_local = v8::Local::new(scope, &root);
        match root_local.state() {
            v8::PromiseState::Pending => {
                // A fatal bridge error set during this run's turns means no
                // BridgeResponse will ever arrive — fail now, not at the
                // wall.
                if let Some(err) = rs.bridge_error.get() {
                    return finished(Err(
                        rs.fail(termination_or(facts.reason, owned_bridge_error(err)))
                    ));
                }
                if rs.source.is_none() && earliest_timer(rs).is_none() {
                    // Pending with no socket and no pending timer —
                    // nothing in the isolate can ever resolve it.
                    let error = match facts.reason.get() {
                        Some(TerminationReason::Wall) => RunError::WallTimeout,
                        Some(TerminationReason::Cpu) => RunError::CpuTimeout,
                        Some(TerminationReason::Memory) => RunError::MemoryLimit,
                        Some(TerminationReason::Abort) => RunError::Aborted,
                        Some(TerminationReason::Import(m)) => RunError::Import(m.to_string()),
                        None => {
                            if root_is_call_result {
                                let path = facts
                                    .call
                                    .map(|c| c.export_path.as_str())
                                    .unwrap_or("<call>");
                                RunError::ExportNotSerializable(format!(
                                    "call \"{path}\" returned a promise that is still pending \
                                     after the poll loop: nothing in the isolate can resolve it"
                                ))
                            } else {
                                RunError::ExportNotSerializable(
                                    "module evaluation promise is still pending after poll loop"
                                        .to_string(),
                                )
                            }
                        }
                    };
                    return finished(Err(rs.fail(error)));
                }
                return ScanOutcome::Continue;
            }
            v8::PromiseState::Rejected => {
                let rejection = root_local.result(scope);
                // A rejection tagged as a host bridge error surfaces as
                // ERR_HOST_BRIDGE with the handler's name/message/fields
                // intact.
                if let Some(err) = host_bridge_error_from_rejection(scope, rejection) {
                    return finished(Err(rs.fail(termination_or(facts.reason, err))));
                }
                if let Some(err) = rs.bridge_error.get() {
                    return finished(Err(
                        rs.fail(termination_or(facts.reason, owned_bridge_error(err)))
                    ));
                }
                let err = runtime_error_from_value(scope, rejection);
                let err = rs.bridge_error.get().map_or(err, owned_bridge_error);
                return finished(Err(rs.fail(termination_or(facts.reason, err))));
            }
            v8::PromiseState::Fulfilled => {
                if call_pending {
                    // The module settled; invoke the requested call (which
                    // may itself suspend on a new root — loop to re-scan).
                    let module_local = v8::Local::new(
                        scope,
                        module.as_ref().expect("call_pending without a module"),
                    );
                    match invoke_requested_call(scope, facts, rs, module_local) {
                        Ok(ScanOutcome::Continue) => continue,
                        Ok(done) => return done,
                        Err(f) => return finished(Err(f)),
                    }
                }
                if root_is_call_result {
                    let value = root_local.result(scope);
                    let exports = match serialize_call_result(scope, facts, rs, value) {
                        Ok(b) => b,
                        Err(f) => return finished(Err(f)),
                    };
                    return build_output_and_maybe_grace(scope, facts, rs, exports, Vec::new());
                }
                // Plain module run: walk the namespace exports.
                let module_local =
                    v8::Local::new(scope, module.as_ref().expect("module run without a module"));
                return extract_module_exports(scope, facts, rs, module_local);
            }
        }
    }
}

/// The common tail of a settled run: the post-serialization termination
/// check, the export size cap, the Output, and the grace decision.
pub(super) fn build_output_and_maybe_grace(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
    exports: Vec<u8>,
    skipped_exports: Vec<String>,
) -> ScanOutcome {
    // Termination only interrupts JS — the serializer's walk of plain data
    // can still complete after a guard fires (the per-export retry loop then
    // skips whatever export the interrupted getter sat on). A produced blob
    // does not make the run a success: the budget was exceeded.
    if facts.reason.get().is_some() {
        return finished(Err(rs.fail(termination_or(
            facts.reason,
            RunError::Internal("terminated during result serialization".to_string()),
        ))));
    }
    // A bridge violation inside a getter never makes the run a success.
    if let Some(err) = rs.bridge_error.get() {
        return finished(Err(rs.fail(owned_bridge_error(err))));
    }

    // ── Export size limit ────────────────────────────────────────────────
    // Measured on the blob itself — the payload that actually crosses the
    // socket. A call's return value is capped by the same limit.
    if rs.limits.max_export_bytes > 0 && exports.len() > rs.limits.max_export_bytes as usize {
        return finished(Err(rs.fail(RunError::ExportTooLarge)));
    }

    // A terminate with NO reason at this point is a routed abort
    // (`abort_executing`) that landed after the last JS left the isolate:
    // nothing was interrupted, but the demux consumed the Terminate frame
    // expecting this run to end. Cancel the pending flag and honor the
    // abort as a boundary abandon — absorbing it into a success Result (or
    // into grace) would silently un-abort the run.
    if facts.reason.get().is_none() && facts.cancel_handle.is_execution_terminating() {
        facts.cancel_handle.cancel_terminate_execution();
        return finished(Err(rs.fail(RunError::Aborted)));
    }

    let mut output = Output {
        exports,
        skipped_exports,
        // SAFETY: `logs` points into the run's live table entry.
        stdout: unsafe { &*rs.logs.0 }.borrow().stdout.clone(),
        // SAFETY: as for `stdout`.
        stderr: unsafe { &*rs.logs.0 }.borrow().stderr.clone(),
        duration_ms: elapsed_ms(rs.start),
        // Stamped by the callers from the shared run state.
        wall_time_ms: 0.0,
        cpu_time_ms: 0.0,
        bridge_calls: Vec::new(),
        background: None,
    };

    // ── waitUntil / outbound streaming ───────────────────────────────────
    // The value is settled and serialized. Two things can keep the run
    // alive past its Result: registered `waitUntil` work (driven under
    // grace budgets), and outbound stream bodies the serialization just
    // registered (the host reads them chunk by chunk). Either one
    // starts the post-Result phase: the Result ships early with the
    // matching flags, and a final RunComplete frame ends the run once both
    // parts are done. A run with neither takes none of these branches.
    // SAFETY: `pending` points at the run entry's PendingWork Box.
    let has_pending = unsafe {
        (*rs.pending.0)
            .slot
            .borrow()
            .as_ref()
            .is_some_and(|set| !set.is_empty())
    };
    let has_grace = has_pending && rs.limits.grace_ms > 0;
    let has_streams = out_streams_open(rs);
    if !has_grace && !has_streams {
        return finished(Ok(output));
    }

    // The run phase is over: its budget and guard come down before grace
    // arms its own, and a lingering termination flag must not kill grace
    // work. The flag is INSPECTED before it is cancelled: a bare terminate
    // here is a routed abort that raced the settled value — honor it as a
    // boundary abandon rather than absorbing it into grace.
    rs.cpu_budget.leave();
    facts.guard.clear();
    let bare_terminate =
        facts.reason.get().is_none() && facts.cancel_handle.is_execution_terminating();
    facts.cancel_handle.cancel_terminate_execution();
    if bare_terminate {
        return finished(Err(rs.fail(RunError::Aborted)));
    }

    // A guard (or a hard abort's kill) may have fired in the microsecond
    // between the settled-value check above and the clear. The whole window
    // is Rust bookkeeping — no JS ran, and the terminate is cancelled
    // before any could — so nothing was interrupted: clear the reason
    // (this run's guard was the only one armed). A raced ABORT is honored
    // as a boundary abandon (silently un-aborting the run would be wrong);
    // a raced limit fire returns the clean success without grace, instead
    // of letting the stale reason truncate grace instantly and name a
    // successful run as an instance-reset culprit.
    if let Some(r) = facts.reason.get() {
        facts.reason.reset();
        if r == TerminationReason::Abort {
            return finished(Err(rs.fail(RunError::Aborted)));
        }
        return finished(Ok(output));
    }

    // The Result goes out before this turn ends: check the heap now.
    let heap = heap_check(scope, facts.reason);
    if let Some((used, true)) = heap {
        facts.reason.set(TerminationReason::Memory);
        rs.finish_memory = Some(used);
        return finished(Err(rs.fail(RunError::MemoryLimit)));
    }

    // Freeze the run-phase telemetry for the early Result, and hand the
    // console buffers over to grace: lines from here on belong to the
    // grace report. The counted clock freezes with it; building and sending
    // the Result belongs to neither phase.
    let frozen_at = std::time::Instant::now();
    if let Some(t) = rs.turn_entered.take() {
        rs.counted += frozen_at.saturating_duration_since(t);
    }
    output.wall_time_ms = dur_ms(rs.counted);
    let run_cpu_ms = rs.cpu_budget.elapsed_ms_precise();
    let now_ms = elapsed_ms(rs.start);
    let run_records = rs
        .bridge_log
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .snapshot(now_ms);
    let run_record_count = run_records.len();
    {
        // SAFETY: transient exclusive access between JS executions.
        let mut l = unsafe { &*rs.logs.0 }.borrow_mut();
        l.stdout.clear();
        l.stderr.clear();
    }

    let early_result_sent = match (rs.epilogue, &rs.link) {
        (Some(spec), Some(link)) => {
            let memory_bytes = spec.report_memory.then(|| {
                heap.map_or_else(|| memory_reading(scope), |(read, _)| read)
                    .memory
            });
            let completion = types::RunCompletion::Success(types::RunSuccessPayload {
                exports: output.exports.clone(),
                skipped_exports: output.skipped_exports.clone(),
                stdout: output.stdout.clone(),
                stderr: output.stderr.clone(),
                duration_ms: output.duration_ms,
                wall_time_ms: output.wall_time_ms,
                cpu_time_ms: run_cpu_ms,
                bridge_calls: run_records,
                memory_bytes,
                background_flags: (u8::from(has_grace)) | (u8::from(has_streams) << 1),
            });
            match link.send(Addr::Run(spec.run_id), Outbound::Result { completion }) {
                Ok(()) => true,
                Err(e) => {
                    // Fall back to hold mode: the Result (without the
                    // pending flag) goes out after grace completes.
                    crate::log!("[iso4-v8] early Result send failed ({e}); holding");
                    false
                }
            }
        }
        _ => false,
    };

    // ── Grace budgets ────────────────────────────────────────────────────
    // CPU: a fresh allotment sized like the run's, so a tight loop inside a
    // continuation is always bounded. The guard writes the REAL reason cell and terminates — a
    // mid-turn kill is a taint, per the fired-guard doctrine. Wall: the
    // grace deadline is a loop boundary — stopping between turns is clean
    // and does not taint.
    let grace_start = std::time::Instant::now();
    let entered_at = rs.counted + grace_start.saturating_duration_since(frozen_at);
    rs.turn_entered = Some(grace_start);
    rs.phase = RunPhase::Grace(Box::new(GraceState {
        output,
        grace_start,
        wall_cap: has_grace.then(|| Duration::from_millis(rs.limits.grace_ms as u64)),
        counted: Duration::ZERO,
        entered_at,
        // A streaming-only phase has no waitUntil work to drive: the grace
        // part starts concluded and the phase is held open by the streams.
        grace_status: if has_grace {
            None
        } else {
            Some(GraceStatus::Settled)
        },
        grace_cpu: Arc::new(CpuBudget::new()),
        grace_cpu_cap: rs.limits.cpu_time_ms,
        error: None,
        early_result_sent,
        run_record_count,
    }));

    // Drain once right away, under the grace budgets — registered work may
    // already be settled, or settle within one checkpoint.
    let _turn = TurnGuard::begin(facts.guard, rs);
    let _epoch = BudgetEpoch::enter(rs.active_budget());
    grace_scan(scope, facts, rs)
}

/// One grace drain: drive the queue, drop settled promises, note the first
/// rejection, decide whether the phase is over. New registrations (a
/// `waitUntil` called from a continuation) land in the same armed slot and
/// are picked up next drain.
fn grace_scan(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
) -> ScanOutcome {
    // Drive whatever the current microtask queue holds before looking.
    scope.perform_microtask_checkpoint();

    // The grace CPU guard writes the REAL reason cell when it kills a
    // runaway continuation (or pull); end the phase the moment that
    // happened instead of idling out the wall — the instance is tainted
    // either way, but the slot frees now.
    if facts.reason.get().is_some() {
        return finished(Ok(finish_killed_grace(facts, rs)));
    }

    // Outbound streams: produce as far as host credit and the guest
    // sources allow — guest pulls run as part of this turn, under the
    // phase budgets.
    drive_out_streams(scope, rs);
    if facts.reason.get().is_some() {
        return finished(Ok(finish_killed_grace(facts, rs)));
    }

    // ── The waitUntil part, while undecided ──────────────────────────────
    let grace_undecided = matches!(&rs.phase, RunPhase::Grace(g) if g.grace_status.is_none());
    if grace_undecided {
        // SAFETY: `pending` points at the run entry's PendingWork Box.
        let taken = unsafe { (*rs.pending.0).slot.borrow_mut().take() };
        let mut still: Vec<v8::Global<v8::Promise>> = Vec::new();
        let mut first_error: Option<(String, String)> = None;
        for g in taken.unwrap_or_default() {
            let p = v8::Local::new(scope, &g);
            match p.state() {
                v8::PromiseState::Pending => still.push(g),
                v8::PromiseState::Rejected => {
                    if first_error.is_none() {
                        let rejection = p.result(scope);
                        first_error = Some(capped_grace_error(
                            error_name_from_value(scope, rejection)
                                .unwrap_or_else(|| "Error".to_string()),
                            error_message_from_value(scope, rejection)
                                .unwrap_or_else(|| "background work failed".to_string()),
                        ));
                    }
                }
                v8::PromiseState::Fulfilled => {}
            }
        }
        let empty = still.is_empty();
        // Re-arm the slot with whatever is still pending.
        // SAFETY: `pending` points at the run entry's PendingWork Box, as at the take above.
        unsafe { *(*rs.pending.0).slot.borrow_mut() = Some(still) };
        // Reading a rejection can run guest getters.
        if facts.reason.get().is_some() {
            return finished(Ok(finish_killed_grace(facts, rs)));
        }

        let grace_ms = rs.limits.grace_ms;
        let live = live_segment(rs);
        let RunPhase::Grace(g) = &mut rs.phase else {
            unreachable!("grace_scan outside grace");
        };
        if g.error.is_none() {
            g.error = first_error;
        }
        if empty {
            g.grace_status = Some(if g.error.is_some() {
                GraceStatus::Failed
            } else {
                GraceStatus::Settled
            });
        } else if g.counted + live >= Duration::from_millis(grace_ms as u64) {
            g.grace_status = Some(GraceStatus::Truncated);
        }
    }

    // ── Phase end: both parts done ───────────────────────────────────────
    let grace_done = matches!(&rs.phase, RunPhase::Grace(g) if g.grace_status.is_some());
    if grace_done && !out_streams_open(rs) {
        return finished(Ok(finish_post_phase(rs)));
    }
    if rs.source.is_none() && earliest_timer(rs).is_none() {
        // No event source, no pending timer: nothing can resolve the rest
        // — waitUntil work or stream credit alike.
        if let RunPhase::Grace(g) = &mut rs.phase {
            g.grace_status.get_or_insert(GraceStatus::Truncated);
        }
        return finished(Ok(finish_post_phase(rs)));
    }
    ScanOutcome::Continue
}

/// [`finish_post_phase`] after a mid-turn kill; a dynamic `import()` keeps
/// its message on the grace report.
fn finish_killed_grace(facts: &RunFacts<'_>, rs: &mut RunState) -> Output {
    if let (Some(TerminationReason::Import(message)), RunPhase::Grace(g)) =
        (facts.reason.get(), &mut rs.phase)
    {
        g.error
            .get_or_insert_with(|| capped_grace_error("Error".to_string(), message.to_string()));
    }
    finish_post_phase(rs)
}

/// End the post-Result phase with the waitUntil part's recorded status
/// (`Truncated` when it never got to decide), closing any streams still
/// open, best-effort and turn-less — the graceful cancel paths (host
/// cancel, idle deadline, connection death) ran their guest cleanup
/// already; this covers truncation, kills, and give-ups.
pub(super) fn finish_post_phase(rs: &mut RunState) -> Output {
    close_out_streams(rs.out_streams.0, "run ended");
    let status = match &rs.phase {
        RunPhase::Grace(g) => g.grace_status.unwrap_or(GraceStatus::Truncated),
        _ => GraceStatus::Truncated,
    };
    finish_grace(rs, status)
}

/// Close out the grace phase: stamp the report (telemetry diff since the
/// early Result) onto the run's held Output. Pure bookkeeping — no JS runs,
/// so boundary events (deadline, socket death) call it without a scope.
fn finish_grace(rs: &mut RunState, status: GraceStatus) -> Output {
    let mut grace_live = live_segment(rs);
    let RunPhase::Grace(g) = &mut rs.phase else {
        unreachable!("finish_grace outside grace");
    };
    // A neighbor's turn can hold a parked run past its waitUntil budget.
    if let (None, None, Some(cap)) = (rs.turn_entered, g.grace_status, g.wall_cap) {
        grace_live = grace_live.min(cap.saturating_sub(g.counted));
    }
    // Grace-only telemetry: records appended after the early snapshot, and
    // the console lines written since the buffers were handed over.
    let all_records = rs
        .bridge_log
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .snapshot(elapsed_ms(rs.start));
    let bridge_calls = all_records
        .get(g.run_record_count..)
        .unwrap_or(&[])
        .to_vec();
    let (stdout, stderr) = {
        // SAFETY: transient access between JS executions.
        let mut l = unsafe { &*rs.logs.0 }.borrow_mut();
        (std::mem::take(&mut l.stdout), std::mem::take(&mut l.stderr))
    };

    let mut output = std::mem::replace(
        &mut g.output,
        Output {
            exports: Vec::new(),
            skipped_exports: Vec::new(),
            stdout: Vec::new(),
            stderr: Vec::new(),
            duration_ms: 0.0,
            wall_time_ms: 0.0,
            cpu_time_ms: 0.0,
            bridge_calls: Vec::new(),
            background: None,
        },
    );
    output.background = Some(GraceReport {
        status,
        duration_ms: elapsed_ms(g.grace_start),
        wall_time_ms: dur_ms(g.counted + grace_live),
        cpu_time_ms: g.grace_cpu.elapsed_ms_precise(),
        stdout,
        stderr,
        bridge_calls,
        error: g.error.take(),
        early_result_sent: g.early_result_sent,
    });
    output
}

/// RAII for the per-turn guard target: set on entry, cleared on drop. The
/// set and the clear serialize with the guard's fire under the target lock,
/// so after a turn ends any fire that beat the clear is visible in the
/// reason cell.
pub(super) struct TurnGuard<'a> {
    guard: &'a InstanceGuard,
}

impl<'a> TurnGuard<'a> {
    pub(super) fn begin(guard: &'a InstanceGuard, rs: &RunState) -> Self {
        let token = rs.token;
        let target = match &rs.phase {
            RunPhase::Starting | RunPhase::Settling { .. } => GuardTarget {
                budget: Arc::clone(&rs.cpu_budget),
                cpu_cap_ms: rs.limits.cpu_time_ms,
                // Enforced mid-turn too. Mid-turn the counted clock runs 1:1
                // with real time, so the remaining budget is an instant.
                wall_deadline: Some({
                    let cap = Duration::from_millis(rs.limits.wall_time_ms as u64);
                    std::time::Instant::now() + cap.saturating_sub(rs.counted)
                }),
            },
            RunPhase::Grace(g) => GuardTarget {
                budget: Arc::clone(&g.grace_cpu),
                cpu_cap_ms: g.grace_cpu_cap,
                // The grace wall is a loop boundary, never a mid-turn kill.
                wall_deadline: None,
            },
        };
        guard.set_for(target, token);
        Self { guard }
    }
}

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        self.guard.clear();
    }
}

/// RAII for one turn's CPU epoch on the phase's budget.
pub(super) struct BudgetEpoch(Arc<CpuBudget>);

impl BudgetEpoch {
    pub(super) fn enter(budget: Arc<CpuBudget>) -> Self {
        budget.enter();
        Self(budget)
    }
}

impl Drop for BudgetEpoch {
    fn drop(&mut self) {
        self.0.leave();
    }
}

/// Cap the error strings carried on a `RunComplete` frame: the
/// rejection message is guest-authored and otherwise unbounded, and the frame
/// has no per-field limits of its own.
pub(super) fn capped_grace_error(name: String, message: String) -> (String, String) {
    let mut name = name;
    let mut message = message;
    name.truncate(name.floor_char_boundary(256));
    if message.len() > 2048 {
        message.truncate(message.floor_char_boundary(2048));
        message.push_str("… [truncated]");
    }
    (name, message)
}

// ── Warm instances ────────────────────────────────────────────────────

/// One call forwarded to a warm instance. Owns everything a run needs: the code/call, the limits, the
/// per-call bridge defs, and the run's I/O.
pub struct CallJob {
    /// The run's table token. 0 = let the runtime allocate one; the session
    /// demux allocates it up front (via [`alloc_run_token`]) so it can route
    /// mid-turn aborts before the instance has even started the run.
    pub token: u64,
    pub limits: Limits,
    /// Bridge-stub defs for this call (re-installed per call).
    pub globals: Vec<types::HostGlobalDef>,
    /// The run's event source and its link to the host.
    pub io: RunIo,
    /// The side channel for this run's console lines.
    pub observer: Arc<dyn Observer>,
    /// The connection's monotonically increasing bridge call-ID counter.
    pub call_id_counter: Arc<AtomicU32>,
    pub call: types::CallSpec,
    /// Per-run identity for the early Result.
    pub epilogue: Option<EpilogueSpec>,
    /// Registry bookkeeping run on the instance's loop thread when the run
    /// finishes, before its completion goes out on the link. Owns the
    /// outcome; direct callers use it to receive the outcome.
    pub release: Option<ReleaseHook>,
    /// Filled with the instance guard's cross-thread face once the isolate
    /// exists, so the run's handle can terminate it mid-turn.
    pub ctl_slot: Option<Arc<OnceLock<GuardCtl>>>,
    /// The first-turn place the call holds, whether it spawned, joined or
    /// reused its instance. Released at its first turn or unstarted completion.
    pub place: Option<crate::v8::Ticket>,
}

/// The release hook a [`CallJob`] can carry: runs on the instance's loop thread
/// when the run finishes and owns the outcome.
pub type ReleaseHook = Box<dyn FnOnce(CallOutcome) + Send>;

/// What the warm layer needs to know after each call on an instance.
pub struct CallOutcome {
    pub result: Result<Output, FailureOutput>,
    /// True when the isolate's state can no longer be trusted: a guard
    /// fired, the call was aborted mid-execution, or a fatal bridge/runtime
    /// error terminated execution. Tainted instances MUST be evicted; only
    /// clean completions (including ordinary uncaught exceptions) leave the
    /// instance reusable.
    pub tainted: bool,
    /// Objects plus buffers after the call (`MemoryReading::memory`):
    /// reported on the Result frame, eviction scoring and idle stats.
    /// `None` for a call answered without a turn.
    pub memory_bytes: Option<u64>,
    /// True only for a cold start whose prefix failed deterministically:
    /// the store marks the prefix broken and the result says `prefix_stage`.
    pub prefix_failed: bool,
    /// False for a call answered before it started: it feeds no sample.
    pub started: bool,
    /// Answered by an abort sweep without a turn: it feeds no sample either.
    pub swept: bool,
}

/// Whether a turn was interrupted mid-JS — the instance-wide taint test:
/// a fired guard, or a termination flag still pending.
pub(super) fn instance_tainted(reason: &ReasonCell, isolate: &mut v8::Isolate) -> bool {
    reason.get().is_some() || reason.bare_terminate() || isolate.is_execution_terminating()
}

/// Run one export call on a retained instance: fresh guards and CPU budget
/// from dispatch to settle, per-call bridge stubs, per-call console caps —
/// the same per-request semantics a one-off run has, minus the isolate boot
/// and prefix evaluation.
#[cfg(test)]
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors run_module; the bundled state is the instance"
)]
pub fn run_call_on_core(
    core: &mut InstanceCore,
    prefix_globals: &[HostGlobalDef],
    limits: Limits,
    globals: &[HostGlobalDef],
    imports: &[ImportBinding],
    io: RunIo,
    call_id_counter: Arc<AtomicU32>,
    call: &types::CallSpec,
) -> CallOutcome {
    let start = std::time::Instant::now();
    let cpu_budget = Arc::new(CpuBudget::new());
    let bridge_log: Arc<Mutex<BridgeCallLog>> = Arc::new(Mutex::new(BridgeCallLog::default()));

    // Per-call reset of the termination-reason slot, then a fresh run entry
    // in the instance's table. The cold-start call adopts the warm-up
    // console output: it belongs to the run that paid for the warm-up, so
    // it appears on one result only. (Warm-up bytes count against the first
    // call's caps.)
    core.reason.reset();
    let token = alloc_run_token();
    let entry = RunCallState::new(
        limits.max_stdout_bytes,
        limits.max_stderr_bytes,
        Arc::new(crate::link::NoopObserver),
        Addr::Run(0),
    );
    if core.warmup_logs_pending {
        core.warmup_logs_pending = false;
        let mut setup = core.run_table.setup_logs.borrow_mut();
        let mut logs = entry.logs.borrow_mut();
        logs.stdout = std::mem::take(&mut setup.stdout);
        logs.stderr = std::mem::take(&mut setup.stderr);
        logs.stdout_bytes = std::mem::take(&mut setup.stdout_bytes);
        logs.stderr_bytes = std::mem::take(&mut setup.stderr_bytes);
    }
    // Pointers into the Boxed entry stay valid for the whole call; the entry
    // is removed (between turns) below before this function returns.
    let logs_ptr: *const RefCell<LogBuffers> = std::ptr::addr_of!(*entry.logs);
    let pending_ptr: *const PendingWork = std::ptr::addr_of!(*entry.pending);
    let streams_ptr: *const StreamTable = std::ptr::addr_of!(*entry.streams);
    let out_streams_ptr: *const OutStreamTable = std::ptr::addr_of!(*entry.out_streams);
    let timers_ptr: *const RefCell<TimerTable> = std::ptr::addr_of!(*entry.timers);
    core.run_table.runs.borrow_mut().insert(token, entry);
    core.run_table.current_token.set(token);

    // The guard target goes up BEFORE anything touches the retained context.
    // The placeholder re-arm below runs `define_own_property` — which never
    // invokes user accessors — but defence in depth: any path that can
    // execute sandbox-authored code on this thread must be under a budget,
    // or hostile prefix or run code could hang its thread forever.
    // (run_call_phase re-arms this target per turn and clears it while the
    // run is parked.)
    let cancel_handle = core.isolate.thread_safe_handle();
    core.guard.set_for(
        GuardTarget {
            budget: Arc::clone(&cpu_budget),
            cpu_cap_ms: limits.cpu_time_ms,
            wall_deadline: (limits.wall_time_ms > 0)
                .then(|| start + Duration::from_millis(limits.wall_time_ms as u64)),
        },
        token,
    );

    // Re-arm throwing placeholders over every bridge-callable name BEFORE
    // the live stubs bind: a name the previous call bound live but this
    // call does not re-bind must throw, not dispatch (the per-run binding
    // is gone either way — the placeholder gives the honest error instead
    // of the stale-reference one).
    let placeholder_result = {
        v8::scope!(let scope, &mut core.isolate);
        let context = v8::Local::new(scope, &core.context);
        let scope = &mut v8::ContextScope::new(scope, context);
        install_prefix_bridge_placeholders(scope, prefix_globals, imports)
    };
    let (mut result, finish_memory) = match placeholder_result {
        Err(error) => (
            Err(failure(
                termination_or(&core.reason, error),
                // SAFETY: the entry inserted into `core.run_table` above stays until the
                // removal below; its `logs` Box keeps this address.
                &unsafe { &*logs_ptr }.borrow(),
                start,
            )),
            None,
        ),
        Ok(()) => run_call_phase(
            &mut core.isolate,
            &core.context,
            RunEntry::Prefix(&core.prefix_module),
            &mut core.stub_slots,
            &core.guard,
            CallPhaseCtx {
                token,
                table: std::ptr::addr_of!(*core.run_table),
                limits: &limits,
                globals,
                imports,
                io,
                call_id_counter,
                call: Some(call),
                start,
                cpu_budget: &cpu_budget,
                bridge_log: &bridge_log,
                reason: &core.reason,
                logs: logs_ptr,
                pending: pending_ptr,
                streams: streams_ptr,
                out_streams: out_streams_ptr,
                timers: timers_ptr,
                epilogue: None,
                cancel_handle: &cancel_handle,
            },
        ),
    };
    // Belt and suspenders: run_call_phase clears the target on every path,
    // and clear-vs-fire serialize under the target lock, so any fire that
    // won a race is already visible in the reason cell for the verdict
    // below — no thread joins.
    core.guard.clear();
    cpu_budget.leave();

    // The stream table was disarmed (and live streams cancelled) by
    // run_call_phase's normal exit; this covers the failure paths that never
    // reached it. Idempotent. Must happen before the entry is removed — the
    // cancel messages read the entry's link.
    close_run_streams(streams_ptr);
    close_out_streams(out_streams_ptr, "run ended");
    // Remove the run's entry: stub Functions sandbox code stashed now fail
    // the token lookup and throw, a between-calls waitUntil throws, and the
    // entry's Globals (resolvers, pending promises) drop here, on the thread
    // that holds the isolate, between turns.
    core.run_table.runs.borrow_mut().remove(&token);
    core.run_table.current_token.set(0);

    // Stamp telemetry exactly as `run_module` does for the one-off path.
    let cpu_time_ms = cpu_budget.elapsed_ms_precise();
    let records = bridge_log
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .finalize(elapsed_ms(start));
    match &mut result {
        Ok(output) => {
            output.cpu_time_ms = cpu_time_ms;
            output.bridge_calls = records;
        }
        Err(f) => {
            f.cpu_time_ms = cpu_time_ms;
            f.bridge_calls = records;
        }
    }

    // Taint verdict: a turn was interrupted mid-JS — and nothing else.
    // A fired guard means terminate_execution ripped arbitrary
    // mid-execution state; a still-pending termination flag means something
    // terminated without the clean paths' cancel (fatal bridge violations
    // set it without a reason). Everything that ends a run BETWEEN turns —
    // a boundary wall expiry, a socket death, a direct-abandon abort, an
    // ordinary uncaught exception — leaves the instance trustworthy and
    // reusable.
    let tainted = instance_tainted(&core.reason, &mut core.isolate);
    // Nothing may carry an unconsumed terminate into the next call.
    core.isolate.cancel_terminate_execution();

    let finish = finish_memory.unwrap_or_else(|| memory_reading(&mut core.isolate));
    CallOutcome {
        result,
        tainted,
        memory_bytes: Some(finish.memory),
        prefix_failed: false,
        started: true,
        swept: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v8::testsupport::*;
    use std::collections::{BTreeMap, BTreeSet};
    // The exports/args/fields slots are V8 serialization blobs; the tests read them
    // back through the test-only value tree in `testval.rs` as `WireValue`.
    use crate::testval::{self, TestValue as WireValue};
    use crate::types::HostModuleNode;

    // ── Basic ESM execution ───────────────────────────────────────────────

    #[test]
    fn basic_arithmetic_returns_result() {
        let out = run_ok("export default 1 + 1");
        assert_eq!(get_default(&out).as_deref(), Some("2"));
    }

    #[test]
    fn string_concatenation_returns_result() {
        let out = run_ok("export default 'hello' + ' world'");
        assert_eq!(get_default(&out).as_deref(), Some("hello world"));
    }

    #[test]
    fn boolean_true_returns_result() {
        let out = run_ok("export default true");
        assert_eq!(get_default(&out).as_deref(), Some("true"));
    }

    #[test]
    fn empty_code_returns_no_default_export() {
        let out = run_ok("");
        assert!(get_default(&out).is_none());
        assert!(export_keys(&out).is_empty());
    }

    // ── ESM exports ──────────────────────────────────────────────────────

    #[test]
    fn export_default_number() {
        let out = run_ok("export default 42");
        assert_eq!(get_default(&out).as_deref(), Some("42"));
    }

    #[test]
    fn export_default_string() {
        let out = run_ok(r#"export default "hello""#);
        assert_eq!(get_default(&out).as_deref(), Some("hello"));
    }

    #[test]
    fn export_default_boolean() {
        let out = run_ok("export default true");
        assert_eq!(get_default(&out).as_deref(), Some("true"));
    }

    #[test]
    fn export_default_null() {
        let out = run_ok("export default null");
        assert_eq!(get_default(&out).as_deref(), Some("null"));
    }

    #[test]
    fn export_default_object() {
        let out = run_ok(r#"export default { x: 1, y: 2 }"#);
        let d = get_default(&out).unwrap();
        // Order is not guaranteed - just check both keys are present.
        assert!(d.contains("x") && d.contains("1"));
        assert!(d.contains("y") && d.contains("2"));
    }

    #[test]
    fn export_default_array() {
        let out = run_ok("export default [1, 2, 3]");
        assert_eq!(get_default(&out).as_deref(), Some("[1,2,3]"));
    }

    #[test]
    fn named_export_single() {
        let out = run_ok("export const answer = 42");
        assert_eq!(get_named(&out, "answer").as_deref(), Some("42"));
    }

    #[test]
    fn named_exports_multiple() {
        let out = run_ok("export const x = 1; export const y = 2");
        assert_eq!(get_named(&out, "x").as_deref(), Some("1"));
        assert_eq!(get_named(&out, "y").as_deref(), Some("2"));
    }

    #[test]
    fn default_and_named_exports_together() {
        let out = run_ok("export default 99; export const label = 'hi'");
        assert_eq!(get_default(&out).as_deref(), Some("99"));
        assert_eq!(get_named(&out, "label").as_deref(), Some("hi"));
    }

    #[test]
    fn no_export_gives_no_default() {
        let out = run_ok("const x = 1");
        assert!(get_default(&out).is_none());
    }

    // ── Async / top-level await ───────────────────────────────────────────

    #[test]
    fn top_level_await_resolves() {
        let out = run_ok("export default await Promise.resolve(7)");
        assert_eq!(get_default(&out).as_deref(), Some("7"));
    }

    #[test]
    fn async_computation_resolves() {
        let out = run_ok(
            r#"
            async function compute() { return 1 + 1; }
            export default await compute();
            "#,
        );
        assert_eq!(get_default(&out).as_deref(), Some("2"));
    }

    #[test]
    fn top_level_await_rejected_promise_is_runtime_error() {
        let err = run_err("export default await Promise.reject(new Error('oops'))");
        assert!(matches!(err, RunError::RuntimeError(_)));
    }

    // ── Error handling ────────────────────────────────────────────────────

    #[test]
    fn syntax_error_is_user_code() {
        let err = run_err("export default (((");
        assert!(
            matches!(&err, RunError::RuntimeError(d) if d.name == "SyntaxError"),
            "got {err:?}"
        );
    }

    #[test]
    fn thrown_error_is_runtime_error() {
        let err = run_err(r#"throw new Error("boom")"#);
        assert!(matches!(err, RunError::RuntimeError(_)));
    }

    #[test]
    fn thrown_error_message_is_preserved() {
        let err = run_err(r#"throw new Error("specific message")"#);
        if let RunError::RuntimeError(inner) = err {
            assert!(inner.message.contains("specific message"));
        } else {
            panic!("expected RuntimeError");
        }
    }

    #[test]
    fn logs_before_throw_are_preserved_on_failure() {
        let failure = run_code(
            r#"
            console.log("before stdout");
            console.error("before stderr");
            throw new Error("boom")
            "#,
            "<iso4>",
            Limits::default(),
        )
        .unwrap_err();

        assert!(matches!(failure.error, RunError::RuntimeError(_)));
        assert!(has_line(&failure.stdout, "before stdout"));
        assert!(has_line(&failure.stderr, "before stderr"));
    }

    #[test]
    fn thrown_string_is_runtime_error() {
        let err = run_err(r#"throw "raw string error""#);
        assert!(matches!(err, RunError::RuntimeError(_)));
    }

    #[test]
    fn runtime_error_includes_stack_trace() {
        let err = run_err(
            r#"
            function inner() { throw new Error("deep"); }
            function outer() { inner(); }
            outer();
            "#,
        );
        if let RunError::RuntimeError(inner) = err {
            assert!(inner.stack.is_some(), "expected a stack trace");
        } else {
            panic!("expected RuntimeError");
        }
    }

    #[test]
    fn reference_error_is_runtime_error() {
        let err = run_err("export default undeclaredVariable");
        assert!(matches!(err, RunError::RuntimeError(_)));
    }

    #[test]
    fn type_error_is_runtime_error() {
        let err = run_err("null.property");
        assert!(matches!(err, RunError::RuntimeError(_)));
    }

    // ── Complex value structures ───────────────────────────────────────────

    /// Helper: look up a key inside a `WireValue::Object`, returning the value.
    fn wire_obj_get(v: &WireValue, key: &str) -> Option<WireValue> {
        if let WireValue::Object(fields) = v {
            fields
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
        } else {
            None
        }
    }

    #[test]
    fn sum_1_to_100_in_nested_object() {
        // Runtime arithmetic + nested object export.
        let out = run_ok(
            r#"
            let sum = 0;
            for (let i = 1; i <= 100; i++) sum += i;
            export default {
                result: sum,
                metadata: { label: "sum_1_to_100", iterations: 100 }
            }
            "#,
        );
        let default_val = get_field(&out, "default").unwrap();
        assert_eq!(
            wire_obj_get(&default_val, "result"),
            Some(WireValue::Number(5050.0))
        );
        let meta = wire_obj_get(&default_val, "metadata").unwrap();
        assert_eq!(
            wire_obj_get(&meta, "label"),
            Some(WireValue::String("sum_1_to_100".to_string()))
        );
        assert_eq!(
            wire_obj_get(&meta, "iterations"),
            Some(WireValue::Number(100.0))
        );
    }

    #[test]
    fn objects_inside_array() {
        let out = run_ok("export default [{ a: 1 }, { b: 2 }, { c: 3 }]");
        let val = get_field(&out, "default").unwrap();
        if let WireValue::Array(items) = val {
            assert_eq!(items.len(), 3);
            assert_eq!(wire_obj_get(&items[0], "a"), Some(WireValue::Number(1.0)));
            assert_eq!(wire_obj_get(&items[1], "b"), Some(WireValue::Number(2.0)));
            assert_eq!(wire_obj_get(&items[2], "c"), Some(WireValue::Number(3.0)));
        } else {
            panic!("expected Array");
        }
    }

    #[test]
    fn object_in_second_object_in_array() {
        // Array → Object → Object nesting.
        let out = run_ok(r#"export default [{ outer: { inner: 42 } }, { x: [1, 2, 3] }]"#);
        let val = get_field(&out, "default").unwrap();
        if let WireValue::Array(items) = val {
            let inner = wire_obj_get(&wire_obj_get(&items[0], "outer").unwrap(), "inner");
            assert_eq!(inner, Some(WireValue::Number(42.0)));
            let arr = wire_obj_get(&items[1], "x").unwrap();
            assert_eq!(
                arr,
                WireValue::Array(vec![
                    WireValue::Number(1.0),
                    WireValue::Number(2.0),
                    WireValue::Number(3.0),
                ])
            );
        } else {
            panic!("expected Array");
        }
    }

    #[test]
    fn deep_alternating_nesting_array_object_array_object() {
        // Object → Array → Object → Array → Number
        let out = run_ok(r#"export default { a: [{ b: [{ c: 42 }, { d: "hello" }] }] }"#);
        let default_val = get_field(&out, "default").unwrap();
        let a = wire_obj_get(&default_val, "a").unwrap();
        if let WireValue::Array(a_items) = a {
            let b = wire_obj_get(&a_items[0], "b").unwrap();
            if let WireValue::Array(b_items) = b {
                assert_eq!(
                    wire_obj_get(&b_items[0], "c"),
                    Some(WireValue::Number(42.0))
                );
                assert_eq!(
                    wire_obj_get(&b_items[1], "d"),
                    Some(WireValue::String("hello".to_string()))
                );
            } else {
                panic!("expected b to be Array");
            }
        } else {
            panic!("expected a to be Array");
        }
    }

    #[test]
    fn multiple_named_exports_with_complex_values() {
        let out = run_ok(
            r#"
            export const nums = [1, 2, 3];
            export const info = { count: 3, total: 6 };
            export default "summary";
            "#,
        );
        assert_eq!(get_default(&out).as_deref(), Some("summary"));
        assert_eq!(
            get_field(&out, "nums"),
            Some(WireValue::Array(vec![
                WireValue::Number(1.0),
                WireValue::Number(2.0),
                WireValue::Number(3.0),
            ]))
        );
        let info = get_field(&out, "info").unwrap();
        assert_eq!(wire_obj_get(&info, "count"), Some(WireValue::Number(3.0)));
        assert_eq!(wire_obj_get(&info, "total"), Some(WireValue::Number(6.0)));
    }

    // ── Cycle detection ───────────────────────────────────────────────────

    #[test]
    fn cyclic_object_roundtrips() {
        // The V8 format has back-references, so a cycle survives intact
        // instead of failing the run.
        let out = run_ok(
            r#"
            const obj = { x: 1 };
            obj.self = obj;
            export default obj;
            "#,
        );
        assert_eq!(
            get_field(&out, "default"),
            Some(WireValue::Object(vec![
                ("x".to_string(), WireValue::Number(1.0)),
                ("self".to_string(), WireValue::Cycle),
            ]))
        );
    }

    #[test]
    fn cyclic_array_roundtrips() {
        let out = run_ok(
            r#"
            const arr = [1, 2, 3];
            arr.push(arr);
            export default arr;
            "#,
        );
        assert_eq!(
            get_field(&out, "default"),
            Some(WireValue::Array(vec![
                WireValue::Number(1.0),
                WireValue::Number(2.0),
                WireValue::Number(3.0),
                WireValue::Cycle,
            ]))
        );
    }

    #[test]
    fn indirect_cycle_array_inside_object_inside_array_roundtrips() {
        // arr → obj → arr (cross-type indirect cycle)
        let out = run_ok(
            r#"
            const arr = [];
            const obj = { arr };
            arr.push(obj);
            export default arr;
            "#,
        );
        assert_eq!(
            get_field(&out, "default"),
            Some(WireValue::Array(vec![WireValue::Object(vec![(
                "arr".to_string(),
                WireValue::Cycle,
            )])]))
        );
    }

    #[test]
    fn indirect_cycle_two_objects_roundtrips() {
        let out = run_ok(
            r#"
            const a = {};
            const b = { a };
            a.b = b;
            export default a;
            "#,
        );
        assert_eq!(
            get_field(&out, "default"),
            Some(WireValue::Object(vec![(
                "b".to_string(),
                WireValue::Object(vec![("a".to_string(), WireValue::Cycle)]),
            )]))
        );
    }

    #[test]
    fn shared_reference_is_not_a_cycle() {
        // The same object appears in two fields but is not cyclic.
        // This must succeed - pop-after-visit ensures no false positive.
        let out = run_ok(
            r#"
            const shared = { x: 1 };
            export default { a: shared, b: shared };
            "#,
        );
        let default_val = get_field(&out, "default").unwrap();
        assert_eq!(
            wire_obj_get(&wire_obj_get(&default_val, "a").unwrap(), "x"),
            Some(WireValue::Number(1.0))
        );
        assert_eq!(
            wire_obj_get(&wire_obj_get(&default_val, "b").unwrap(), "x"),
            Some(WireValue::Number(1.0))
        );
    }

    #[test]
    fn shared_array_reference_is_not_a_cycle() {
        let out = run_ok(
            r#"
            const shared = [1, 2, 3];
            export default { first: shared, second: shared };
            "#,
        );
        let default_val = get_field(&out, "default").unwrap();
        let expected_arr = WireValue::Array(vec![
            WireValue::Number(1.0),
            WireValue::Number(2.0),
            WireValue::Number(3.0),
        ]);
        assert_eq!(
            wire_obj_get(&default_val, "first"),
            Some(expected_arr.clone())
        );
        assert_eq!(wire_obj_get(&default_val, "second"), Some(expected_arr));
    }

    // ── BigInt ────────────────────────────────────────────────────────────

    #[test]
    fn bigint_positive_roundtrips() {
        let out = run_ok("export default 42n");
        assert_eq!(
            get_field(&out, "default"),
            Some(WireValue::BigInt(false, vec![42]))
        );
        assert_eq!(get_default(&out).as_deref(), Some("42"));
    }

    #[test]
    fn bigint_negative_roundtrips() {
        let out = run_ok("export default -100n");
        assert_eq!(
            get_field(&out, "default"),
            Some(WireValue::BigInt(true, vec![100]))
        );
        assert_eq!(get_default(&out).as_deref(), Some("-100"));
    }

    #[test]
    fn bigint_zero_roundtrips() {
        let out = run_ok("export default 0n");
        // V8 word_count() for 0n is 0; words slice is empty.
        let field = get_field(&out, "default").unwrap();
        assert!(
            matches!(field, WireValue::BigInt(false, ref w) if w.is_empty() || w.iter().all(|&x| x == 0))
        );
        assert_eq!(get_default(&out).as_deref(), Some("0"));
    }

    #[test]
    fn bigint_inside_object_roundtrips() {
        // 1_000_000_000_000 = 0xE8D4A51000 which fits in a single u64 word.
        let out = run_ok("export default { count: 1000000000000n }");
        let default_val = get_field(&out, "default").unwrap();
        assert_eq!(
            wire_obj_get(&default_val, "count"),
            Some(WireValue::BigInt(false, vec![1_000_000_000_000u64]))
        );
    }

    #[test]
    fn bigint_larger_than_u64_max_roundtrips() {
        // 2n**64n = 18446744073709551616 — needs 2 words: [0, 1] (LSW first).
        let out = run_ok("export default 2n**64n");
        assert_eq!(
            get_field(&out, "default"),
            Some(WireValue::BigInt(false, vec![0, 1]))
        );
        assert_eq!(get_default(&out).as_deref(), Some("18446744073709551616"));
    }

    #[test]
    fn bigint_negative_larger_than_i64_min_roundtrips() {
        // -(2n**65n) — needs 2 words: [0, 2], sign=true.
        let out = run_ok("export default -(2n**65n)");
        assert_eq!(
            get_field(&out, "default"),
            Some(WireValue::BigInt(true, vec![0, 2]))
        );
        assert_eq!(get_default(&out).as_deref(), Some("-36893488147419103232"));
    }

    #[test]
    fn bigint_inject_via_bridge_roundtrips() {
        // Host returns 2^128 as (sign=false, words=[0,0,1]) in a BridgeResponse.
        // Sandbox exports it back; we verify the round-trip.
        let large = WireValue::BigInt(false, vec![0, 0, 1]); // 2^128
        let (out, h) = run_with_bridge(
            "export default await getBig()",
            "getBig",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            move |s| {
                s.send(bridge_resp_ok(0, &large));
            },
        );
        h.join().unwrap();
        assert_eq!(
            get_field(&out.unwrap(), "default"),
            Some(WireValue::BigInt(false, vec![0, 0, 1]))
        );
    }

    // ── Output metadata ───────────────────────────────────────────────────

    #[test]
    fn duration_ms_is_populated() {
        let out = run_ok("export default 1 + 1");
        // Sub-millisecond runs must report a non-zero fractional duration
        // (microsecond resolution) instead of truncating to 0.
        assert!(out.duration_ms > 0.0);
        assert!(out.duration_ms < 5_000.0);
    }

    // ── Removed globals: WebAssembly, SharedArrayBuffer ─────────────────────

    #[test]
    fn one_off_runs_have_no_webassembly_or_sharedarraybuffer() {
        let out = run_ok("export default [typeof WebAssembly, typeof SharedArrayBuffer].join('|')");
        assert_eq!(get_default(&out).as_deref(), Some("undefined|undefined"));
    }

    #[test]
    fn warm_instance_setup_and_runs_have_no_webassembly() {
        // Deleted before prefix evaluation too: no reference can be captured
        // at prepare() time and handed to run code.
        let prefix = prepared(
            "globalThis.atSetup = [typeof WebAssembly, typeof SharedArrayBuffer].join('|')\n\
             export default () => atSetup + '|' + typeof WebAssembly",
            &[],
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("default", &[]),
        )
        .unwrap();
        assert_eq!(
            value_of(&out),
            WireValue::String("undefined|undefined|undefined".to_string())
        );
    }

    // ── Code generation from strings is a prepare()-time capability ─────────

    #[test]
    fn run_code_cannot_eval_or_new_function() {
        let out = execute(
            "const probe = (fn) => { try { fn(); return 'allowed' } catch (e) { \
               return (e instanceof EvalError) + ':' + e.constructor.name } }\n\
             export default [probe(() => eval('1')), \
               probe(() => new Function('return 1'))].join('|')",
            None,
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        // Catchable EvalError at the call site — the run itself completed.
        assert_eq!(
            get_default(&out).as_deref(),
            Some("true:EvalError|true:EvalError")
        );
    }

    #[test]
    fn prepared_setup_keeps_codegen_and_its_products_stay_callable() {
        // The zod-shaped pattern: setup compiles fast paths from strings at
        // prepare() time; run code calls the compiled functions but cannot
        // generate code of its own.
        let prefix = prepared(
            "globalThis.double = new Function('a', 'return a * 2')\n\
             globalThis.viaEval = eval('(x) => x + 1')\n\
             export default () => { \
               const denied = (() => { try { eval('1'); return 'allowed' } \
                 catch (e) { return e instanceof EvalError } })(); \
               return [double(21), viaEval(41), denied].join('|') }",
            &[],
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("default", &[]),
        )
        .unwrap();
        assert_eq!(value_of(&out), WireValue::String("42|42|true".to_string()));
    }

    // ── waitUntil grace phase (hold mode — no epilogue spec/socket) ─────────

    #[test]
    fn wait_until_work_that_finished_with_the_run_reports_settled() {
        // `await 0` resolves within the run's own microtask drain, so the
        // work (and its console line) completes before the value settles;
        // the grace phase then just confirms the set is settled. Work that
        // genuinely outlives the run is covered by the bridge test below.
        let out = execute(
            "waitUntil((async () => { await 0; console.log('bg done') })())\n\
             export default 'early'",
            None,
            grace_limits(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("early"));
        assert_eq!(out.stdout, vec!["bg done".to_string()]);
        let bg = out.background.expect("grace phase ran");
        assert_eq!(bg.status, GraceStatus::Settled);
        assert!(bg.stdout.is_empty());
        assert!(!bg.early_result_sent);
    }

    #[test]
    fn wait_until_rejection_reports_failed_and_the_run_still_succeeds() {
        let out = execute(
            "waitUntil(Promise.reject(new TypeError('db write failed')))\n\
             export default 1",
            None,
            grace_limits(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        let bg = out.background.expect("grace phase ran");
        assert_eq!(bg.status, GraceStatus::Failed);
        let (name, message) = bg.error.expect("rejection captured");
        assert_eq!(name, "TypeError");
        assert!(message.contains("db write failed"), "{message}");
    }

    #[test]
    fn wait_until_accepts_non_promise_values() {
        let out = execute(
            "waitUntil(42)\nexport default 'ok'",
            None,
            grace_limits(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert_eq!(
            out.background.expect("grace phase ran").status,
            GraceStatus::Settled
        );
    }

    #[test]
    fn grace_ms_zero_disables_the_epilogue() {
        let out = execute(
            "waitUntil(new Promise(() => {}))\nexport default 'ok'",
            None,
            Limits::default(), // grace_ms: 0
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert!(out.background.is_none());
    }

    #[test]
    fn wait_until_throws_a_catchable_error_in_setup_code() {
        let prefix = prepared(
            "globalThis.setupMsg = (() => { \
               try { waitUntil(1); return 'allowed' } catch (e) { return e.message } })()\n\
             export default () => [globalThis.setupMsg, typeof waitUntil].join('|')",
            &[],
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("default", &[]),
        )
        .unwrap();
        let WireValue::String(got) = value_of(&out) else {
            panic!("expected a string value");
        };
        assert!(
            got.contains("only available to run code") && got.ends_with("|function"),
            "{got}"
        );
    }

    #[test]
    fn wait_until_is_importable_from_iso4_runtime() {
        let out = execute(
            "import { waitUntil as wu } from 'iso4:runtime'\n\
             wu((async () => { await 0; console.log('via import') })())\n\
             export default typeof wu",
            None,
            grace_limits(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("function"));
        assert_eq!(out.stdout, vec!["via import".to_string()]);
        assert_eq!(
            out.background.expect("grace phase ran").status,
            GraceStatus::Settled
        );
    }

    #[test]
    fn a_bridge_call_keeps_working_during_grace() {
        // The background task's bridge round trip completes AFTER the value
        // settled: the fire-and-forget frame was written during the run, the
        // response is consumed by the grace poll loop.
        let (out, h) = {
            let (io, host) = test_io();
            let handle = spawn_responder(host, |s| {
                s.send(bridge_resp_ok(0, &WireValue::Number(42.0)));
            });
            let result = execute(
                "waitUntil((async () => { console.log('bg:' + (await myTool())) })())\n\
                 export default 'early'",
                None,
                grace_limits(),
                &[HostGlobalDef::bridge("myTool")],
                &[],
                io,
                Arc::new(AtomicU32::new(0)),
                None,
            );
            (result, handle)
        };
        h.join().unwrap();
        let out = out.unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("early"));
        let bg = out.background.expect("grace phase ran");
        assert_eq!(bg.status, GraceStatus::Settled);
        assert_eq!(bg.stdout, vec!["bg:42".to_string()]);
        assert_eq!(
            bg.bridge_calls.len(),
            0,
            "the call was attempted pre-settle"
        );
    }

    #[test]
    fn an_unresolvable_grace_promise_truncates_cleanly_and_the_core_stays_reusable() {
        // Boundary truncation (nothing to drive, no socket) is not a taint:
        // no JS was interrupted, the instance keeps serving calls.
        init_platform();
        let mut core = create_instance_core(
            PrefixSpec {
                code: "export function park() { waitUntil(new Promise(() => {})); return 1 }\n\
                       export function probe() { return typeof waitUntil }",
                filename: "<prefix>",
                globals: &[],
                code_cache: None,
            },
            &[],
            0,
            crate::v8::OomRunLabel::NONE,
            None,
        )
        .expect("core");
        let outcome = run_call_on_core(
            &mut core,
            &[],
            grace_limits(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("park", &[]),
        );
        assert!(!outcome.tainted, "boundary truncation must not taint");
        let out = outcome.result.expect("run succeeded");
        assert_eq!(
            out.background.expect("grace ran").status,
            GraceStatus::Truncated
        );

        let second = run_call_on_core(
            &mut core,
            &[],
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("probe", &[]),
        );
        let out = second
            .result
            .expect("instance reusable after clean truncation");
        assert_eq!(value_of(&out), WireValue::String("function".to_string()));
        assert!(out.background.is_none());
    }

    #[test]
    fn prefix_code_may_use_codegen() {
        evaluate_prefix(
            "globalThis.f = new Function('return 1'); eval('2')",
            &[],
            &[],
        )
        .unwrap();
    }

    // Top-level `await` in a prefix needs the microtask queue drained
    // after module evaluation.

    #[test]
    fn prefix_top_level_await_settles() {
        let prefix = prepared(
            "globalThis.a = await Promise.resolve(40)\n\
             globalThis.b = await new Response('x').text()\n\
             export default () => [globalThis.a + 1, globalThis.b].join('|')",
            &[],
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("default", &[]),
        )
        .unwrap();
        assert_eq!(value_of(&out), WireValue::String("41|x".to_string()));
    }

    #[test]
    fn prefix_top_level_await_in_plain_exports_settles() {
        // The common bundled-handler shapes: the awaited value lands in a
        // module binding (or is discarded), not on globalThis. A prefix's
        // namespace is where calls resolve, so nothing else observes these
        // bindings — the point is that precompile itself succeeds. The
        // failure never depended on where the value lands, only on the
        // module evaluation promise.
        for code in [
            "export const a = await 1",
            "export default await 1",
            "const a = await 1",
            "await 1",
            "export default await (async () => 1)()",
        ] {
            let result = evaluate_prefix(code, &[], &[]);
            assert!(
                result.is_ok(),
                "prefix {code:?} failed: {:?}",
                result.err().map(|f| f.error)
            );
        }
    }

    #[test]
    fn prefix_imported_module_with_top_level_await_settles() {
        // Top-level await inside an *imported* source module resolves as part
        // of the same module-graph evaluation promise as the prefix itself.
        let imports = [source_import(
            "lib:config",
            "export const config = await Promise.resolve({ level: 3 })",
        )];
        let prefix = prepared(
            "import { config } from 'lib:config'; globalThis.level = config.level\n\
             export default () => globalThis.level",
            &[],
            &imports,
        );
        let out = execute_with_prefix(
            prefix,
            Limits::default(),
            &[],
            &imports,
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("default", &[]),
        )
        .unwrap();
        assert_eq!(value_of(&out), WireValue::Number(3.0));
    }

    #[test]
    fn prefix_chained_top_level_awaits_settle() {
        // Chained awaits all resolve within one checkpoint — a checkpoint
        // drains the whole queue, newly enqueued microtasks included.
        let prefix = prepared(
            "let n = 0; for (let i = 0; i < 10; i++) { n = await Promise.resolve(n + 1) } \
             globalThis.n = n\n\
             export default () => globalThis.n",
            &[],
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("default", &[]),
        )
        .unwrap();
        assert_eq!(value_of(&out), WireValue::Number(10.0));
    }

    #[test]
    fn prefix_rejected_top_level_await_is_runtime_error() {
        let err = evaluate_prefix(
            r#"await Promise.reject(new Error("prefix rejected"))"#,
            &[],
            &[],
        )
        .unwrap_err();
        assert!(matches!(err.error, RunError::RuntimeError(_)));
    }

    #[test]
    fn prefix_never_settling_prefix_fails_with_did_not_settle() {
        let err = evaluate_prefix("await new Promise(() => {})", &[], &[]).unwrap_err();
        assert!(matches!(err.error, RunError::PrefixDidNotSettle(_)));
    }

    // Bridge callables exist while a prefix evaluates as throwing placeholders:
    // referencing them works, calling them is ERR_PREFIX_BRIDGE_CALL.

    #[test]
    fn prefix_calling_bridge_global_fails_with_prefix_bridge_call() {
        let globals = [HostGlobalDef::bridge("fetch")];
        // Awaited and fire-and-forget-at-top-level both throw synchronously
        // inside the placeholder, before any await could park the module.
        for code in [
            "await fetch('https://example.com')",
            "fetch('https://example.com')",
        ] {
            let err = evaluate_prefix(code, &globals, &[]).unwrap_err();
            match err.error {
                RunError::PrefixBridgeCall(msg) => {
                    assert!(msg.contains("bridge global 'fetch'"), "message: {msg}");
                }
                other => panic!("expected PrefixBridgeCall for {code:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn runtime_internals_are_hidden_from_enumeration_but_reachable() {
        // The `__iso4_*` plumbing (dispatcher, shim handler keys) must
        // not surface through enumeration — the celld accident class is
        // generic sandbox code enumerating the global and invoking every key.
        // The names stay reachable by string (hygiene, not secrecy), and
        // host-declared names stay enumerable like `fetch` in a browser.
        init_platform();
        let (io, host) = test_io();
        let globals = [HostGlobalDef::Shim {
            name: "fetch".to_string(),
            shim: "(raw) => raw".to_string(),
            handler_name: "__iso4_fetch_h".to_string(),
            enumerable: true,
        }];
        let imports = [host_import(
            "tools:search",
            vec![("query", HostModuleNode::Function)],
        )];
        let out = execute(
            "const internals = (list) => list.filter((k) => k.startsWith('__iso4_'))\n\
             const forIn = []\n\
             for (const k in globalThis) forIn.push(k)\n\
             export default [\n\
               internals(Object.keys(globalThis)).length,\n\
               internals(forIn).length,\n\
               typeof globalThis['__iso4_call'],\n\
               typeof globalThis['__iso4_fetch_h'],\n\
               Object.keys(globalThis).includes('fetch'),\n\
             ].join('|')",
            None,
            Limits::default(),
            &globals,
            &imports,
            io,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        drop(host);
        assert_eq!(
            get_default(&out).as_deref(),
            Some("0|0|function|function|true")
        );
    }

    #[test]
    fn a_non_enumerable_global_is_hidden_but_callable() {
        // The host's per-global opt-out. Hidden names stay reachable
        // (hygiene, not secrecy); undeclared-flag names stay enumerable.
        init_platform();
        let (io, host) = test_io();
        let globals = [
            HostGlobalDef::Bridge {
                name: "hiddenTool".to_string(),
                enumerable: false,
            },
            HostGlobalDef::StringExpr {
                name: "HIDDEN_CONST".to_string(),
                expr: "41".to_string(),
                enumerable: false,
            },
            HostGlobalDef::bridge("visibleTool"),
        ];
        let out = execute(
            "const keys = Object.keys(globalThis)\n\
             export default [\n\
               keys.includes('hiddenTool'),\n\
               keys.includes('HIDDEN_CONST'),\n\
               keys.includes('visibleTool'),\n\
               typeof hiddenTool,\n\
               HIDDEN_CONST + 1,\n\
             ].join('|')",
            None,
            Limits::default(),
            &globals,
            &[],
            io,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        drop(host);
        assert_eq!(
            get_default(&out).as_deref(),
            Some("false|false|true|function|42")
        );
    }

    #[test]
    fn a_non_enumerable_global_has_the_same_surface_at_prepare_and_run_time() {
        // The between-runs placeholder installs with the declared flag, so
        // enumeration inside the prefix and inside a run agree.
        init_platform();
        let (io, host) = test_io();
        let globals = [HostGlobalDef::Bridge {
            name: "tool".to_string(),
            enumerable: false,
        }];
        let prefix = prepared(
            "globalThis.prefixEnumerated = Object.keys(globalThis).includes('tool')\n\
             globalThis.prefixType = typeof tool\n\
             export default () => [prefixEnumerated, prefixType, \
               Object.keys(globalThis).includes('tool'), typeof tool].join('|')",
            &globals,
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Limits::default(),
            &globals,
            &[],
            io,
            Arc::new(AtomicU32::new(0)),
            &call_spec("default", &[]),
        )
        .unwrap();
        drop(host);
        assert_eq!(
            value_of(&out),
            WireValue::String("false|function|false|function".to_string())
        );
    }

    #[test]
    fn prefix_calling_shim_global_fails_with_prefix_bridge_call() {
        let globals = [HostGlobalDef::Shim {
            name: "fetch".to_string(),
            shim: "(raw) => raw".to_string(),
            handler_name: "__iso4_fetch_h".to_string(),
            enumerable: true,
        }];
        let err = evaluate_prefix("await fetch('https://example.com')", &globals, &[]).unwrap_err();
        match err.error {
            // The placeholder sits under the handler name but reports the
            // public name — the user called `fetch`, not `__iso4_fetch_h`.
            RunError::PrefixBridgeCall(msg) => {
                assert!(msg.contains("bridge global 'fetch'"), "message: {msg}");
            }
            other => panic!("expected PrefixBridgeCall, got {other:?}"),
        }
    }

    #[test]
    fn prefix_calling_host_import_function_fails_with_prefix_bridge_call() {
        let imports = [host_import(
            "tools:search",
            vec![("query", HostModuleNode::Function)],
        )];
        let err = evaluate_prefix(
            "import { query } from 'tools:search'; await query('dogs')",
            &[],
            &imports,
        )
        .unwrap_err();
        assert!(matches!(err.error, RunError::PrefixBridgeCall(_)));
    }

    #[test]
    fn prefix_bridge_global_is_visible_but_not_callable() {
        // typeof matches run() code, and stashing a reference is fine — only
        // the call is rejected.
        let globals = [HostGlobalDef::bridge("fetch")];
        let prefix = prepared(
            "globalThis.kind = typeof fetch\nexport default () => globalThis.kind",
            &globals,
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("default", &[]),
        )
        .unwrap();
        assert_eq!(value_of(&out), WireValue::String("function".to_string()));
    }

    /// The web classes are native `FunctionTemplate`s restored into every
    /// run's context; a closure the prefix creates over them must still
    /// work when a call on the same instance invokes it.
    #[test]
    fn web_globals_are_usable_from_prefix_code() {
        let prefix = prepared(
            "globalThis.mk = () => new Response('hi', { status: 201 })\n\
             export default () => { const r = globalThis.mk(); \
               return [r instanceof Response, r.status, r.headers.get('content-type')].join('|') }",
            &[],
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("default", &[]),
        )
        .unwrap();
        assert_eq!(
            value_of(&out),
            WireValue::String("true|201|text/plain;charset=UTF-8".to_string())
        );
    }

    /// A live web-type instance created by prefix code must be visible to
    /// a call on the instance (and validate cleanly at prepare() time).
    #[test]
    fn a_live_instance_in_the_prefix_is_visible_to_a_call() {
        for expr in [
            "new Response('x', { status: 201 })",
            "new Request('https://ex.com/a')",
            "new Headers([['content-type', 'text/plain']])",
        ] {
            let prefix_src =
                format!("globalThis.v = {expr}\nexport default () => typeof globalThis.v");
            evaluate_prefix(&prefix_src, &[], &[])
                .unwrap_or_else(|_| panic!("a prefix with a live {expr} must evaluate"));
            let out = execute_with_prefix(
                PrefixSpec {
                    code: &prefix_src,
                    filename: "<prefix>",
                    globals: &[],
                    code_cache: None,
                },
                Limits::default(),
                &[],
                &[],
                RunIo::None,
                Arc::new(AtomicU32::new(0)),
                &call_spec("default", &[]),
            )
            .unwrap_or_else(|_| panic!("run with a prefix holding {expr} must not fail"));
            assert_eq!(
                value_of(&out),
                WireValue::String("object".to_string()),
                "{expr}"
            );
        }
    }

    /// A call constructing a `Response` in a prefix run must still
    /// serialize through the host-object path on the way out.
    #[test]
    fn a_response_built_in_a_prefix_run_still_serializes() {
        let prefix = prepared(
            "export default () => new Response('body', { status: 418, headers: { 'x-a': 'b' } })",
            &[],
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("default", &[]),
        )
        .unwrap();
        // The export blob carries a host object; the host decodes it. Here we
        // only assert the run succeeded and produced one export — decoding is
        // covered on the TS side.
        assert!(!out.exports.is_empty(), "expected a serialized export");
    }

    #[test]
    fn execute_with_prefix_runs_on_fresh_instances_do_not_share_mutations() {
        let prefix = prepared(
            "globalThis.counter = 0\n\
             export function bump() { globalThis.counter = 99; return 1 }\n\
             export function read() { return globalThis.counter }",
            &[],
            &[],
        );
        execute_with_prefix(
            prefix,
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("bump", &[]),
        )
        .unwrap();
        let out = execute_with_prefix(
            prefix,
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("read", &[]),
        )
        .unwrap();
        assert_eq!(value_of(&out), WireValue::Number(0.0));
    }

    #[test]
    fn execute_with_prefix_complex_prefix_computation() {
        let prefix = prepared(
            r#"const sq = {}; for (let i = 0; i <= 10; i++) sq[i] = i * i; globalThis.sq = sq;
               export default () => globalThis.sq[7]"#,
            &[],
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("default", &[]),
        )
        .unwrap();
        assert_eq!(value_of(&out), WireValue::Number(49.0));
    }

    #[test]
    fn execute_with_prefix_console_is_available_in_run_code() {
        let prefix = prepared(
            r#"export default () => { console.log("hello from run code"); return 1 }"#,
            &[],
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("default", &[]),
        )
        .unwrap();
        assert!(out.stdout.iter().any(|l| l.contains("hello from run code")));
    }

    #[test]
    fn execute_with_prefix_run_code_runtime_error_is_reported() {
        let prefix = prepared(
            r#"export default () => { throw new Error("run code failed") }"#,
            &[],
            &[],
        );
        let err = execute_with_prefix(
            prefix,
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("default", &[]),
        )
        .unwrap_err();
        assert!(matches!(err.error, RunError::RuntimeError(_)));
    }

    // ── AbortSignal / cancellation ────────────────────────────────────────
    // Requires AbortSignal threading through run_code.

    #[test]
    #[ignore = "requires signal/abort support"]
    #[expect(clippy::todo, reason = "ignored stub: abort signals are not supported")]
    fn aborted_signal_before_run_is_err_aborted() {
        // If the caller aborts the signal before the run starts, the result
        // should be ERR_ABORTED immediately without executing any JS.
        // TODO: pass a pre-aborted signal into run_code and assert ERR_ABORTED.
        todo!()
    }

    #[test]
    #[ignore = "requires signal/abort support"]
    #[expect(clippy::todo, reason = "ignored stub: abort signals are not supported")]
    fn aborted_signal_during_async_run_is_err_aborted() {
        // Signal is aborted while the sandbox is mid-execution (e.g., waiting
        // on a host bridge call). Rust calls terminate_execution().
        todo!()
    }

    // ── Export size limit ─────────────────────────────────────────────────

    #[test]
    fn export_exceeding_size_limit_is_err_export_too_large() {
        // User code exports a string whose serialised blob exceeds
        // maxExportBytes. The run must fail with ExportTooLarge instead of
        // sending a huge payload over the wire.
        let limits = Limits {
            max_export_bytes: 64, // tiny — any non-trivial export will exceed it
            ..Limits::default()
        };
        let err = run_code(r#"export default "x".repeat(100)"#, "<iso4>", limits)
            .unwrap_err()
            .error;
        assert!(
            matches!(err, RunError::ExportTooLarge),
            "expected ExportTooLarge, got {err:?}"
        );
    }

    #[test]
    fn export_within_size_limit_succeeds() {
        // Exporting a value that fits within maxExportBytes must succeed.
        let limits = Limits {
            max_export_bytes: 1024 * 1024, // 1 MiB
            ..Limits::default()
        };
        let out = run_code("export default 42", "<iso4>", limits).unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("42"));
    }

    #[test]
    fn export_size_limit_zero_means_no_limit() {
        // max_export_bytes = 0 disables the cap entirely.
        let limits = Limits {
            max_export_bytes: 0,
            ..Limits::default()
        };
        // Export a reasonably large value — should succeed when cap is off.
        let out = run_code(r#"export default "x".repeat(10_000)"#, "<iso4>", limits).unwrap();
        assert!(get_default(&out).is_some());
    }

    // ── ERR_UNDECLARED_BINDING ────────────────────────────────────────────

    #[test]
    #[ignore = "covered by prefix.rs prefix_run_globals_may_only_rebind_declared_bridge_stubs and e2e.test.ts"]
    #[expect(clippy::todo, reason = "stub; the check is tested elsewhere")]
    fn run_with_undeclared_binding_is_error() {
        // prefix.call() passes a global name that was not declared at
        // prepare() time. Must fail with ERR_UNDECLARED_BINDING instead
        // of silently installing an unexpected global into the instance's
        // context.
        todo!()
    }

    // ── Warm instances: call-to-call isolation and warm-up ───────────────

    /// A bridge stub stashed by sandbox code on one call must
    /// NOT dereference freed per-call state when invoked on a later call —
    /// the slot is disarmed between calls, so the stashed function throws a
    /// catchable error instead of a use-after-free. Without the disarm, the
    /// stub would dereference a freed `GlobalCallbackData` (and write to a
    /// stale socket fd).
    #[test]
    fn stashed_bridge_stub_is_disarmed_on_the_next_call() {
        init_platform();
        let mut core = create_instance_core(
            PrefixSpec {
                code: "export function stash() { globalThis.saved = g; return 1 }\n\
                       export function poke() { \
                         let r; try { globalThis.saved(); r = 'called' } catch (e) { r = 'threw' } \
                         return r }",
                filename: "<prefix>",
                globals: &[HostGlobalDef::bridge("g")],
                code_cache: None,
            },
            &[],
            0,
            crate::v8::OomRunLabel::NONE,
            None,
        )
        .expect("prefix warms up");

        // Call 1 binds `g` live and sandbox code stashes the reference. It
        // never calls `g`, so no bridge frame is written — the socket just
        // has to be a valid fd for the stub to install.
        let (io, _host) = test_io();
        let out1 = run_call_on_core(
            &mut core,
            &[HostGlobalDef::bridge("g")],
            Limits::default(),
            &[HostGlobalDef::bridge("g")],
            &[],
            io,
            Arc::new(AtomicU32::new(0)),
            &call_spec("stash", &[]),
        );
        assert!(!out1.tainted);
        assert!(out1.result.is_ok());

        // Call 2 does not rebind `g` (no socket): the stashed stub's slot is
        // disarmed. Invoking it must throw catchably, not crash.
        let out2 = run_call_on_core(
            &mut core,
            &[HostGlobalDef::bridge("g")],
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("poke", &[]),
        );
        assert!(!out2.tainted, "a caught throw is a clean completion");
        let out = out2.result.expect("call 2 completes");
        assert_eq!(value_of(&out), WireValue::String("threw".to_string()));
    }

    /// Run code can plant a hostile accessor under a bridge-global name;
    /// the next call's placeholder re-arm must overwrite it WITHOUT invoking
    /// the setter. A re-arm through `[[Set]]` would run the setter; a looping
    /// setter would hang the instance thread until the CPU guard fired.
    #[test]
    fn hostile_setter_under_a_bridge_name_does_not_hijack_rearm() {
        init_platform();
        let mut core = create_instance_core(
            PrefixSpec {
                code: "export function plant() { \
                         Object.defineProperty(globalThis, 'g', \
                           { configurable: true, set() { for (;;) {} }, get() { return 1 } }); \
                         return 1 }\n\
                       export function seven() { return 7 }",
                filename: "<prefix>",
                globals: &[HostGlobalDef::bridge("g")],
                code_cache: None,
            },
            &[],
            0,
            crate::v8::OomRunLabel::NONE,
            None,
        )
        .expect("prefix warms up");

        // Call 1 replaces `g` with a setter that would loop forever if invoked.
        let out1 = run_call_on_core(
            &mut core,
            &[HostGlobalDef::bridge("g")],
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("plant", &[]),
        );
        assert!(!out1.tainted);
        assert!(out1.result.is_ok());

        // Call 2's re-arm defines `g` = placeholder via DefineOwnProperty,
        // which does not trigger the setter — so the call completes cleanly
        // and quickly instead of hanging / CPU-timing-out.
        let out2 = run_call_on_core(
            &mut core,
            &[HostGlobalDef::bridge("g")],
            Limits {
                cpu_time_ms: 2_000,
                wall_time_ms: 5_000,
                ..Default::default()
            },
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("seven", &[]),
        );
        assert!(!out2.tainted, "the setter must not run during re-arm");
        assert_eq!(value_of(&out2.result.unwrap()), WireValue::Number(7.0));
    }

    /// Blowing the heap cap during warm-up reports `ERR_MEMORY_LIMIT`,
    /// not the time-shaped `ERR_WARMUP_LIMIT`.
    #[test]
    fn warmup_memory_blowout_reports_memory_limit() {
        init_platform();
        let result = create_instance_core(
            PrefixSpec {
                // Two 6 MB backing stores under an 8 MB cap (each fits the size cap).
                code: "globalThis.hog = [new Uint8Array(6 << 20), new Uint8Array(6 << 20)]",
                filename: "<prefix>",
                globals: &[],
                code_cache: None,
            },
            &[],
            8,
            crate::v8::OomRunLabel::NONE,
            None,
        );
        let Err(failure) = result else {
            panic!("prefix exceeds the cap but warmed up");
        };
        assert!(
            matches!(failure.error, RunError::MemoryLimit),
            "expected MemoryLimit, got {:?}",
            failure.error
        );
    }

    /// The size cap holds during warm-up too: one buffer above it is the
    /// guest's RangeError, not MemoryLimit, and a caught one warms up fine.
    #[test]
    fn warmup_buffer_above_the_cap_is_a_range_error() {
        init_platform();
        let warm = |code| {
            create_instance_core(
                PrefixSpec {
                    code,
                    filename: "<prefix>",
                    globals: &[],
                    code_cache: None,
                },
                &[],
                32,
                crate::v8::OomRunLabel::NONE,
                None,
            )
        };
        let Err(failure) = warm("globalThis.big = new Uint8Array(64 << 20)") else {
            panic!("a buffer above the cap warmed up");
        };
        assert!(
            matches!(&failure.error, RunError::RuntimeError(d) if d.name == "RangeError"),
            "expected RangeError, got {:?}",
            failure.error
        );
        let caught = "try { globalThis.big = new Uint8Array(64 << 20) } catch {}";
        assert!(warm(caught).is_ok(), "a caught refusal warms up");
    }

    /// Prefix `console.log` output is delivered on the cold-start call's
    /// result (the run that paid for warm-up), then cleared — not dropped.
    #[test]
    fn warmup_console_output_appears_on_the_first_call_only() {
        init_platform();
        let mut core = create_instance_core(
            PrefixSpec {
                code: "console.log('boot diagnostics')\nexport default () => 1",
                filename: "<prefix>",
                globals: &[],
                code_cache: None,
            },
            &[],
            0,
            crate::v8::OomRunLabel::NONE,
            None,
        )
        .expect("prefix warms up");

        let first = run_call_on_core(
            &mut core,
            &[],
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("default", &[]),
        )
        .result
        .expect("first call");
        assert!(
            first.stdout.iter().any(|l| l.contains("boot diagnostics")),
            "cold-start call carries the prefix's warm-up log, got {:?}",
            first.stdout
        );

        let second = run_call_on_core(
            &mut core,
            &[],
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("default", &[]),
        )
        .result
        .expect("second call");
        assert!(
            !second.stdout.iter().any(|l| l.contains("boot diagnostics")),
            "warm-up log must not repeat on later calls, got {:?}",
            second.stdout
        );
    }

    /// CHARACTERIZATION of a KNOWN gap, not a guarantee: a promise
    /// whose resolver is stashed on `globalThis` in one run, then resolved in
    /// a later run, runs its `.then` continuation DURING that later run and
    /// observes the later run's state. This is the cross-run confused-deputy —
    /// the leftover continuation looks globals up by name and reaches the new
    /// run's freshly re-bound bindings. Pinned so the behavior can't shift
    /// silently until run-id gated host effects fix it, at which
    /// point this test flips to assert refusal.
    #[test]
    fn stale_continuation_runs_in_the_next_call_and_sees_its_state() {
        init_platform();
        let mut core = create_instance_core(
            PrefixSpec {
                code: "export function arm() { \
                         const p = new Promise(r => { globalThis.res = r }); \
                         p.then(() => { globalThis.leaked = globalThis.marker }); \
                         return 1 }\n\
                       export function fire() { globalThis.marker = 'run2-secret'; globalThis.res(); return 1 }\n\
                       export function read() { return globalThis.leaked ?? 'not-set' }",
                filename: "<prefix>",
                globals: &[],
                code_cache: None,
            },
            &[],
            0,
            crate::v8::OomRunLabel::NONE,
            None,
        )
        .expect("prefix warms up");

        // Run 1: stash a resolver and queue a continuation that copies whatever
        // `globalThis.marker` holds WHEN IT EVENTUALLY RUNS. The promise never
        // settles this run, so the continuation stays queued into the isolate.
        let run1 = run_call_on_core(
            &mut core,
            &[],
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("arm", &[]),
        );
        assert!(!run1.tainted);
        assert!(run1.result.is_ok());

        // Run 2: set a marker, then resolve run 1's promise. Run 1's
        // continuation fires at run 2's microtask checkpoint and reads run 2's
        // marker — run 1's code executing inside run 2's call.
        let run2 = run_call_on_core(
            &mut core,
            &[],
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("fire", &[]),
        );
        assert!(!run2.tainted);
        assert!(run2.result.is_ok());

        // Run 3: observe what run 1's continuation captured — run 2's marker.
        let run3 = run_call_on_core(
            &mut core,
            &[],
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("read", &[]),
        )
        .result
        .expect("run 3");
        assert_eq!(
            value_of(&run3),
            WireValue::String("run2-secret".to_string()),
            "run 1's continuation ran during run 2 and observed run 2's state \
             (cross-run confused-deputy)"
        );
    }

    // ── Kills and bridge violations ──────────────────────────────────────

    /// Execute `code` with bridge global `myTool` on a socket nobody answers.
    fn run_with_silent_bridge(code: &str, limits: Limits) -> Result<Output, FailureOutput> {
        let (io, _host) = test_io();
        execute(
            code,
            None,
            limits,
            &[HostGlobalDef::bridge("myTool")],
            &[],
            io,
            Arc::new(AtomicU32::new(0)),
            None,
        )
    }

    fn silent_limits() -> Limits {
        Limits {
            wall_time_ms: 5_000,
            ..Default::default()
        }
    }

    #[test]
    fn no_error_field_getter_runs_after_a_cpu_kill() {
        let failure = run_with_silent_bridge(
            "const e = new Error('x')\n\
             e.a = { get g() { for (;;) {} } }\n\
             e.b = { get h() { myTool('after'); return 2 } }\n\
             throw e",
            Limits {
                cpu_time_ms: 50,
                ..silent_limits()
            },
        )
        .unwrap_err();
        assert!(
            matches!(failure.error, RunError::CpuTimeout),
            "got {:?}",
            failure.error
        );
        assert!(
            failure.bridge_calls.is_empty(),
            "got {:?}",
            failure.bridge_calls
        );
    }

    #[test]
    fn a_cpu_kill_inside_a_bridge_argument_getter_wins_over_the_bridge_error() {
        let failure = run_with_silent_bridge(
            "await myTool({ get a() { for (;;) {} } })\nexport default 1",
            Limits {
                cpu_time_ms: 50,
                ..silent_limits()
            },
        )
        .unwrap_err();
        assert!(
            matches!(failure.error, RunError::CpuTimeout),
            "got {:?}",
            failure.error
        );
    }

    #[test]
    fn an_uncloneable_bridge_argument_is_export_not_serializable() {
        let failure = run_with_silent_bridge(
            "await myTool(new Proxy({}, {}))\nexport default 1",
            silent_limits(),
        )
        .unwrap_err();
        assert!(
            matches!(failure.error, RunError::ExportNotSerializable(_)),
            "got {:?}",
            failure.error
        );
    }

    #[test]
    fn a_bridge_call_queued_by_a_sync_call_belongs_to_that_call() {
        init_platform();
        let defs = [HostGlobalDef::bridge("g")];
        let mut core = create_instance_core(
            PrefixSpec {
                code: "let n = 0\n\
                       export function leak() { Promise.resolve().then(() => g('leak')); return 1 }\n\
                       export function bump() { return ++n }",
                filename: "<prefix>",
                globals: &defs,
                code_cache: None,
            },
            &[],
            0,
            crate::v8::OomRunLabel::NONE,
            None,
        )
        .expect("prefix warms up");
        let (io, host) = test_io();
        // Joined after the call: the message must be sent during it.
        let responder = spawn_responder(host, |_| {});
        let leak = call_spec("leak", &[]);
        let first = run_call_on_core(
            &mut core,
            &defs,
            Limits::default(),
            &defs,
            &[],
            io,
            Arc::new(AtomicU32::new(0)),
            &leak,
        );
        responder.join().unwrap();
        assert!(!first.tainted);
        let out = first.result.expect("leak returns");
        assert_eq!(out.bridge_calls.len(), 1, "the queued call is this call's");

        let bump = call_spec("bump", &[]);
        let second = run_call_on_core(
            &mut core,
            &defs,
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &bump,
        );
        assert!(!second.tainted);
        let out = second.result.expect("the next call is clean");
        assert_eq!(value_of(&out), WireValue::Number(1.0));
        assert!(out.bridge_calls.is_empty());
    }

    #[test]
    fn multibyte_grace_errors_are_capped_on_a_char_boundary() {
        let out = execute(
            "waitUntil(Promise.reject(Object.assign(new Error('€'.repeat(3000)), { name: '€'.repeat(100) })))\n\
             export default 1",
            None,
            grace_limits(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        let (name, message) = out
            .background
            .expect("grace ran")
            .error
            .expect("error kept");
        assert_eq!(name, "€".repeat(85));
        assert_eq!(message, format!("{}… [truncated]", "€".repeat(682)));
    }

    #[test]
    fn a_bridge_violation_inside_a_getter_names_itself_and_leaks_no_terminate() {
        init_platform();
        let defs = [HostGlobalDef::bridge("tool")];
        let prefix = "let n = 0\n\
            export function bump() { return ++n }\n\
            export function oneGetter() { return { get a() { tool(() => 1); return 1 } } }\n\
            export function twoGetters() { return { get a() { tool(() => 1); return 1 }, get b() { return 2 } } }\n\
            export function errFields() { const e = new Error('x'); e.a = { get g() { tool(() => 1); return 1 } }; e.b = { get h() { return 2 } }; throw e }\n\
            export function argGetter() { tool({ get a() { tool(() => 1); return 1 }, get b() { return 2 } }); return 1 }";
        let mut core = create_instance_core(
            PrefixSpec {
                code: prefix,
                filename: "<prefix>",
                globals: &defs,
                code_cache: None,
            },
            &[],
            0,
            crate::v8::OomRunLabel::NONE,
            None,
        )
        .expect("prefix warms up");
        for export in ["oneGetter", "twoGetters", "errFields", "argGetter"] {
            let (io, host) = test_io();
            let call = call_spec(export, &[]);
            let outcome = run_call_on_core(
                &mut core,
                &defs,
                Limits::default(),
                &defs,
                &[],
                io,
                Arc::new(AtomicU32::new(0)),
                &call,
            );
            assert!(
                outcome.tainted,
                "{export}: an interrupted instance is tainted"
            );
            let error = outcome.result.expect_err(export).error;
            assert!(
                matches!(error, RunError::FunctionArgumentNotSupported),
                "{export}: got {error:?}"
            );
            assert!(
                host.recv_timeout(Duration::ZERO).is_none(),
                "{export}: no bridge message was sent"
            );

            // Even reused, the instance carries no terminate into the next call.
            let bump = call_spec("bump", &[]);
            let next = run_call_on_core(
                &mut core,
                &defs,
                Limits::default(),
                &[],
                &[],
                RunIo::None,
                Arc::new(AtomicU32::new(0)),
                &bump,
            );
            assert!(!next.tainted, "{export}: the next call is clean");
            assert!(next.result.is_ok(), "{export}: the next call succeeds");
        }
    }

    // ── Import failures ──────────────────────────────────────────────────

    const DYN_IMPORT_MSG: &str = "dynamic import() is not supported: 'lodash'";

    fn expect_import(err: &RunError) -> &str {
        match err {
            RunError::Import(m) => m,
            other => panic!("expected Import, got {other:?}"),
        }
    }

    #[test]
    fn unknown_import_names_the_specifier() {
        match run_err("import x from 'lodash'; export default x") {
            RunError::ModuleNotFound(m) => assert_eq!(m, "Cannot find module 'lodash'"),
            other => panic!("expected ModuleNotFound, got {other:?}"),
        }
    }

    #[test]
    fn unknown_nested_import_names_its_importer() {
        let imports = [source_import(
            "src:a",
            "import b from 'missing:b'; export default b",
        )];
        let err = run_with_source_imports("import a from 'src:a'; export default a", &imports)
            .unwrap_err();
        match err {
            RunError::ModuleNotFound(m) => {
                assert_eq!(m, "Cannot find module 'missing:b' imported from 'src:a'")
            }
            other => panic!("expected ModuleNotFound, got {other:?}"),
        }
    }

    #[test]
    fn a_missing_named_export_is_an_import_error() {
        let imports = [host_import(
            "tools",
            vec![(
                "yes",
                HostModuleNode::Data(testval::to_blob(&WireValue::Number(1.0))),
            )],
        )];
        let err = run_with_source_imports(
            "import { nope } from 'tools'; export default nope",
            &imports,
        )
        .unwrap_err();
        let m = expect_import(&err);
        assert!(
            m.contains("does not provide an export named 'nope'"),
            "V8's message is kept: {m}"
        );
    }

    #[test]
    fn a_source_import_that_fails_to_compile_is_user_code() {
        let imports = [source_import("src:bad", "export const = ;")];
        let err = run_with_source_imports("import x from 'src:bad'; export default x", &imports)
            .unwrap_err();
        assert!(
            matches!(&err, RunError::RuntimeError(d) if d.name == "SyntaxError" && d.message.contains("src:bad")),
            "got {err:?}"
        );
    }

    #[test]
    fn dynamic_import_at_top_level_ends_the_run_through_try_catch() {
        let failure = run_code(
            "let caught = false\n\
             try { await import('lodash') } catch { caught = true }\n\
             export default caught",
            "<iso4>",
            Limits::default(),
        )
        .unwrap_err();
        assert_eq!(expect_import(&failure.error), DYN_IMPORT_MSG);
        assert!(failure.cpu_time_ms <= failure.wall_time_ms + 0.001);
        assert!(failure.cpu_time_ms <= failure.duration_ms);
    }

    #[test]
    fn dynamic_import_without_await_cannot_be_swallowed() {
        let failure = run_code(
            "import('lodash').catch(() => {})\n\
             console.log('after')\n\
             export default 1",
            "<iso4>",
            Limits::default(),
        )
        .unwrap_err();
        assert_eq!(expect_import(&failure.error), DYN_IMPORT_MSG);
        assert!(
            failure.stdout.is_empty(),
            "nothing runs after the import() call"
        );
    }

    #[test]
    fn dynamic_import_in_an_async_function_ends_the_run() {
        let err = run_err(
            "async function load() { await 0; try { return await import('lodash') } catch { return 'swallowed' } }\n\
             export default await load().catch(() => 'swallowed')",
        );
        assert_eq!(expect_import(&err), DYN_IMPORT_MSG);
    }

    #[test]
    fn dynamic_import_in_a_timer_callback_ends_the_run() {
        let err = run_err(
            "export default await new Promise(r => setTimeout(() => {\n\
               try { import('lodash') } catch {}\n\
               r('swallowed')\n\
             }, 1))",
        );
        assert_eq!(expect_import(&err), DYN_IMPORT_MSG);
    }

    #[test]
    fn dynamic_import_in_a_called_export_ends_the_run() {
        let err = run_call(
            "export function f() { try { import('lodash') } catch {} return 1 }",
            "f",
            &[],
        )
        .unwrap_err();
        assert_eq!(expect_import(&err), DYN_IMPORT_MSG);
    }

    #[test]
    fn dynamic_import_after_a_bridge_await_ends_the_run() {
        let (out, h) = run_with_bridge(
            "await myTool()\n\
             try { await import('lodash') } catch {}\n\
             export default 'swallowed'",
            "myTool",
            Limits {
                wall_time_ms: 10_000,
                ..Default::default()
            },
            |s| {
                s.send(bridge_resp_ok(0, &WireValue::Number(1.0)));
            },
        );
        h.join().unwrap();
        let failure = out.unwrap_err();
        assert_eq!(expect_import(&failure.error), DYN_IMPORT_MSG);
        assert_eq!(failure.bridge_calls.len(), 1, "the bridge record survives");
    }

    #[test]
    fn dynamic_import_in_a_prefix_fails_evaluation() {
        let failure = evaluate_prefix(
            "try { await import('lodash') } catch {}\nexport default 1",
            &[],
            &[],
        )
        .unwrap_err();
        assert_eq!(expect_import(&failure.error), DYN_IMPORT_MSG);
    }

    #[test]
    fn dynamic_import_in_a_prefix_fails_warm_up() {
        init_platform();
        let Err(failure) = create_instance_core(
            PrefixSpec {
                code: "try { import('lodash') } catch {}",
                filename: "<prefix>",
                globals: &[],
                code_cache: None,
            },
            &[],
            0,
            crate::v8::OomRunLabel::NONE,
            None,
        ) else {
            panic!("a prefix calling import() cannot warm up");
        };
        assert_eq!(expect_import(&failure.error), DYN_IMPORT_MSG);
    }

    #[test]
    fn dynamic_import_on_a_warm_core_taints_it() {
        init_platform();
        let mut core = create_instance_core(
            PrefixSpec {
                code: "export function f() { try { import('lodash') } catch {} return 1 }",
                filename: "<prefix>",
                globals: &[],
                code_cache: None,
            },
            &[],
            0,
            crate::v8::OomRunLabel::NONE,
            None,
        )
        .expect("prefix warms up");
        let call = call_spec("f", &[]);
        let outcome = run_call_on_core(
            &mut core,
            &[],
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call,
        );
        assert!(outcome.tainted, "an interrupted instance must be discarded");
        assert_eq!(
            expect_import(&outcome.result.unwrap_err().error),
            DYN_IMPORT_MSG
        );
    }

    #[test]
    fn dynamic_import_during_grace_ends_the_phase_with_its_message() {
        init_platform();
        let mut core = create_instance_core(
            PrefixSpec {
                code: "export default () => { \
                         waitUntil(new Promise(r => setTimeout(r, 1)).then(() => import('lodash')).catch(() => {})); \
                         return 'early' }",
                filename: "<prefix>",
                globals: &[],
                code_cache: None,
            },
            &[],
            0,
            crate::v8::OomRunLabel::NONE,
            None,
        )
        .expect("core");
        let outcome = run_call_on_core(
            &mut core,
            &[],
            grace_limits(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("default", &[]),
        );
        assert!(outcome.tainted);
        let out = outcome.result.expect("the value settled before grace");
        assert_eq!(value_of(&out), WireValue::String("early".to_string()));
        let bg = out.background.expect("grace ran");
        assert_eq!(bg.status, GraceStatus::Truncated);
        assert_eq!(
            bg.error,
            Some(("Error".to_string(), DYN_IMPORT_MSG.to_string()))
        );
    }

    #[test]
    fn a_long_specifier_is_capped_in_the_message() {
        let err = run_err("try { import('€'.repeat(100_000)) } catch {}\nexport default 1");
        let expected = format!("dynamic import() is not supported: '{}…'", "€".repeat(256));
        assert_eq!(expect_import(&err), expected);
    }

    #[test]
    fn a_long_specifier_is_capped_on_the_grace_report() {
        init_platform();
        let mut core = create_instance_core(
            PrefixSpec {
                code: "export default () => { \
                         waitUntil(new Promise(r => setTimeout(r, 1)).then(() => import('€'.repeat(3000))).catch(() => {})); \
                         return 1 }",
                filename: "<prefix>",
                globals: &[],
                code_cache: None,
            },
            &[],
            0,
            crate::v8::OomRunLabel::NONE,
            None,
        )
        .expect("core");
        let outcome = run_call_on_core(
            &mut core,
            &[],
            grace_limits(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("default", &[]),
        );
        let bg = outcome
            .result
            .expect("value settled")
            .background
            .expect("grace ran");
        let expected = format!("dynamic import() is not supported: '{}…'", "€".repeat(256));
        assert_eq!(bg.error, Some(("Error".to_string(), expected)));
    }

    #[test]
    fn dynamic_import_in_a_bridge_argument_getter_is_an_import_error() {
        let failure = run_with_silent_bridge(
            "await myTool({ get g() { try { import('lodash') } catch {} return 1 } })\n\
             export default 'swallowed'",
            silent_limits(),
        )
        .unwrap_err();
        assert_eq!(expect_import(&failure.error), DYN_IMPORT_MSG);
    }

    #[test]
    fn no_error_field_getter_runs_after_a_dynamic_import() {
        let failure = run_with_silent_bridge(
            "const e = new Error('x')\n\
             e.a = { get g() { try { import('lodash') } catch {} return 1 } }\n\
             e.b = { get h() { myTool('after'); return 2 } }\n\
             throw e",
            silent_limits(),
        )
        .unwrap_err();
        assert_eq!(expect_import(&failure.error), DYN_IMPORT_MSG);
        assert!(
            failure.bridge_calls.is_empty(),
            "got {:?}",
            failure.bridge_calls
        );
    }

    #[test]
    fn dynamic_import_in_a_thrown_errors_message_getter_is_an_import_error() {
        let err = run_err(
            "const e = new Error('x')\n\
             Object.defineProperty(e, 'message', { get() { import('lodash'); return 'm' } })\n\
             throw e",
        );
        assert_eq!(expect_import(&err), DYN_IMPORT_MSG);
    }

    #[test]
    fn no_export_getter_runs_after_a_dynamic_import() {
        let failure = run_code(
            "export const a = { get g() { try { import('lodash') } catch {} return 1 } }\n\
             export const b = { get h() { console.log('ran'); return 2 } }",
            "<iso4>",
            Limits::default(),
        )
        .unwrap_err();
        assert_eq!(expect_import(&failure.error), DYN_IMPORT_MSG);
        assert!(failure.stdout.is_empty(), "got {:?}", failure.stdout);
    }

    #[test]
    fn nothing_runs_after_a_dynamic_import_inside_console_rendering() {
        let failure = run_code(
            "console.log({ toJSON() { try { import('lodash') } catch {} return 1 } })\n\
             console.log('after')\n\
             export default 1",
            "<iso4>",
            Limits::default(),
        )
        .unwrap_err();
        assert_eq!(expect_import(&failure.error), DYN_IMPORT_MSG);
        assert!(failure.stdout.is_empty(), "got {:?}", failure.stdout);
    }

    #[test]
    fn a_sync_call_that_queues_a_dynamic_import_fails_itself() {
        let err = run_call(
            "export function f() { Promise.resolve().then(() => import('lodash')); return 1 }",
            "f",
            &[],
        )
        .unwrap_err();
        assert_eq!(expect_import(&err), DYN_IMPORT_MSG);
    }

    // ── One-off turns driven by hand ─────────────────────────────────────

    /// A one-off with the bridge global `myTool`, driven turn by turn on
    /// the calling thread; `done` gets its result.
    fn hand_run(
        code: &str,
    ) -> (
        OneoffRun,
        TestHost,
        crossbeam_channel::Receiver<Result<Output, FailureOutput>>,
    ) {
        let (io, host) = test_io();
        let (tx, done) = crossbeam_channel::bounded(1);
        let run = OneoffRun::new(
            code.to_string(),
            "<iso4>".to_string(),
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 20_000,
                ..Default::default()
            },
            vec![HostGlobalDef::bridge("myTool")],
            Vec::new(),
            io,
            0,
            Arc::new(AtomicU32::new(0)),
            None,
            None,
            Arc::new(crate::link::NoopObserver),
            None,
            None,
            Box::new(move |result, _, _| {
                tx.send(result).ok();
                None
            }),
        );
        (run, host, done)
    }

    fn reply(host: &TestHost, value: f64) {
        match host.recv() {
            Outbound::BridgeCall { call_id, .. } => {
                host.send(bridge_resp_ok(call_id, &WireValue::Number(value)));
            }
            other => panic!("expected a BridgeCall, got {other:?}"),
        }
    }

    #[test]
    fn a_reset_reports_a_parked_wait_only_up_to_the_grace_budget() {
        crate::v8::init_platform();
        std::thread::spawn(|| {
            let (mut run, _host, _done) = hand_run("waitUntil(myTool()); export default 1");
            run.limits.grace_ms = 600_000;
            assert!(matches!(run.turn(), Step::Park(_)));
            let hour = Duration::from_secs(3_600);
            let now = std::time::Instant::now();
            let rs = &mut run.live.as_mut().expect("parked").turn.rs;
            // The report of a run that counted 400 ms before it parked.
            let mut report = |status, parked_at, turn_entered| {
                let RunPhase::Grace(g) = &mut rs.phase else {
                    panic!("the run is not in grace");
                };
                g.early_result_sent = true;
                g.grace_start = now - hour;
                g.counted = Duration::from_millis(400);
                g.grace_status = status;
                rs.parked_at = parked_at;
                rs.turn_entered = turn_entered;
                let reset = rs.fail(RunError::InstanceReset {
                    cause: crate::v8::ResetCause::Cpu,
                    culprit_run_id: 7,
                });
                let kept = rs.keep_sent_result(Err(reset));
                let out = kept.unwrap_or_else(|f| panic!("{:?}", f.error));
                out.background.expect("a grace report")
            };

            let over = report(None, now - hour, None);
            assert_eq!(over.wall_time_ms, 600_000.0, "the budget, no more");
            assert!(over.duration_ms >= 3_600_000.0, "{}", over.duration_ms);
            // Parked at an instant still to come, it has waited for exactly 0 ms.
            let under = report(None, now + hour, None);
            assert_eq!(under.wall_time_ms, 400.0, "below the budget");
            // The budget no longer binds once the work is decided, nor a turn.
            let decided = report(Some(GraceStatus::Settled), now - hour, None);
            assert!(decided.wall_time_ms >= 3_600_400.0, "decided");
            let in_turn = report(None, now, Some(now - hour));
            assert!(in_turn.wall_time_ms >= 3_600_400.0, "in a turn");

            assert!(run.answer(RunError::Aborted), "its isolate is left");
            assert!(matches!(run.turn(), Step::Done));
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_run_ended_while_queued_is_not_starting_when_it_answers() {
        use std::sync::atomic::{AtomicU64, Ordering};
        for swept in [false, true] {
            let starting = Arc::new(AtomicU64::new(0));
            let (run, host, _done) = hand_run("export default 1");
            let mut run = run.with_starting(Some(crate::v8::Starting::new(&starting, 64)));
            let (tx, at_answer) = crossbeam_channel::bounded(1);
            let counter = Arc::clone(&starting);
            run.on_done = Some(Box::new(move |_, _, _| {
                tx.send(counter.load(Ordering::Relaxed)).ok();
                None
            }));
            host.send(Inbound::Terminate {
                mode: crate::types::TerminateMode::Soft,
            });
            if swept {
                assert!(!run.answer(RunError::Aborted));
            } else {
                assert!(matches!(run.turn(), Step::Done));
            }
            assert_eq!(at_answer.recv().unwrap(), 0, "swept={swept}");
        }
    }

    #[test]
    fn memory_work_asked_for_between_turns_runs_in_the_next_turn() {
        crate::v8::init_platform();
        // A thread that locks an isolate must start after V8 is initialized.
        std::thread::spawn(|| {
            let (mut run, host, done) = hand_run(
                "await myTool(); let x = 0; for (let i = 0; i < 1000; i++) x += i;\n\
                 await myTool(); export default x;",
            );
            assert!(matches!(run.turn(), Step::Park(_)));
            let alloc = Arc::clone(&run.live.as_ref().expect("parked").alloc);
            // Queued while no thread holds the isolate: the next lock() clears V8's flag.
            alloc.request(crate::v8::isolate::WORK_CHECK);
            reply(&host, 1.0);
            assert!(matches!(run.turn(), Step::Park(_)));
            assert_eq!(
                alloc.work.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "the check never ran"
            );
            assert!(!alloc.pending.load(std::sync::atomic::Ordering::SeqCst));
            reply(&host, 2.0);
            while matches!(run.turn(), Step::Park(_)) {}
            let out = done
                .recv()
                .unwrap()
                .unwrap_or_else(|f| panic!("{:?}", f.error));
            assert_eq!(get_default(&out).as_deref(), Some("499500"));
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_reply_held_past_a_core_wait_goes_between_the_timers_around_it() {
        crate::v8::init_platform();
        std::thread::spawn(|| {
            let (mut run, host, done) = hand_run(
                "const order = [];\n\
                 setTimeout(() => order.push('t1'), 10);\n\
                 setTimeout(() => order.push('t2'), 300);\n\
                 myTool().then(() => order.push('reply'));\n\
                 await new Promise((r) => setTimeout(r, 350));\n\
                 export default order.join(',');",
            );
            assert!(matches!(run.turn(), Step::Park(_)));
            // The reply arrives after t1 is due and well before t2.
            std::thread::sleep(Duration::from_millis(50));
            reply(&host, 1.0);
            // The core stays busy past every timer before the run's next turn.
            std::thread::sleep(Duration::from_millis(450));
            while matches!(run.turn(), Step::Park(_)) {}
            let out = done
                .recv()
                .unwrap()
                .unwrap_or_else(|f| panic!("{:?}", f.error));
            assert_eq!(get_default(&out).as_deref(), Some("t1,reply,t2"));
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_timer_set_on_a_clock_that_is_ahead_waits_that_much_longer() {
        crate::v8::init_platform();
        std::thread::spawn(|| {
            const AHEAD: Duration = Duration::from_secs(60);
            let (mut run, host, _done) =
                hand_run("await myTool(); await new Promise((r) => setTimeout(r, 10));");
            assert!(matches!(run.turn(), Step::Park(_)));
            // As after the system's clock was set back.
            {
                let live = run.live.as_mut().expect("parked");
                let mut locker = live.isolate.lock();
                v8::scope!(let scope, &mut *locker);
                let context = v8::Local::new(scope, &live.context);
                let scope = &mut v8::ContextScope::new(scope, context);
                let ahead = crate::webtypes::wall_now_ms() + AHEAD.as_secs_f64() * 1e3;
                crate::webtypes::advance_frozen_clock_to(scope, ahead);
            }
            reply(&host, 1.0);
            assert!(matches!(run.turn(), Step::Park(_)));
            let rs = &run.live.as_ref().expect("parked").turn.rs;
            let (due, counted) = due_timer(rs).expect("the timer waits");
            assert!(due > std::time::Instant::now() + AHEAD - Duration::from_secs(20));
            // SAFETY: `timers` points into the run's live table entry.
            let (_, asked) = unsafe { &*rs.timers.0 }
                .borrow_mut()
                .peek_deadline()
                .expect("the timer waits");
            let asked = asked.expect("a later turn set it");
            assert!(asked > AHEAD - Duration::from_secs(20));
            assert!(asked < AHEAD + Duration::from_secs(20));
            assert_eq!(counted, due);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn grace_deadlines_are_served_in_their_order() {
        crate::v8::init_platform();
        std::thread::spawn(|| {
            // When the stream's allowance ends beside the wall: the run looks once
            // both are over, or at the wall when the allowance goes on.
            for (before, after) in [(50, 0), (0, 50), (0, 60_000)] {
                // The cleanup of the abandoned stream settles the background work.
                let (mut run, host, done) = hand_run(
                    "export function stream() {\n\
                       let settle; waitUntil(new Promise((r) => { settle = r; }));\n\
                       async function* g() {\n\
                         try { yield new Uint8Array(300000); yield new Uint8Array(1); }\n\
                         finally { settle(); }\n\
                       }\n\
                       return new Response(g());\n\
                     }",
                );
                run.limits.grace_ms = 100;
                // Only a call with an early Result can stream.
                run.call = Some(call_spec("stream", &[]));
                run.epilogue = Some(EpilogueSpec {
                    run_id: 1,
                    report_memory: false,
                });
                assert!(matches!(run.turn(), Step::Park(Some(_))));
                let end_allowance = |run: &OneoffRun, at: std::time::Instant| {
                    let rs = &run.live.as_ref().expect("parked").turn.rs;
                    let now = out_idle_deadline(rs).expect("an open stream");
                    // SAFETY: `out_streams` points into the run's live table entry.
                    let mut slot = unsafe { &*rs.out_streams.0 }.slot.borrow_mut();
                    let last = &mut slot.as_mut().expect("a stream").last_activity;
                    *last = at - now.duration_since(*last);
                };
                let wall = wall_instant(&run.live.as_ref().expect("parked").turn.rs)
                    .expect("background work is pending");
                let idle = wall + Duration::from_millis(after) - Duration::from_millis(before);
                end_allowance(&run, idle);
                let far = after > 1_000;
                let look = if far { wall } else { wall.max(idle) };
                std::thread::sleep(look.saturating_duration_since(std::time::Instant::now()));
                if after > 0 {
                    let step = run.turn();
                    assert!(
                        matches!(step, Step::Park(Some(at)) if at == idle),
                        "only the stream is left to wait for"
                    );
                }
                if far {
                    end_allowance(&run, std::time::Instant::now());
                }
                assert!(matches!(run.turn(), Step::Done));
                let out = done
                    .recv()
                    .unwrap()
                    .unwrap_or_else(|f| panic!("{:?}", f.error));
                let expected = if after == 0 {
                    GraceStatus::Settled
                } else {
                    GraceStatus::Truncated
                };
                let background = out.background.expect("a grace phase");
                assert_eq!(background.status, expected, "{before} {after}");
                drop(host);
            }
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_deadline_after_the_cutoff_waits_for_another_look_at_the_queue() {
        crate::v8::init_platform();
        std::thread::spawn(|| {
            let (mut run, host, done) = hand_run(
                "export default await Promise.race([\n\
                 myTool(), new Promise((r) => setTimeout(() => r('timer'), 20))]);",
            );
            let Step::Park(Some(due)) = run.turn() else {
                panic!("the run waits for its timer");
            };
            std::thread::sleep(due.saturating_duration_since(std::time::Instant::now()));
            let before = due - Duration::from_nanos(1);
            // Overdue, but an answer may have come since the queue was read.
            assert!(matches!(run.next_turn(before), Turned::Park(Some(at)) if at == due));
            assert!(done.try_recv().is_err());
            assert!(matches!(run.turn(), Step::Done));
            let out = done
                .recv()
                .unwrap()
                .unwrap_or_else(|f| panic!("{:?}", f.error));
            assert_eq!(get_default(&out).as_deref(), Some("timer"));
            drop(host);
        })
        .join()
        .unwrap();
    }

    // ── Counted time, with made-up instants ───────────────────────────────

    /// A run whose turns happen at given milliseconds.
    struct Line {
        rs: RunState,
        table: Box<RunTable>,
        zero: std::time::Instant,
    }

    impl Line {
        /// Its start turn takes the first `started` ms.
        fn new(cap_ms: u32, started: u64) -> Self {
            let table = RunTable::boxed();
            let state = RunCallState::new(0, 0, Arc::new(crate::link::NoopObserver), Addr::Run(0));
            let zero = std::time::Instant::now();
            let mut rs = RunState {
                token: 1,
                table: TablePtr(&*table),
                limits: Limits {
                    wall_time_ms: cap_ms,
                    grace_ms: cap_ms,
                    ..Limits::default()
                },
                start: zero,
                epilogue: None,
                source: Some(RunSource::Channel),
                link: None,
                cpu_budget: Arc::new(CpuBudget::new()),
                bridge_log: Arc::default(),
                bridge_error: Arc::new(OnceLock::new()),
                resolvers: Arc::default(),
                logs: TablePtr(&*state.logs),
                pending: TablePtr(&*state.pending),
                streams: TablePtr(&*state.streams),
                out_streams: TablePtr(&*state.out_streams),
                timers: TablePtr(&*state.timers),
                phase: RunPhase::Starting,
                counted: Duration::ZERO,
                parked_at: zero,
                turn_began: (zero, zero),
                backlog_from: zero,
                turn_entered: Some(zero),
                finish_memory: None,
            };
            table.runs.borrow_mut().insert(1, state);
            leave_turn_at(&mut rs, zero + Duration::from_millis(started));
            Self { rs, table, zero }
        }

        fn at(&self, ms: u64) -> std::time::Instant {
            self.zero + Duration::from_millis(ms)
        }

        /// A turn from `began` to `ended` for what came at `came`; returns
        /// the stamp of what the run asks for in it.
        fn turn(&mut self, came: u64, asked: Option<Asked>, began: u64, ended: u64) -> Asked {
            let free = self.free(came, asked);
            let (began, ended) = (self.at(began), self.at(ended));
            enter_turn_at(&mut self.rs, free, began);
            let stamp = self.rs.asking().expect("a turn stamps");
            leave_turn_at(&mut self.rs, ended);
            assert_eq!(self.rs.asking(), None, "a stamp outlived its turn");
            stamp
        }

        /// The [`free_core_at`] of what came at `came`.
        fn free(&self, came: u64, asked: Option<Asked>) -> std::time::Instant {
            let came = self.at(came);
            free_core_at(&self.rs, came, asked.map(|asked| asked.counted_at(came)))
        }

        /// How late a turn began that stamped `asked`: what the run had not
        /// counted by then.
        fn lag(&self, asked: Asked) -> u128 {
            (asked.began - self.zero - asked.counted).as_millis()
        }

        /// The turn from `began` to `ended` of the armed timer: its stamp and
        /// the counted time it finds the clock at.
        fn fire(&mut self, began: u64, ended: u64) -> (Asked, Duration) {
            let due = earliest_timer(&self.rs).expect("a timer");
            let free = timer_to_fire(&self.rs, due).expect("it fires before the limit");
            let (began, ended) = (self.at(began), self.at(ended));
            enter_turn_at(&mut self.rs, free, began);
            let stamp = self.rs.asking().expect("a turn stamps");
            let table = self.table.runs.borrow();
            let (_, fired) = table[&1].timers.borrow_mut().fire(&self.rs);
            drop(table);
            leave_turn_at(&mut self.rs, ended);
            (stamp, fired)
        }

        /// Set the only timer at `now`, with the clock at `clock`, in the
        /// turn `asked`, a fired timer's when `fired`.
        fn set(
            &self,
            scope: &mut v8::PinScope,
            (now, clock): (u64, u64),
            delay: u64,
            asked: Option<Asked>,
            fired: Option<Duration>,
        ) {
            let table = self.table.runs.borrow();
            table[&1].timers.borrow_mut().set_at(
                scope,
                (self.at(now), self.at(clock)),
                Duration::from_millis(delay),
                asked,
                fired,
            );
        }

        /// When the armed timer really comes due, and on a free core.
        fn due(&self) -> (u128, u128) {
            let (due, free) = due_timer(&self.rs).expect("a timer");
            let ms = |at: std::time::Instant| (at - self.zero).as_millis();
            (ms(due), ms(free))
        }

        /// The counted time the armed timer is due at.
        fn counted_due(&self) -> u128 {
            let table = self.table.runs.borrow();
            let next = table[&1].timers.borrow_mut().peek_deadline();
            next.and_then(|(_, due)| due).expect("a stamp").as_millis()
        }

        /// Where the run's limit ends it before what came at `came`.
        fn ends_before(&self, came: u64, asked: Option<Asked>) -> Option<u128> {
            wall_before_event(&self.rs, self.at(came), self.free(came, asked))
                .map(|b| (b - self.zero).as_millis())
        }

        /// Where the wait for an end message that came at `came` stops on a
        /// free core, and where the run's limit ends it before.
        fn end(&self, came: u64) -> (u128, Option<u128>) {
            let came = self.at(came);
            let free = free_core_message(&self.rs, came, &Inbound::ConnectionLost { detail: None });
            let limit = wall_remaining(&self.rs)
                .and_then(|left| reached_before(&self.rs, left, came, free));
            let ms = |at: std::time::Instant| (at - self.zero).as_millis();
            (ms(free), limit.map(ms))
        }

        /// The turn that runs, or just ended, brings the Result at `at`; it is
        /// sent within `sent` ms.
        fn begin_grace(&mut self, at: u64, sent: u64, output: Output) {
            let (at, grace_start) = (self.at(at), self.at(at + sent));
            let running = self.rs.turn_entered.take();
            if let Some(began) = running {
                self.rs.counted += at - began;
                self.rs.turn_entered = Some(grace_start);
            }
            self.rs.phase = RunPhase::Grace(Box::new(GraceState {
                output,
                grace_start,
                wall_cap: Some(Duration::from_millis(self.rs.limits.grace_ms.into())),
                counted: Duration::ZERO,
                entered_at: self.rs.counted + (grace_start - at),
                grace_status: None,
                grace_cpu: Arc::new(CpuBudget::new()),
                grace_cpu_cap: 1_000,
                error: None,
                early_result_sent: true,
                run_record_count: 0,
            }));
        }

        /// Gives the Output of a grace phase back.
        fn take_output(&mut self, output: &mut Option<Output>) {
            if let RunPhase::Grace(g) = std::mem::replace(&mut self.rs.phase, RunPhase::Starting) {
                *output = Some(g.output);
            }
        }

        fn counted_ms(&self) -> u128 {
            match &self.rs.phase {
                RunPhase::Grace(g) => g.counted.as_millis(),
                _ => self.rs.counted.as_millis(),
            }
        }
    }

    #[test]
    fn an_answer_in_a_late_turn_waits_only_from_that_turns_free_core_time() {
        let mut run = Line::new(100, 10);
        let first = run.turn(20, None, 320, 330);
        assert_eq!(run.lag(first), 300);
        assert_eq!(run.counted_ms(), 30);
        assert_eq!(run.ends_before(325, Some(first)), None);
        let second = run.turn(325, Some(first), 330, 340);
        assert_eq!(run.counted_ms(), 40, "no wait: it came during the turn");
        assert_eq!(run.lag(second), 300, "the run is no later than before");
        assert_eq!(run.ends_before(335, Some(second)), None);
        // After the park nothing is taken off.
        assert_eq!(next_deadline(&run.rs), Some(run.at(400)));
        run.turn(390, Some(second), 390, 391);
        assert_eq!(run.counted_ms(), 91);
    }

    #[test]
    fn what_was_asked_for_before_the_core_wait_counts_in_full() {
        let mut run = Line::new(100, 10);
        run.turn(20, None, 320, 330);
        assert_eq!(run.ends_before(325, None), Some(100));
        assert_eq!(run.ends_before(100, None), None, "on the boundary");
        assert_eq!(run.ends_before(101, None), Some(100));
    }

    #[test]
    fn a_host_slower_than_the_limit_ends_the_run_inside_a_second_core_wait() {
        let mut run = Line::new(100, 10);
        let asked = run.turn(20, None, 320, 330);
        // The quick answer's turn begins 200 ms late; `asked`'s slow one is out.
        run.turn(325, Some(asked), 530, 540);
        assert_eq!(run.counted_ms(), 40);
        assert_eq!(
            run.ends_before(390, Some(asked)),
            None,
            "waited 50 of 60 ms"
        );
        assert_eq!(run.ends_before(450, Some(asked)), Some(100));
        // From the park on, waiting is real again.
        assert_eq!(run.free(550, Some(asked)), run.at(550));
        run.turn(390, Some(asked), 540, 541);
        assert_eq!(run.counted_ms(), 91);
    }

    #[test]
    fn an_ask_keeps_its_place_once_the_run_caught_up() {
        let mut run = Line::new(150, 0);
        let asked = run.turn(0, None, 100, 102);
        run.turn(101, None, 102, 103);
        assert_eq!(run.counted_ms(), 102);
        // Came after the park, and late once more.
        run.turn(105, None, 205, 206);
        assert_eq!(run.counted_ms(), 105);
        // 80 ms after the turn that asked began, at 0 on a free core.
        assert_eq!(run.ends_before(180, Some(asked)), None);
    }

    /// Asks in a turn from 1210 to 1220, late after a core wait. Then the turn
    /// for an answer from inside that wait, one more real wait of 9 ms and a
    /// second core wait until `freed`.
    fn between_two_core_waits(cap_ms: u32, freed: u64) -> (Line, Asked) {
        let mut run = Line::new(cap_ms, 5);
        let asked = run.turn(10, None, 1_210, 1_220);
        run.turn(900, None, 1_220, 1_221);
        run.turn(1_230, None, freed, freed + 1);
        assert_eq!(run.counted_ms(), 911);
        (run, asked)
    }

    #[test]
    fn an_answer_in_a_second_core_wait_is_in_time_after_a_wait_in_between() {
        for cap in [1_000, 911] {
            let (mut run, asked) = between_two_core_waits(cap, 1_720);
            assert_eq!(run.ends_before(1_715, Some(asked)), None, "limit {cap}");
            run.turn(1_715, Some(asked), 1_721, 1_722);
            assert_eq!(run.counted_ms(), 912, "no wait: it was there already");
        }
        // Too late on a free core as well, 1190 ms after it was asked for.
        let (run, asked) = between_two_core_waits(1_000, 5_000);
        assert_eq!(run.ends_before(2_400, Some(asked)), Some(1_320));
    }

    #[test]
    fn a_wait_that_began_late_counts_only_with_a_free_core() {
        let mut run = Line::new(905, 5);
        run.turn(10, None, 1_210, 1_220);
        run.turn(900, None, 1_220, 1_221);
        assert_eq!(run.counted_ms(), 901);
        assert_eq!(next_deadline(&run.rs), Some(run.at(1_225)));
        // The same 9 ms, with the core busy before the turn at 900's answer.
        let mut run = Line::new(905, 5);
        let asked = run.turn(10, None, 1_210, 1_220);
        run.turn(900, None, 1_230, 1_231);
        assert_eq!(run.ends_before(1_230, Some(asked)), None);
        run.turn(1_230, Some(asked), 1_231, 1_232);
        assert_eq!(run.counted_ms(), 902);
    }

    #[test]
    fn an_answer_is_never_later_on_a_free_core_than_it_really_came() {
        let mut run = Line::new(1_000, 5);
        let asked = run.turn(10, None, 20, 25);
        run.turn(30, None, 1_210, 1_220);
        run.turn(1_230, None, 1_250, 1_260);
        assert_eq!(run.counted_ms(), 50);
        // 1220 ms after it was asked for, but nearly all of that behind the core.
        assert_eq!(run.ends_before(1_240, Some(asked)), None);
        run.turn(1_240, Some(asked), 1_260, 1_261);
        assert_eq!(run.counted_ms(), 51);
    }

    #[test]
    fn a_later_old_timer_lets_an_earlier_answer_go_first() {
        crate::v8::init_platform();
        let isolate = &mut v8::Isolate::new(crate::snapshot::create_params());
        v8::scope!(let scope, isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let mut run = Line::new(100, 10);
        let asked = run.turn(20, None, 320, 330);
        let mut arm = |run: &Line, due: u64, asked| {
            let table = run.table.runs.borrow();
            let mut timers = table[&1].timers.borrow_mut();
            *timers = TimerTable::default();
            timers.arm_at(scope, run.at(due), asked);
        };
        arm(&run, 328, None);
        assert_eq!(next_deadline(&run.rs), Some(run.at(328)));
        assert_eq!(run.ends_before(325, Some(asked)), None);
        // Due as an older answer comes, it does not hide the limit.
        arm(&run, 325, None);
        assert_eq!(run.ends_before(325, None), Some(100));
        arm(&run, 328, None);
        // Its own turn is next: there the limit ends the run.
        assert_eq!(timer_to_fire(&run.rs, run.at(328)), None);
        assert_eq!(wall_instant(&run.rs), Some(run.at(100)));

        // The late turn's own timer fires.
        arm(&run, 325, Some(asked));
        assert_eq!(timer_to_fire(&run.rs, run.at(325)), Some(run.at(30)));
        assert_eq!(wall_instant(&run.rs), Some(run.at(400)));
    }

    #[test]
    fn a_timer_set_and_due_in_a_late_turn_counts_from_that_turns_free_core_time() {
        crate::v8::init_platform();
        let isolate = &mut v8::Isolate::new(crate::snapshot::create_params());
        v8::scope!(let scope, isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let mut arm = |run: &Line, due: u64, asked| {
            let table = run.table.runs.borrow();
            let mut timers = table[&1].timers.borrow_mut();
            *timers = TimerTable::default();
            timers.arm_at(scope, run.at(due), asked);
        };
        let mut run = Line::new(100, 10);
        let asked = run.turn(20, None, 320, 330);
        let due = run.at(326);
        arm(&run, 326, Some(asked));
        assert_eq!(next_deadline(&run.rs), Some(due));
        assert_eq!(timer_to_fire(&run.rs, due), Some(run.at(30)));
        // Set before the core wait and due at the same instant.
        arm(&run, 326, None);
        assert_eq!(timer_to_fire(&run.rs, due), None);
        assert_eq!(wall_instant(&run.rs), Some(run.at(100)));

        // Due inside a second core wait, on a free core at 90.
        for (cap, fires) in [(91, true), (90, true), (89, false)] {
            let mut run = Line::new(cap, 10);
            let asked = run.turn(20, None, 320, 330);
            run.turn(325, Some(asked), 530, 540);
            arm(&run, 390, Some(asked));
            let expected = fires.then(|| run.at(90));
            assert_eq!(timer_to_fire(&run.rs, run.at(390)), expected, "limit {cap}");
        }

        let mut run = Line::new(100, 10);
        let asked = run.turn(20, None, 320, 330);
        run.turn(326, Some(asked), 330, 331);
        assert_eq!(run.counted_ms(), 31, "it was due during the turn: no wait");
    }

    /// `test` with a scope to make timers in.
    fn with_scope(test: impl FnOnce(&mut v8::PinScope)) {
        crate::v8::init_platform();
        let isolate = &mut v8::Isolate::new(crate::snapshot::create_params());
        v8::scope!(let scope, isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        test(scope);
    }

    #[test]
    fn a_timer_set_by_a_late_timer_waits_from_where_that_one_was_due() {
        with_scope(|scope| {
            // Set at once, and after 5 ms of computing.
            for set_at in [320, 325] {
                let mut run = Line::new(1_000, 10);
                run.set(scope, (0, 0), 20, None, None);
                let (asked, fired) = run.fire(320, 330);
                assert_eq!(fired, Duration::from_millis(20));
                assert_eq!(run.counted_ms(), 30);
                run.set(scope, (set_at, 20), 50, Some(asked), Some(fired));
                assert_eq!(run.due(), (u128::from(set_at), 70));
                run.fire(330, 330);
                assert_eq!(run.counted_ms(), 70);
            }
            // Really due inside the late turn: nothing to take off.
            let mut run = Line::new(1_000, 10);
            run.set(scope, (0, 0), 20, None, None);
            let (asked, fired) = run.fire(320, 400);
            assert_eq!(run.counted_ms(), 100);
            run.set(scope, (320, 20), 350, Some(asked), Some(fired));
            assert_eq!(run.due(), (370, 370));
            run.fire(400, 400);
            assert_eq!(run.counted_ms(), 370);
            // Never later than it really comes due.
            let mut run = Line::new(1_000, 10);
            run.set(scope, (0, 0), 20, None, None);
            let (asked, _) = run.fire(320, 400);
            run.set(
                scope,
                (320, 318),
                5,
                Some(asked),
                Some(Duration::from_millis(325)),
            );
            assert_eq!(run.due(), (323, 323));
        });
    }

    #[test]
    fn a_nested_timer_past_the_limit_on_a_free_core_does_not_fire() {
        with_scope(|scope| {
            for (cap, fires) in [(71, true), (70, true), (69, false)] {
                let mut run = Line::new(cap, 10);
                run.set(scope, (0, 0), 20, None, None);
                let (asked, fired) = run.fire(320, 330);
                run.set(scope, (320, 20), 50, Some(asked), Some(fired));
                let expected = fires.then(|| run.at(70));
                assert_eq!(timer_to_fire(&run.rs, run.at(320)), expected, "limit {cap}");
            }
        });
    }

    #[test]
    fn a_timer_set_by_one_that_fired_late_waits_from_where_that_one_was_due() {
        with_scope(|scope| {
            for (cap, fires) in [(1_110, true), (1_000, false)] {
                let (mut run, asked) = between_two_core_waits(cap, 1_720);
                run.set(scope, (1_210, 1_210), 500, Some(asked), None);
                let (asked, fired) = run.fire(2_500, 2_501);
                assert_eq!(run.counted_ms(), 912, "no wait: it was due already");
                assert_eq!(fired, Duration::from_millis(510));
                // Really due at once: the clock stands at 1710.
                run.set(scope, (2_500, 1_710), 600, Some(asked), Some(fired));
                assert_eq!(run.counted_due(), 1_110);
                let goes_on = timer_to_fire(&run.rs, run.at(2_500)).is_some();
                assert_eq!(goes_on, fires, "limit {cap}");
            }
        });
    }

    #[test]
    fn a_timer_set_by_one_that_was_really_waited_for_counts_from_where_that_one_was_due() {
        with_scope(|scope| {
            let mut run = Line::new(1_000, 10);
            let asked = run.turn(5, None, 1_000, 1_000);
            run.set(scope, (1_000, 1_000), 500, Some(asked), None);
            // An old answer's turn, in which the timer comes due on a free core.
            run.turn(400, None, 1_000, 1_200);
            assert_eq!(run.counted_ms(), 600);
            let (asked, fired) = run.fire(2_000, 2_010);
            assert_eq!(run.counted_ms(), 910, "300 ms of real wait");
            assert_eq!(fired, Duration::from_millis(510));
            // Due at 710, before it was set: that adds no wait.
            run.set(scope, (2_000, 1_500), 200, Some(asked), Some(fired));
            assert_eq!(run.counted_due(), 900);
            run.fire(2_500, 2_501);
            assert_eq!(run.counted_ms(), 911);
        });
    }

    #[test]
    fn a_timer_set_by_a_late_answer_waits_from_that_turns_free_core_time() {
        with_scope(|scope| {
            for (ended, counted) in [(330, 70), (400, 100)] {
                let mut run = Line::new(1_000, 10);
                let asked = run.turn(20, None, 320, ended);
                run.set(scope, (320, 320), 50, Some(asked), None);
                run.fire(ended.max(370), ended.max(370));
                assert_eq!(run.counted_ms(), counted, "a turn until {ended}");
            }
            // Computing before the timer is set eats up its delay.
            let mut run = Line::new(1_000, 10);
            let asked = run.turn(20, None, 320, 351);
            run.set(scope, (350, 320), 20, Some(asked), None);
            assert_eq!((run.due().0, run.counted_due()), (350, 50));
        });
    }

    #[test]
    fn a_chain_of_timers_counts_every_delay_behind_a_core_wait() {
        with_scope(|scope| {
            let mut run = Line::new(1_000, 10);
            run.set(scope, (0, 0), 20, None, None);
            let (mut asked, mut fired) = run.fire(520, 521);
            for nth in 1..=5 {
                // Each turn lasts 1 ms; the clock shows the timer's own time.
                let began = 519 + nth;
                let clock = 20 + (nth - 1) * 50;
                run.set(scope, (began, clock), 50, Some(asked), Some(fired));
                assert_eq!(run.counted_due(), u128::from(20 + nth * 50));
                (asked, fired) = run.fire(began + 1, began + 2);
                assert_eq!(run.counted_ms(), u128::from(21 + nth * 50));
            }
        });
    }

    #[test]
    fn a_clock_moved_by_another_run_does_not_shorten_a_nested_wait() {
        with_scope(|scope| {
            // Moved during the core wait: the fired timer's own time counts.
            let mut run = Line::new(1_000, 10);
            run.set(scope, (0, 0), 20, None, None);
            let (asked, fired) = run.fire(320, 400);
            run.set(scope, (320, 310), 50, Some(asked), Some(fired));
            assert_eq!((run.due().0, run.counted_due()), (360, 70));
            // Without a core wait to speak of the clock itself counts.
            let mut run = Line::new(1_000, 30);
            run.set(scope, (0, 0), 20, None, None);
            let (asked, fired) = run.fire(32, 100);
            assert_eq!(run.lag(asked), 2);
            run.set(scope, (32, 29), 50, Some(asked), Some(fired));
            assert_eq!((run.due().0, run.counted_due()), (79, 77));
        });
    }

    #[test]
    fn a_timer_due_after_the_park_starts_the_next_one_from_its_real_time() {
        with_scope(|scope| {
            let mut run = Line::new(1_000, 10);
            let asked = run.turn(20, None, 320, 330);
            run.set(scope, (320, 320), 50, Some(asked), None);
            assert_eq!(run.due(), (370, 370), "only the real rest counts");
            let (asked, fired) = run.fire(600, 601);
            assert_eq!(fired, Duration::from_millis(70));
            run.set(scope, (600, 370), 50, Some(asked), Some(fired));
            assert_eq!(run.due(), (600, 420));
        });
    }

    #[test]
    fn an_abort_behind_a_core_wait_reports_the_runs_own_time() {
        // Really at 140 ms, 100 of them a wait for a core.
        let mut run = Line::new(100, 10);
        run.turn(20, None, 120, 145);
        let at = run.at(140);
        let failure = run.rs.fail_parked(RunError::Aborted, Some(at), None);
        assert!(matches!(failure.error, RunError::Aborted));
        let wall = failure.wall_time_ms;
        assert!((45.0..140.0).contains(&wall), "wall {wall} ms");
    }

    #[test]
    fn an_end_adds_only_the_wait_after_the_last_park() {
        let mut run = Line::new(1_000, 5);
        run.turn(10, None, 1_210, 1_220);
        assert_eq!(run.counted_ms(), 20);
        // Before and during the late turn: that turn's end on a free core.
        assert_eq!(run.end(1_205), (20, None));
        assert_eq!(run.end(1_215), (20, None));
        // After it only the real wait counts, up to the limit.
        assert_eq!(run.end(1_225), (1_225, None));
        assert_eq!(run.end(2_200), (2_200, None));
        assert_eq!(run.end(2_201), (2_201, Some(2_200)));
    }

    #[test]
    fn what_comes_as_the_run_parks_counts_like_what_comes_after() {
        let mut run = Line::new(100, 10);
        let asked = run.turn(20, None, 320, 330);
        let park = run.at(330);
        assert_eq!(run.free(330, Some(asked)), park);
        assert_eq!(free_core_end(&run.rs, park), park);
        assert_eq!(run.end(330), (330, None));
        assert_eq!(run.end(329), (30, None), "one before it does not");
    }

    #[test]
    fn an_answer_in_time_on_a_free_core_is_never_too_late() {
        // Asked at the start, answered during the wait for a core.
        let mut run = Line::new(1_000, 5);
        run.turn(10, None, 1_210, 1_220);
        assert_eq!(run.ends_before(900, None), None);
        assert_eq!(run.ends_before(1_215, None), Some(1_000));
        assert_eq!(run.ends_before(1_225, None), None, "after the turn");

        // Asked at 1215, answered 500 ms later in a second wait for a core,
        // which the turn for another answer ends: one after the late turn's
        // park, or one from inside it.
        for (other, counted, limit) in [(1_230, 31, 1_714), (1_217, 21, 514)] {
            for (cap, ends) in [(1_000, None), (515, None), (514, Some(limit))] {
                let mut run = Line::new(cap, 5);
                let late = run.turn(10, None, 1_210, 1_220);
                run.turn(other, Some(late), 1_720, 1_721);
                assert_eq!(run.counted_ms(), counted);
                assert_eq!(run.ends_before(1_715, Some(late)), ends, "limit {cap}");
                if ends.is_none() {
                    run.turn(1_715, Some(late), 1_721, 1_722);
                    assert_eq!(run.counted_ms(), 516);
                }
            }
        }
    }

    #[test]
    fn a_pull_after_the_streams_end_uses_up_what_it_answers() {
        crate::v8::init_platform();
        let isolate = &mut v8::Isolate::new(crate::snapshot::create_params());
        v8::scope!(let scope, isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let mut run = Line::new(100, 10);
        let body = v8::Object::new(scope);
        let mut stream = crate::v8::streams::OutStream::new(v8::Global::new(scope, body));
        // Two chunks: one sent on time, one in the late turn.
        stream.note_sent(10, None);
        let asked = run.turn(20, None, 320, 330);
        stream.note_sent(10, Some(asked));
        let credit = stream.credit();
        let out = OutTableState {
            streams: HashMap::from([(1, stream)]),
            next_id: 2,
            run_id: 0,
            link: None,
            last_activity: run.zero,
        };
        *run.table.runs.borrow()[&1].out_streams.slot.borrow_mut() = Some(out);
        close_out_streams(run.rs.out_streams.0, "ended");
        let pull = Inbound::StreamPull {
            stream_id: 1,
            credit: 10,
        };
        assert_eq!(asked_for(&run.rs, &pull), None);
        note_out_credit(&run.rs, 1, 10);
        assert_eq!(asked_for(&run.rs, &pull), Some(asked));
        note_out_credit(&run.rs, 1, 10);
        assert_eq!(asked_for(&run.rs, &pull), None, "all was read");
        let table = run.table.runs.borrow();
        let slot = table[&1].out_streams.slot.borrow();
        let stream = &slot.as_ref().expect("the table").streams[&1];
        assert_eq!(stream.credit(), credit, "an ended stream got credit");
    }

    #[test]
    fn dropped_chunks_of_a_cancelled_body_use_up_their_credit() {
        const WINDOW: u32 = crate::types::STREAM_CREDIT_WINDOW_BYTES;
        crate::v8::init_platform();
        let isolate = &mut v8::Isolate::new(crate::snapshot::create_params());
        v8::scope!(let scope, isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let mut run = Line::new(1_000, 10);
        // Two late turns: one asked for the body, the next read.
        let first = run.turn(20, None, 1_220, 1_230);
        let second = run.turn(1_225, Some(first), 1_250, 1_260);
        assert_eq!((run.lag(first), run.lag(second)), (1_200, 1_220));
        let mut body = crate::v8::streams::StreamState::new(Some(first));
        body.grant(20, Some(second));
        body.cancel();
        *run.table.runs.borrow()[&1].streams.slot.borrow_mut() = Some(StreamTableState {
            streams: HashMap::from([(7, body)]),
            run_id: 0,
            link: None,
            brought_by: None,
        });
        let chunk = |len: u32| Inbound::StreamChunk {
            stream_id: 7,
            data: vec![0; len as usize],
        };
        let end = Inbound::StreamEnd {
            stream_id: 7,
            error: None,
        };
        // Dropped in two parts: both came under the first window.
        assert_eq!(asked_for(&run.rs, &chunk(WINDOW)), Some(first));
        deliver_stream_frame(scope, &run.rs, chunk(10)).expect("dropped");
        assert_eq!(asked_for(&run.rs, &end), Some(first));
        deliver_stream_frame(scope, &run.rs, chunk(WINDOW - 10)).expect("dropped");
        // The rest came under the credit of the read.
        assert_eq!(asked_for(&run.rs, &chunk(10)), Some(second));
        deliver_stream_frame(scope, &run.rs, chunk(10)).expect("dropped");
        assert_eq!(asked_for(&run.rs, &end), Some(second));
        assert_eq!(
            asked_for(&run.rs, &chunk(11)),
            None,
            "more than was granted"
        );
        let table = run.table.runs.borrow();
        let slot = table[&1].streams.slot.borrow();
        let body = &slot.as_ref().expect("the table").streams[&7];
        assert_eq!(body.buffered_bytes(), 0, "a dropped chunk was kept");
    }

    #[test]
    fn a_pull_in_grace_waits_from_the_late_turn_that_sent_the_bytes() {
        let output = run_ok("export default 1");
        let isolate = &mut v8::Isolate::new(crate::snapshot::create_params());
        v8::scope!(let scope, isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let mut run = Line::new(100, 10);
        let body = v8::Object::new(scope);
        let stream = crate::v8::streams::OutStream::new(v8::Global::new(scope, body));
        let out = OutTableState {
            streams: HashMap::from([(1, stream)]),
            next_id: 2,
            run_id: 0,
            link: None,
            last_activity: run.zero,
        };
        *run.table.runs.borrow()[&1].out_streams.slot.borrow_mut() = Some(out);
        let send = |run: &Line, bytes, asked| {
            let table = run.table.runs.borrow();
            let mut slot = table[&1].out_streams.slot.borrow_mut();
            let stream = slot.as_mut().and_then(|out| out.streams.get_mut(&1));
            stream.expect("the stream").note_sent(bytes, asked);
        };
        let pull = |credit| Inbound::StreamPull {
            stream_id: 1,
            credit,
        };
        // Sent on time, before the core wait.
        send(&run, 10, None);
        let asked = run.turn(20, None, 320, 330);
        run.begin_grace(330, 0, output);
        send(&run, 10, Some(asked));
        assert_eq!(asked_for(&run.rs, &pull(10)), None);
        assert_eq!(asked_for(&run.rs, &pull(11)), Some(asked));
        assert_eq!(run.ends_before(329, asked_for(&run.rs, &pull(11))), None);
        assert_eq!(
            run.ends_before(329, asked_for(&run.rs, &pull(10))),
            Some(130)
        );
        note_out_credit(&run.rs, 1, 10);
        assert_eq!(asked_for(&run.rs, &pull(10)), Some(asked));
        assert_eq!(asked_for(&run.rs, &pull(11)), None, "more than was sent");
        assert_eq!(asked_for(&run.rs, &pull(0)), None);
    }

    #[test]
    fn grace_ends_when_its_own_time_is_used_up() {
        let output = run_ok("export default 1");
        let mut run = Line::new(1_000, 5);
        let answered = run.at(10);
        enter_turn_at(
            &mut run.rs,
            answered,
            run.zero + Duration::from_millis(1_100),
        );
        run.begin_grace(1_190, 10, output);
        leave_turn_at(&mut run.rs, run.zero + Duration::from_millis(1_500));
        assert_eq!(run.counted_ms(), 300);
        assert_eq!(next_deadline(&run.rs), Some(run.at(2_200)));
    }

    #[test]
    fn an_answer_in_grace_keeps_its_place_from_before_the_result() {
        let output = run_ok("export default 1");
        let mut run = Line::new(500, 5);
        // Asked in the late turn that brings the Result 40 ms after it began.
        let (came, began) = (run.at(10), run.at(1_210));
        enter_turn_at(&mut run.rs, came, began);
        let asked = run.rs.asking().expect("a turn stamps");
        run.begin_grace(1_250, 10, output);
        let ended = run.at(1_270);
        leave_turn_at(&mut run.rs, ended);
        run.turn(1_265, Some(asked), 2_000, 2_001);
        assert_eq!(run.counted_ms(), 11);
        // 500 ms into grace on a free core, then one more.
        assert_eq!(run.ends_before(1_760, Some(asked)), None);
        let boundary = run.ends_before(1_761, Some(asked));
        assert_eq!(boundary, Some(560), "500 ms after grace began at 60");
    }

    /// Known present behavior, not a promise: a timer overdue at once and a
    /// real wait at the same time add up. Only the background work is cut.
    #[test]
    fn known_an_overdue_timer_and_a_real_wait_add_up_in_grace() {
        let output = run_ok("export default 1");
        let mut out = None;
        with_scope(|scope| {
            let mut run = Line::new(1_472, 20);
            run.rs.limits.grace_ms = 1_060;
            run.set(scope, (15, 0), 9, None, None);
            // Late after a core wait: asks the host, whose answer comes at 1592.
            let (asked, fired) = run.fire(1_342, 1_345);
            run.set(scope, (1_342, 9), 161, Some(asked), Some(fired));

            // The turn that brings the Result, at 1348.
            let due = earliest_timer(&run.rs).expect("a timer");
            let free = timer_to_fire(&run.rs, due).expect("it fires before the limit");
            let (began, ended) = (run.at(1_345), run.at(1_349));
            enter_turn_at(&mut run.rs, free, began);
            assert_eq!(run.counted_ms(), 170);
            let stamp = run.rs.asking();
            let fired = run.table.runs.borrow()[&1]
                .timers
                .borrow_mut()
                .fire(&run.rs)
                .1;
            run.begin_grace(1_348, 0, output);
            assert_eq!(run.rs.counted.as_millis(), 173, "the call is in time");
            run.set(scope, (1_348, 170), 15, stamp, Some(fired));
            leave_turn_at(&mut run.rs, ended);

            // Its clock is behind: 823 ms are over at once, and count.
            let (stamp, fired) = run.fire(1_349, 1_356);
            run.set(scope, (1_355, 185), 823, Some(stamp), Some(fired));
            assert_eq!(run.due(), (1_355, 1_008));
            run.fire(1_356, 1_357);
            assert_eq!(run.counted_ms(), 836);

            // Nothing is there until the answer: 235 ms more, over the limit.
            assert_eq!(run.free(1_592, Some(asked)), run.at(1_592));
            let limit = run.at(1_357 + 1_060 - 836);
            assert_eq!(next_deadline(&run.rs), Some(limit));
            let looked = run.at(1_776);
            enter_turn_at(&mut run.rs, limit, looked);
            assert_eq!(run.counted_ms(), 1_060);
            out = conclude_grace_wall(&mut run.rs);
        });
        let out = out.expect("the call's Output");
        assert_eq!(
            get_default(&out).as_deref(),
            Some("1"),
            "the result is kept"
        );
        let background = out.background.expect("a grace phase");
        assert_eq!(background.status, GraceStatus::Truncated);
    }

    // ── Generated orders ──────────────────────────────────────────────────

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Kind {
        Answer,
        Timer,
        Chunk,
    }

    /// What one turn asks for, and the turn it leads to.
    #[derive(Clone, Copy, Debug)]
    struct Item {
        kind: Kind,
        /// The item whose turn asks for it, so many ms into that turn;
        /// `None`: the start turn.
        by: Option<usize>,
        offset: u64,
        /// How long the host, or the timer, takes.
        takes: u64,
        /// How long its own turn computes.
        turn: u64,
    }

    /// One run and what else the core does.
    #[derive(Clone, Debug)]
    struct Order {
        cap: u64,
        grace: u64,
        start: u64,
        items: Vec<Item>,
        /// Whose turn brings the Result, when in it and how long it is sent.
        result: Option<(usize, u64, u64)>,
        /// After the nth park another run takes the core: how long after, and
        /// for how long.
        holds: Vec<(u64, u64)>,
    }

    impl Order {
        fn generate(seed: u64) -> Self {
            let mut state = seed;
            // splitmix64
            let mut below = move |n: u64| {
                state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                (z ^ (z >> 31)) % n
            };
            let start = 1 + below(20);
            let mut items = Vec::<Item>::new();
            for n in 0..2 + below(7) as usize {
                // Mostly what came last asks again: a chain.
                let by = match below(4) {
                    0 => None,
                    1 => (n > 0).then(|| below(n as u64) as usize),
                    _ => n.checked_sub(1),
                };
                let within = by.map_or(start, |by| items[by].turn);
                items.push(Item {
                    kind: [Kind::Answer, Kind::Timer, Kind::Chunk][below(3) as usize],
                    by,
                    offset: below(within + 1),
                    takes: [below(20), below(300), below(1_200)][below(3) as usize],
                    turn: [below(5), below(40), below(400)][below(3) as usize],
                });
            }
            let result = (below(2) == 0).then(|| {
                let of = below(items.len() as u64) as usize;
                let at = below(items[of].turn + 1);
                (of, at, below(items[of].turn - at + 1))
            });
            Self {
                cap: 100 + below(1_400),
                grace: 100 + below(1_400),
                start,
                holds: items
                    .iter()
                    .map(|_| match below(3) {
                        0 => (0, 0),
                        1 => (0, below(2_000)),
                        _ => (below(300), below(2_000)),
                    })
                    .collect(),
                items,
                result,
            }
        }

        fn asked_by(&self, by: Option<usize>) -> impl Iterator<Item = (usize, &Item)> {
            let all = self.items.iter().enumerate();
            all.filter(move |(_, item)| item.by == by)
        }

        /// The same run with the core always free, where its own time is all
        /// time: when each item's turn begins, never if it has none, and when
        /// the run ends at its limit.
        fn on_a_free_core(&self) -> (Vec<u64>, u64) {
            let mut begins = vec![u64::MAX; self.items.len()];
            let mut limit = self.cap;
            // `(clock, seq, item, due)` and `(came, item)`.
            let (mut timers, mut messages) = (BTreeSet::new(), BTreeSet::new());
            let (mut by, mut began, mut clock, mut seq) = (None, 0, 0, 0);
            loop {
                for (n, item) in self.asked_by(by) {
                    let now = began + item.offset;
                    if item.kind == Kind::Timer {
                        let due = clock + item.takes;
                        timers.insert((due, seq, n, due.max(now)));
                        seq += 1;
                    } else {
                        messages.insert((now + item.takes, n));
                    }
                }
                let ended = began + by.map_or(self.start, |n| self.items[n].turn);
                match self.result {
                    Some((of, at, sent)) if Some(of) == by && began + at <= limit => {
                        limit = began + at + sent + self.grace;
                    }
                    _ => {}
                }
                let message = messages.first().copied();
                let timer = timers.first().copied();
                let (came, n) = match (message, timer) {
                    (Some((came, n)), t) if t.is_none_or(|(.., due)| came <= due) => {
                        messages.pop_first();
                        clock = clock.max(came).max(ended);
                        (came, n)
                    }
                    (_, Some((virt, _, n, due))) => {
                        timers.pop_first();
                        clock = clock.max(virt);
                        (due, n)
                    }
                    _ => return (begins, limit),
                };
                began = came.max(ended);
                if began > limit {
                    return (begins, limit);
                }
                begins[n] = began;
                by = Some(n);
            }
        }
    }

    /// The run on a free core with its turns in the order they really had,
    /// each begun when its item is there and the turn before it is over, but
    /// not before the run really waited so long.
    struct Model {
        /// The end of the last turn.
        ended: u64,
        clock: u64,
        /// When each item comes, and the clock a timer sets.
        comes: Vec<(u64, u64)>,
        limit: u64,
    }

    impl Model {
        fn turn(&mut self, order: &Order, by: Option<usize>, waited: u64) {
            let began = by.map_or(0, |n| self.begins(n, waited));
            if let Some(n) = by {
                self.clock = self.clock.max(match order.items[n].kind {
                    // One really waited for comes due when that wait ends.
                    Kind::Timer if waited == 0 => self.comes[n].1,
                    _ => began,
                });
            }
            for (n, item) in order.asked_by(by) {
                let now = began + item.offset;
                let due = self.clock + item.takes;
                self.comes[n] = match item.kind {
                    Kind::Timer => (due.max(now), due),
                    _ => (now + item.takes, 0),
                };
            }
            self.ended = began + by.map_or(order.start, |n| order.items[n].turn);
            if let Some((_, at, sent)) = order.result.filter(|(of, ..)| Some(*of) == by) {
                self.limit = began + at + sent + order.grace;
            }
        }

        fn begins(&self, n: usize, waited: u64) -> u64 {
            self.comes[n].0.max(self.ended + waited)
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
    enum Ends {
        Done,
        /// At the limit, and what it ended at was too late on a free core.
        Limit,
        /// In time on a free core. But the run asked for it late, and really
        /// waited with a free core.
        Waited,
        /// The same, and the core was another run's for a part of that wait.
        WaitedBehindAnother,
        /// In time on a free core, where the turns had another order: in this
        /// one it is too late there as well.
        Reordered,
        /// The same, and the run counted less before its Result than on a free
        /// core: an old answer waits as much longer in the grace phase.
        EarlyGrace,
        /// In time on a free core, and no known reason explains the end.
        Wrong,
    }

    /// Runs `order` through the program's accounting: how many turns it had
    /// and how it ended. Checks the run's own time on the way.
    fn went(scope: &mut v8::PinScope, order: &Order, output: &mut Option<Output>) -> (usize, Ends) {
        let mut run = Line::new(order.cap as u32, order.start);
        run.rs.limits.grace_ms = order.grace as u32;
        let zero = run.zero;
        let since = move |at: std::time::Instant| (at - zero).as_millis() as u64;
        let (free_begins, free_limit) = order.on_a_free_core();
        // With no real wait, with those the core was free for, with all.
        let mut models = [(); 3].map(|()| Model {
            ended: 0,
            clock: 0,
            comes: vec![(0, 0); order.items.len()],
            limit: order.cap,
        });
        // Asked for and not there yet: `(came, item)`, and who asked.
        let mut messages = BTreeMap::<(u64, usize), Option<Asked>>::new();
        // The same for timers, by the clock they set and number: the item, and
        // when it is due.
        let mut timers = BTreeMap::<(u64, u32), (usize, u64)>::new();
        *run.table.runs.borrow()[&1].streams.slot.borrow_mut() = Some(StreamTableState {
            streams: HashMap::new(),
            run_id: 0,
            link: None,
            brought_by: None,
        });
        let mut in_grace = false;
        // How much less the run had counted at its Result than the last model.
        let mut early = 0;
        // Turns and real waits of this phase.
        let mut own = order.start;
        let mut clock = 0;
        let (mut by, mut began, mut ended) = (None, 0, order.start);
        let mut waits = [0; 3];
        for turns in 0.. {
            // What the turn asks for. The start turn, over already, has no stamp.
            for (n, item) in order.asked_by(by) {
                let now = began + item.offset;
                let asked = run.rs.asking();
                let table = run.table.runs.borrow();
                let state = &table[&1];
                match item.kind {
                    Kind::Timer => {
                        let virt = clock + item.takes;
                        let id = state.timers.borrow_mut().add_at(
                            scope,
                            (run.at(now), run.at(clock)),
                            Duration::from_millis(item.takes),
                            asked,
                            state.fired.get(),
                            virt,
                        );
                        timers.insert((virt, id), (n, virt.max(now)));
                    }
                    Kind::Chunk => {
                        let body = crate::v8::streams::StreamState::new(asked);
                        let mut slot = state.streams.slot.borrow_mut();
                        let streams = slot.as_mut().expect("the table");
                        streams.streams.insert(n as u32, body);
                        messages.insert((now + item.takes, n), None);
                    }
                    Kind::Answer => {
                        messages.insert((now + item.takes, n), asked);
                    }
                }
            }
            for (model, waited) in models.iter_mut().zip(waits) {
                model.turn(order, by, waited);
            }
            if let Some(n) = by {
                let length = order.items[n].turn;
                let result = order.result.filter(|(of, ..)| *of == n);
                // The guard ends a turn that computes past the limit.
                let mut to = result.map_or(length, |(_, at, _)| at);
                let left = |run: &Line| wall_remaining(&run.rs).map_or(0, |d| d.as_millis() as u64);
                let mut over = to > left(&run);
                own += to;
                // Where the models end the turn, and at which limit.
                let mut stop = models
                    .each_ref()
                    .map(|m| (m.ended - length + to, order.cap));
                if let (false, Some((_, at, sent))) = (over, result) {
                    assert!(own <= order.cap, "went on after {own} ms of its own");
                    run.begin_grace(began + at, sent, output.take().expect("an output"));
                    in_grace = true;
                    early = stop[2].0.saturating_sub(run.rs.counted.as_millis() as u64);
                    to = length;
                    own = length - at - sent;
                    over = own > left(&run);
                }
                if in_grace {
                    stop = models.each_ref().map(|m| (m.ended, m.limit));
                }
                if over {
                    run.take_output(output);
                    let [a, b, c] = stop.map(|(at, limit)| at > limit);
                    let too_late = [a, b, c, stop[2].0 + early > stop[2].1];
                    let late = free_begins[n].saturating_add(to) > free_limit;
                    return (turns, why(late, too_late));
                }
                ended = began + length;
                let end = run.at(ended);
                leave_turn_at(&mut run.rs, end);
            }
            let cap = if in_grace { order.grace } else { order.cap };
            assert!(own <= cap, "went on after {own} ms of its own");
            assert!(
                run.counted_ms() >= u128::from(own),
                "less than its own {own} ms"
            );
            if messages.is_empty() && timers.is_empty() {
                run.take_output(output);
                return (turns, Ends::Done);
            }

            // Parked: ready with a message, a timer or the limit, and served
            // once the core is free.
            let deadline = since(next_deadline(&run.rs).expect("a limit"));
            let came = messages.first_key_value().map(|((came, _), _)| *came);
            let ready = came.map_or(deadline, |came| came.min(deadline)).max(ended);
            let (after, long) = order.holds[turns.min(order.holds.len() - 1)];
            let hold = ended + after..ended + after + long;
            let now = if hold.contains(&ready) {
                hold.end
            } else {
                ready
            };
            let real_waits = |until: u64| {
                let all = until.saturating_sub(ended);
                let behind = until.min(hold.end).saturating_sub(hold.start.max(ended));
                [0, all - behind.min(all), all]
            };
            // One look at what came, as the loops take it.
            let front = messages.first_key_value().map(|(k, asked)| (*k, *asked));
            let front = front.filter(|((came, _), _)| *came <= now);
            let mut ended_at = None;
            let mut next = None;
            if let Some(((came, n), asked)) = front {
                let at = run.at(came);
                let asked = match order.items[n].kind {
                    Kind::Chunk => asked_for(
                        &run.rs,
                        &Inbound::StreamChunk {
                            stream_id: n as u32,
                            data: vec![0],
                        },
                    ),
                    _ => asked,
                };
                let free = run.free(came, asked);
                if wall_before_event(&run.rs, at, free).is_some() {
                    ended_at = Some(vec![(n, came)]);
                } else if came <= deadline {
                    next = Some((n, came, free));
                }
            }
            if ended_at.is_none() && next.is_none() {
                assert!(front.is_none_or(|((came, _), _)| deadline <= came) && deadline <= now);
                let timer = timers.first_key_value().map(|(_, timer)| *timer);
                let timer = timer.filter(|(_, due)| *due == deadline);
                next = timer.and_then(|(n, _)| {
                    timer_to_fire(&run.rs, run.at(deadline)).map(|free| (n, deadline, free))
                });
                if next.is_none() {
                    ended_at = Some(match timer {
                        Some(timer) => vec![timer],
                        None => {
                            let messages = messages.keys().map(|(came, n)| (*n, *came));
                            messages.chain(timers.values().copied()).collect()
                        }
                    });
                }
            }
            if let Some(waited_for) = ended_at {
                run.take_output(output);
                let ends = waited_for.into_iter().map(|(n, came)| {
                    let waits = real_waits(came);
                    let too_late = [(0, 0), (1, 0), (2, 0), (2, early)]
                        .map(|(m, early)| models[m].begins(n, waits[m]) + early > models[m].limit);
                    why(free_begins[n] > free_limit, too_late)
                });
                return (turns, ends.max().expect("the run waits for something"));
            }
            let (n, came, free) = next.expect("the run goes on or ends");
            waits = real_waits(came);
            own += waits[2];
            let begin = run.at(now);
            enter_turn_at(&mut run.rs, free, begin);
            if order.items[n].kind == Kind::Timer {
                let ((virt, set), _) = timers.pop_first().expect("it is set");
                let table = run.table.runs.borrow();
                let (id, fired) = table[&1].timers.borrow_mut().fire(&run.rs);
                assert_eq!(id, set);
                run.rs.set_fired(fired);
                clock = clock.max(virt);
            } else {
                messages.pop_first();
                clock = clock.max(now);
            }
            (by, began) = (Some(n), now);
        }
        unreachable!("every item is served once")
    }

    /// Why an order ended at an item: whether that was `late` on a free core,
    /// and in the models with no real wait, those on a free core, all, and all
    /// with the grace phase begun early.
    fn why(late: bool, too_late: [bool; 4]) -> Ends {
        match too_late {
            _ if late => Ends::Limit,
            [true, ..] => Ends::Reordered,
            [_, true, ..] => Ends::Waited,
            [_, _, true, _] => Ends::WaitedBehindAnother,
            [.., true] => Ends::EarlyGrace,
            _ => Ends::Wrong,
        }
    }

    /// Not that every order ends as on a free core: `Waited`,
    /// `WaitedBehindAnother`, `Reordered` and `EarlyGrace` are known ends.
    #[test]
    fn no_order_gets_more_than_the_limit_or_ends_without_a_known_reason() {
        let mut output = Some(run_ok("export default 1"));
        with_scope(|scope| {
            let mut ends = BTreeMap::<Ends, u32>::new();
            for seed in 0..ORDERS {
                let order = Order::generate(seed);
                let (_, end) = went(scope, &order, &mut output);
                assert_ne!(end, Ends::Wrong, "seed {seed}: {order:?}");
                *ends.entry(end).or_default() += 1;
            }
            crate::log!("{ORDERS} orders: {ends:?}");
            for end in [Ends::Done, Ends::Limit, Ends::Waited] {
                assert!(ends.contains_key(&end), "no order was {end:?}");
            }
        });
    }

    const ORDERS: u64 = 3_000;
}
