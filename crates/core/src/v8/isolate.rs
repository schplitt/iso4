//! Isolate creation and its per-instance state: the platform, limits, the
//! termination reason, the ArrayBuffer budget, the CPU budget, and the warm
//! `InstanceCore` with its idle settle.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::Duration;

use crate::database::{Database, Interrupt};
use crate::errors::{failure, DbOutcomeUnknown};
use crate::types;
use crate::types::{HostGlobalDef, ImportBinding};
use crate::v8::bridge::StubSlots;
use crate::v8::guard::{GuardTarget, InstanceGuard};
use crate::v8::modules::{evaluate_prefix_module, host_import_meta_callback};
use crate::v8::oom_label::{OomRecord, OomRunLabel};
use crate::v8::runtable::RunTable;
use crate::v8::{FailureOutput, RunError};

static INIT: Once = Once::new();

/// `EngineOptions::cores`, set once by `Engine::start`; unset = the machine's count.
static CORES: OnceLock<std::num::NonZeroUsize> = OnceLock::new();

pub(crate) fn set_cores(n: std::num::NonZeroUsize) {
    let _ = CORES.set(n);
}

pub(crate) fn cores_option() -> Option<std::num::NonZeroUsize> {
    CORES.get().copied()
}

/// `EngineOptions::max_waiting`, set once by `Engine::start`; unset = `MAX_WAITING`.
static MAX_WAITING_OPT: OnceLock<std::num::NonZeroUsize> = OnceLock::new();

pub(crate) fn set_max_waiting(n: std::num::NonZeroUsize) {
    let _ = MAX_WAITING_OPT.set(n);
}

/// `EngineOptions::max_waiting`, else `MAX_WAITING`.
pub(crate) fn max_waiting() -> usize {
    MAX_WAITING_OPT
        .get()
        .map_or(crate::v8::MAX_WAITING, |n| n.get())
}

/// `EngineOptions::cores`, else the machine's count. More warm instances
/// per prefix than this can never execute in parallel.
pub(crate) fn core_count() -> usize {
    static MACHINE: OnceLock<usize> = OnceLock::new();
    match cores_option() {
        Some(n) => n.get(),
        None => {
            *MACHINE.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
        }
    }
}

#[derive(Default)]
pub(crate) struct LogBuffers {
    pub(crate) stdout: Vec<String>,
    pub(crate) stderr: Vec<String>,
    /// Running total of bytes across all stdout lines (excluding newlines).
    pub(super) stdout_bytes: usize,
    /// Running total of bytes across all stderr lines (excluding newlines).
    pub(super) stderr_bytes: usize,
    /// Cap for stdout. Zero = no limit.
    pub(super) max_stdout_bytes: u32,
    /// Cap for stderr. Zero = no limit.
    pub(super) max_stderr_bytes: u32,
}

/// Initialize the V8 platform. Safe to call from multiple threads -
/// `Once` ensures it runs exactly once per process.
pub fn init_platform() {
    init_platform_with(|| {});
}

/// Starts V8 after `settings` stores what the start reads; `false` when V8
/// had already started, so `settings` did not run.
pub(crate) fn init_platform_with(settings: impl FnOnce()) -> bool {
    let mut ran = false;
    INIT.call_once(|| {
        // Seeds from libc's getentropy: no /dev/urandom under the file rules.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        v8::V8::set_entropy_source(fill_random);
        settings();
        ran = true;
        // Keep concurrent recompilation on (no --single-threaded, --predictable or
        // --no-concurrent-recompilation): code_install.cc re-requests its install.

        // As in workerd.
        v8::V8::set_flags_from_string("--noincremental-marking");
        // Buffers freed in the collection, so a refused request's retry sees them.
        // Remove with our own V8 build (Cloudflare external-memory patch).
        v8::V8::set_flags_from_string("--no-concurrent-array-buffer-sweeping");
        // Sparkplug's install request is lost on relock and code_install.cc does not
        // re-request it, so Sparkplug compiles inline; measured no slower.
        v8::V8::set_flags_from_string("--no-concurrent-sparkplug");
        // Before initialize: V8 can run out of memory before any isolate exists.
        crate::native::set_fatal_callbacks();
        // ICU data comes with the prebuilt V8, statically linked. Nothing to
        // load here: a missing one aborts the process on the first
        // locale-aware call, which the Intl tests cover.
        let platform = crate::native::new_platform().make_shared();
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
        // An unprotected platform may still take a key it never uses.
        if !crate::native::unprotected() {
            super::cores::note_v8_thread();
        }
    });
    ran
}

// Per thread: V8 seeds an isolate's generator on the thread that first uses it.
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
thread_local! {
    static FILL_RANDOM_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn fill_random(buf: &mut [u8]) -> bool {
    #[cfg(test)]
    FILL_RANDOM_CALLS.set(FILL_RANDOM_CALLS.get() + 1);
    // getentropy takes at most 256 bytes per call.
    buf.chunks_mut(256).all(|chunk| {
        // SAFETY: writes at most `chunk.len()` bytes into `chunk`.
        unsafe { libc::getentropy(chunk.as_mut_ptr().cast(), chunk.len()) == 0 }
    })
}

// ── Limits ───────────────────────────────────────────────────────────────────

/// Resource limits for a single run. Zero means "no limit" for that field,
/// except CPU and wall time, which are never zero (a run with 0 is refused).
#[derive(Clone, Copy)]
pub struct Limits {
    pub wall_time_ms: u32,
    pub cpu_time_ms: u32,
    /// The terminating line: `CreateParams::heap_limits` +
    /// `add_near_heap_limit_callback` + the ArrayBuffer budget. Zero = none.
    pub hard_memory_mb: u32,
    /// Maximum byte length of the exports value blob.
    /// Zero means no limit. Violation → `RunError::ExportTooLarge`.
    pub max_export_bytes: u32,
    /// Maximum bytes captured across all stdout lines.
    /// Zero means no limit. Lines that would exceed the cap are silently dropped.
    pub max_stdout_bytes: u32,
    /// Maximum bytes captured across all stderr lines.
    /// Zero means no limit. Lines that would exceed the cap are silently dropped.
    pub max_stderr_bytes: u32,
    /// Maximum bytes the sandbox may send as arguments in a single bridge call
    /// (sandbox → host). Zero means no per-call cap.
    pub max_bridge_call_bytes: u32,
    /// Maximum number of bridge calls (globals + host imports combined) a
    /// single run may make. Zero means no per-run limit.
    /// Default on the TS side is 10 when the host does not set an explicit
    /// value, so the door is never accidentally left open.
    pub max_bridge_calls: u32,
    /// Wall budget for the `waitUntil` epilogue after the run's value settles.
    /// Zero disables the epilogue: registered background work dies at settle.
    pub grace_ms: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            wall_time_ms: types::DEFAULT_WALL_TIME_MS,
            cpu_time_ms: types::DEFAULT_CPU_TIME_MS,
            hard_memory_mb: 0,
            max_export_bytes: 0,
            max_stdout_bytes: 0,
            max_stderr_bytes: 0,
            max_bridge_call_bytes: 0,
            max_bridge_calls: 0,
            grace_ms: 0,
        }
    }
}

impl Limits {
    pub fn new(l: &types::RunLimits, heap: types::HeapLimits) -> Self {
        Limits {
            wall_time_ms: l.wall_time_ms,
            cpu_time_ms: l.cpu_time_ms,
            hard_memory_mb: heap.hard_memory_mb,
            max_export_bytes: l.max_export_bytes,
            max_stdout_bytes: l.max_stdout_bytes,
            max_stderr_bytes: l.max_stderr_bytes,
            max_bridge_call_bytes: l.max_bridge_call_bytes,
            max_bridge_calls: l.max_bridge_calls,
            grace_ms: l.grace_ms,
        }
    }
}

/// Termination reason set by the first enforcer to fire — a limit guard, or
/// a hard abort's mid-turn kill ([`crate::v8::GuardCtl::abort_executing`]).
///
/// Stored in a [`ReasonCell`] - first write wins, subsequent writes are
/// no-ops. Absence of a fired guard is represented naturally by
/// `ReasonCell::get()` returning `None`. The kill writes its reason BEFORE
/// `terminate_execution`, so detection never rides on V8's transient
/// terminate flag (which a microtask checkpoint can consume silently).
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum TerminationReason {
    Wall,
    Cpu,
    Memory,
    Abort,
    /// Sandbox code called dynamic `import()`; carries the run's message.
    Import(Arc<str>),
    /// A save to the database has an unknown outcome, see [`Copies`].
    Database(DbOutcomeUnknown),
}

impl TerminationReason {
    /// How the run that was stopped fails.
    pub(crate) fn error(self) -> RunError {
        match self {
            Self::Wall => RunError::WallTimeout,
            Self::Cpu => RunError::CpuTimeout,
            Self::Memory => RunError::MemoryLimit,
            Self::Abort => RunError::Aborted,
            Self::Import(message) => RunError::Import(message.to_string()),
            Self::Database(why) => RunError::DbOutcomeUnknown(why),
        }
    }
}

/// First-writer-wins slot for the run's termination reason, shared between
/// the watchdog, the near-heap callback, the ArrayBuffer allocator, and
/// the classification sites.
///
/// Not a `OnceLock`, which cannot be re-armed: the allocator and the
/// near-heap callback are registered once per *isolate* while guards and
/// classification are per *call*, so a reused isolate (warm instances)
/// needs one long-lived cell that resets between calls.
pub(crate) struct ReasonCell {
    reason: Mutex<Option<TerminationReason>>,
    /// A fatal bridge violation terminated without a reason; no JS check may
    /// ever consume that terminate, so the taint verdict reads this instead.
    pub(super) bare_terminate: AtomicBool,
    /// Called with every reason: ends what runs outside of V8.
    on_end: Mutex<Option<Interrupt>>,
}

impl ReasonCell {
    pub(super) fn new() -> Self {
        Self {
            reason: Mutex::new(None),
            bare_terminate: AtomicBool::new(false),
            on_end: Mutex::new(None),
        }
    }

    /// Until it is taken away again with `None`, `interrupt` is called whenever
    /// the run gets a reason to end, on the thread that gives it.
    pub(super) fn on_end(&self, interrupt: Option<Interrupt>) {
        *self.on_end.lock().unwrap_or_else(|p| p.into_inner()) = interrupt;
    }

    /// First write wins; later writes are no-ops, matching `OnceLock::set`.
    pub(super) fn set(&self, reason: TerminationReason) {
        let mut slot = self.reason.lock().unwrap_or_else(|p| p.into_inner());
        slot.get_or_insert(reason);
        drop(slot);
        if let Some(interrupt) = &*self.on_end.lock().unwrap_or_else(|p| p.into_inner()) {
            interrupt();
        }
    }

    /// Puts `reason` over what is there.
    pub(super) fn replace(&self, reason: TerminationReason) {
        *self.reason.lock().unwrap_or_else(|p| p.into_inner()) = Some(reason);
    }

    pub(crate) fn get(&self) -> Option<TerminationReason> {
        self.reason
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub(super) fn bare_terminate(&self) -> bool {
        self.bare_terminate.load(Ordering::Relaxed)
    }

    /// Clear the slot for the next call on a reused isolate. Only safe while
    /// no JS is executing and no guards are armed — i.e. between calls.
    pub(super) fn reset(&self) {
        *self.reason.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.bare_terminate.store(false, Ordering::Relaxed);
    }
}

/// Heap data passed to [`near_heap_limit_cb`] as a raw pointer. It must
/// outlive the isolate: V8's teardown GC in `Isolate::Dispose()` can call it.
pub(super) struct NearHeapData {
    /// Set once, right after the isolate exists.
    handle: OnceLock<v8::IsolateHandle>,
    reason: Arc<ReasonCell>,
    hard_bytes: usize,
    /// The isolate's one raise has been handed out.
    raised: AtomicBool,
}

impl NearHeapData {
    pub(super) fn new(reason: &Arc<ReasonCell>, hard_memory_mb: u32) -> Box<Self> {
        Box::new(Self {
            handle: OnceLock::new(),
            reason: Arc::clone(reason),
            hard_bytes: hard_memory_mb as usize * 1024 * 1024,
            raised: AtomicBool::new(false),
        })
    }
}

/// A capped isolate's hard line in bytes, in an isolate slot.
pub(super) struct HeapLine(u64);

/// A warm instance's soft line in bytes, in an isolate slot.
pub(super) struct SoftLine(u64);

/// The old-generation limit granted during teardown. Far above any real heap,
/// and small enough that V8's `MaxReserved()` sum cannot overflow.
const TEARDOWN_HEAP_LIMIT: usize = 1 << 40;

// ── ArrayBuffer budget allocator ─────────────────────────────────────────────
//
// V8's `heap_limits` only caps the JS heap (strings, plain objects, closures).
// TypedArray / ArrayBuffer backing stores are allocated through a separate
// allocator interface and would otherwise bypass the cap entirely. This
// allocator counts the backing stores V8 allocates (not host-made ones such as
// stream chunks), refuses a request that cannot fit the budget with the objects
// of the last full collection, and asks for a collection once buffers grew a
// step past the last one. Into V8 it only calls the thread-safe
// `request_interrupt`.
//
// The state is heap-allocated via `Arc` so it can be shared between the
// allocator (which is registered in `CreateParams` *before* the isolate
// exists) and the run context (which sets the `IsolateHandle` *after* the
// isolate is created via the `OnceLock<IsolateHandle>` field).

/// workerd's external-memory soft step (V8's `kExternalAllocationSoftLimit`):
/// V8 does not reliably collect for buffer growth, so the runtime asks for a collection.
/// Remove with our own V8 build (Cloudflare external-memory patch).
const GC_SOFT_STEP: usize = 64 << 20;
/// Below this a small line would mean a full collection every few MB of churn.
const GC_MIN_STEP: usize = 4 << 20;

/// The largest buffer, `maxByteLength` or `transfer()` length when uncapped
/// (capped: the hard line); V8 throws a RangeError above it before reserving.
/// Remove with our own V8 build (Cloudflare external-memory patch).
pub(super) const UNCAPPED_MAX_BUFFER: usize = (32 << 30) - 1;

/// Work for [`memory_interrupt`]: a collection.
const WORK_COLLECT: u8 = 1;
/// Work for [`memory_interrupt`]: the memory check (`heap_check`).
pub(super) const WORK_CHECK: u8 = 2;

pub(super) struct BudgetAllocState {
    /// Currently allocated ArrayBuffer bytes. Only isolate boot (no handle
    /// yet) can push it past `budget`; later requests that would are refused.
    pub(super) used: AtomicUsize,
    /// Hard cap in bytes; `usize::MAX` when uncapped.
    pub(super) budget: usize,
    /// Set once, immediately after `Isolate::new` returns.
    pub(super) handle: OnceLock<v8::IsolateHandle>,
    /// Shared with wall / cpu guards — first writer wins.
    pub(super) reason: Arc<ReasonCell>,
    /// `used` at the last full collection, lowered whenever `used` drops below it.
    gc_base: AtomicUsize,
    /// The same base for V8's external total, which includes `resize()`.
    ext_base: AtomicU64,
    /// Growth over a base that asks for a collection: min(64 MB, hard / 2), at least 4 MB.
    gc_step: usize,
    /// Object bytes (`used_heap_size`) after the last full collection; capped only.
    heap_seen: AtomicUsize,
    /// `WORK_*` bits for the next [`memory_interrupt`].
    pub(super) work: AtomicU8,
    /// A [`memory_interrupt`] is queued; at most one at a time.
    pub(super) pending: AtomicBool,
    /// V8's `MaxAllocationSize()`; lifted while a host value's bytes are read.
    max: AtomicUsize,
    /// The last request was refused.
    refused: AtomicBool,
}

impl BudgetAllocState {
    fn new(hard_memory_mb: u32, reason: &Arc<ReasonCell>) -> Self {
        let budget = match hard_memory_mb {
            0 => usize::MAX,
            mb => mb as usize * 1024 * 1024,
        };
        Self {
            used: AtomicUsize::new(0),
            budget,
            handle: OnceLock::new(),
            reason: Arc::clone(reason),
            gc_base: AtomicUsize::new(0),
            ext_base: AtomicU64::new(0),
            gc_step: GC_SOFT_STEP.min(budget / 2).max(GC_MIN_STEP),
            heap_seen: AtomicUsize::new(0),
            work: AtomicU8::new(0),
            pending: AtomicBool::new(false),
            max: AtomicUsize::new(budget.min(UNCAPPED_MAX_BUFFER)),
            refused: AtomicBool::new(false),
        }
    }

    pub(super) fn capped(&self) -> bool {
        self.budget != usize::MAX
    }

    /// Counts `n` bytes, or refuses them when they do not fit with the objects of
    /// the last full collection (never at boot); calls no V8 but `request_interrupt`.
    /// Remove with our own V8 build (Cloudflare external-memory patch).
    #[inline]
    fn reserve(&self, n: usize) -> bool {
        let booting = self.handle.get().is_none();
        let heap = self.heap_seen.load(Ordering::Relaxed);
        let counted = self
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(n)
                    .filter(|&total| booting || total.saturating_add(heap) <= self.budget)
            });
        let Ok(prev) = counted else {
            self.refused.store(true, Ordering::Relaxed);
            return false;
        };
        // Only the last request counts: V8's retry after a collect may succeed.
        self.refused.store(false, Ordering::Relaxed);
        // `checked_add` above passed, so this cannot overflow.
        if self.gc_due(prev + n) {
            self.request(WORK_COLLECT);
        }
        true
    }

    /// workerd's external-memory rule (`HandleExternalMemoryInterrupt`).
    /// Remove with our own V8 build (Cloudflare external-memory patch).
    fn gc_due(&self, used: usize) -> bool {
        used > self
            .gc_base
            .load(Ordering::SeqCst)
            .saturating_add(self.gc_step)
    }

    /// The same rule for V8's external total ([`heap_check`]): growth by `resize()`.
    /// Remove with our own V8 build (Cloudflare external-memory patch).
    fn ext_due(&self, total: u64) -> bool {
        let base = self.ext_base.fetch_min(total, Ordering::Relaxed).min(total);
        total > base.saturating_add(self.gc_step as u64)
    }

    /// Any thread: queue `work` for [`memory_interrupt`] on the isolate thread.
    pub(super) fn request(&self, work: u8) {
        self.work.fetch_or(work, Ordering::SeqCst);
        if self.pending.swap(true, Ordering::SeqCst) {
            return;
        }
        let data = self as *const Self as *mut c_void;
        let queued = self
            .handle
            .get()
            .is_some_and(|h| h.request_interrupt(memory_interrupt, data));
        if !queued {
            self.pending.store(false, Ordering::SeqCst);
        }
    }

    /// After a top-level `lock()`: V8 cleared the interrupt flags, so queued
    /// work is asked for again.
    pub(super) fn relocked(&self) {
        self.pending.store(false, Ordering::SeqCst);
        if self.work.load(Ordering::SeqCst) != 0 {
            self.request(0);
        }
    }
}

/// Runs the queued `WORK_*` on the isolate thread. A stale one is harmless: a
/// collection, or a check of the memory the isolate holds right now.
unsafe extern "C" fn memory_interrupt(mut isolate: v8::UnsafeRawIsolatePtr, data: *mut c_void) {
    // SAFETY: `data` is the isolate's allocator state. The allocator holds a
    // reference until V8 disposes the isolate; interrupts only run before.
    let state = unsafe { &*(data as *const BudgetAllocState) };
    state.pending.store(false, Ordering::SeqCst);
    let work = state.work.swap(0, Ordering::SeqCst);
    // SAFETY: V8 passes the isolate this interrupt runs on, on its thread.
    let isolate = unsafe { v8::Isolate::ref_from_raw_isolate_ptr_mut(&mut isolate) };
    // Unless a collection since the request made it moot.
    if work & WORK_COLLECT != 0 && state.gc_due(state.used.load(Ordering::SeqCst)) {
        // Remove with our own V8 build (Cloudflare external-memory patch).
        isolate.memory_pressure_notification(v8::MemoryPressureLevel::Critical);
    }
    if work & WORK_CHECK == 0 || state.reason.get().is_some() {
        return;
    }
    if let Some((_, true)) = heap_check(isolate, &state.reason) {
        state.reason.set(TerminationReason::Memory);
        isolate.terminate_execution();
    }
}

/// After every full collection: the bases of both collect rules, and the object
/// bytes the allocator adds to its count. Runs on the isolate's thread.
/// Remove with our own V8 build (Cloudflare external-memory patch).
unsafe extern "C" fn gc_epilogue(
    mut isolate: v8::UnsafeRawIsolatePtr,
    _type: v8::GCType,
    _flags: v8::GCCallbackFlags,
    data: *mut c_void,
) {
    // SAFETY: `data` is the isolate's allocator state. The allocator holds a
    // reference until V8 destroys it, after the isolate's last collection.
    let state = unsafe { &*(data as *const BudgetAllocState) };
    let used = &state.used;
    state
        .gc_base
        .store(used.load(Ordering::SeqCst), Ordering::SeqCst);
    // Lowered again for a free between the load and the store; SeqCst as in free.
    state
        .gc_base
        .fetch_min(used.load(Ordering::SeqCst), Ordering::SeqCst);
    // SAFETY: V8 passes the isolate being collected, on its own thread.
    let isolate = unsafe { v8::Isolate::ref_from_raw_isolate_ptr_mut(&mut isolate) };
    let read = memory_reading(isolate);
    state
        .ext_base
        .store(read.memory - read.heap, Ordering::Relaxed);
    if state.capped() {
        state.heap_seen.store(read.heap as usize, Ordering::Relaxed);
    }
}

/// Counts, then allocates; a refusal or a failed allocation returns null.
fn budget_alloc(state: &BudgetAllocState, n: usize, zeroed: bool) -> *mut c_void {
    if n == 0 || !state.reserve(n) {
        return std::ptr::null_mut();
    }
    let p = std::alloc::Layout::array::<u8>(n).map_or(std::ptr::null_mut(), |l| {
        // SAFETY: the layout has a non-zero size (n > 0).
        unsafe {
            if zeroed {
                std::alloc::alloc_zeroed(l)
            } else {
                std::alloc::alloc(l)
            }
        }
    });
    if p.is_null() {
        state.used.fetch_sub(n, Ordering::Relaxed);
    }
    p as *mut c_void
}

/// Vtable functions must be `unsafe extern "C"` free functions.
unsafe extern "C" fn budget_alloc_alloc(state: &BudgetAllocState, n: usize) -> *mut c_void {
    budget_alloc(state, n, true)
}

unsafe extern "C" fn budget_alloc_alloc_uninit(state: &BudgetAllocState, n: usize) -> *mut c_void {
    budget_alloc(state, n, false)
}

unsafe extern "C" fn budget_alloc_free(state: &BudgetAllocState, data: *mut c_void, n: usize) {
    if data.is_null() || n == 0 {
        return;
    }
    let left = state.used.fetch_sub(n, Ordering::SeqCst).saturating_sub(n);
    // Remove with our own V8 build (Cloudflare external-memory patch).
    state.gc_base.fetch_min(left, Ordering::SeqCst);
    // SAFETY: V8 frees only what `allocate` returned for this same `n`, with
    // the layout `Layout::array::<u8>(n)`, which is `(n, 1)`.
    unsafe {
        std::alloc::dealloc(
            data as *mut u8,
            std::alloc::Layout::from_size_align_unchecked(n, 1),
        )
    };
}

unsafe extern "C" fn budget_alloc_drop(state: *const BudgetAllocState) {
    // SAFETY: V8 calls this once, with the reference `Arc::into_raw` leaked
    // for the allocator at isolate creation.
    drop(unsafe { Arc::from_raw(state) });
}

/// The allocator V8 uses for ArrayBuffer backing stores, so new buffers are
/// charged against the run's memory budget.
///
/// There is no `reallocate` hook (V8 dropped it): a copy-resize is
/// `allocate` + copy + `free`. Resizable buffers grow in reserved pages,
/// past this allocator; the check while a step runs covers them.
pub(super) static BUDGET_ALLOC_VTABLE: v8::RustAllocatorVtable<BudgetAllocState> =
    v8::RustAllocatorVtable {
        allocate: budget_alloc_alloc,
        allocate_uninitialized: budget_alloc_alloc_uninit,
        free: budget_alloc_free,
        drop: budget_alloc_drop,
        max_allocation_size: None,
    };

/// Near-heap-limit callback registered when `limits.hard_memory_mb > 0`.
///
/// No raise makes V8 abort, so the first live call raises once; later ones do not.
///
/// # Safety
/// `data` is a `*mut NearHeapData` that outlives the isolate, teardown included.
pub(super) extern "C" fn near_heap_limit_cb(
    data: *mut std::ffi::c_void,
    current_heap_limit: usize,
    _initial_heap_limit: usize,
) -> usize {
    // SAFETY: V8 passes back the `NearHeapData` registered at isolate creation,
    // which drops after the isolate (see `# Safety`).
    let d = unsafe { &*(data as *const NearHeapData) };
    // The reason goes first, as at every kill; at teardown nothing reads it.
    d.reason.set(TerminationReason::Memory);
    // rusty_v8 nulls the handle before Dispose(): false means teardown.
    if !d.handle.get().is_some_and(|h| h.terminate_execution()) {
        return current_heap_limit.max(TEARDOWN_HEAP_LIMIT);
    }
    if d.raised.swap(true, Ordering::Relaxed) {
        return current_heap_limit;
    }
    current_heap_limit
        .saturating_add(32 * 1024 * 1024)
        .max(2 * d.hard_bytes)
}

/// Wasm is removed from the sandbox for now (DESIGN §7.5): the global is
/// deleted at every boot (`webtypes::delete_removed_globals`); this
/// isolate-wide denial backstops codegen.
pub(super) unsafe extern "C" fn deny_wasm_codegen(
    _context: v8::Local<v8::Context>,
    _source: v8::Local<v8::String>,
) -> bool {
    false
}

/// Dynamic `import()` ends the whole run: records the reason, then terminates
/// so no guest `try`/`catch` can observe it. Reads the isolate's reason slot.
fn dynamic_import_callback<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    _host_defined_options: v8::Local<'s, v8::Data>,
    _resource_name: v8::Local<'s, v8::Value>,
    specifier: v8::Local<'s, v8::String>,
    _import_attributes: v8::Local<'s, v8::FixedArray>,
) -> Option<v8::Local<'s, v8::Promise>> {
    // Bounded copy: the specifier is guest-built and may be hundreds of MB.
    let mut head = [0u16; 256];
    let len = specifier.length().min(head.len());
    specifier.write_v2(scope, 0, &mut head, v8::WriteFlags::empty());
    let cut = specifier.length() > head.len();
    let mut head = &head[..len];
    // A cut inside a surrogate pair would decode to U+FFFD.
    if cut && head.last().is_some_and(|u| (0xD800..0xDC00).contains(u)) {
        head = &head[..len - 1];
    }
    let ellipsis = if cut { "…" } else { "" };
    let message = format!(
        "dynamic import() is not supported: '{}{ellipsis}'",
        String::from_utf16_lossy(head)
    );
    if let Some(reason) = scope.get_slot::<Arc<ReasonCell>>() {
        reason.set(TerminationReason::Import(message.into()));
    }
    if terminate_here(scope) {
        return None;
    }
    // Not delivered yet: a never-settling promise; the pending terminate and
    // the reason end the run at the next check.
    v8::PromiseResolver::new(scope).map(|r| r.get_promise(scope))
}

/// Terminates and lands it inside the current native call (a TryCatch would eat
/// it); `true` once it landed.
fn terminate_here(scope: &mut v8::PinScope) -> bool {
    scope.terminate_execution();
    if let Some(script) = v8::String::new(scope, "for (let i = 0; i < 2; i++) {}")
        .and_then(|src| v8::Script::compile(scope, src, None))
    {
        script.run(scope);
    }
    scope.is_execution_terminating()
}

/// Replaces `ArrayBuffer.prototype.resize` (snapshot build): growth commits
/// pages past the allocator.
/// Remove with our own V8 build (Cloudflare external-memory patch).
pub(crate) fn install_resize_check(scope: &mut v8::PinScope) -> Result<(), RunError> {
    fn get<'s>(
        scope: &mut v8::PinScope<'s, '_>,
        obj: v8::Local<'s, v8::Object>,
        name: &str,
    ) -> Option<v8::Local<'s, v8::Value>> {
        let key = v8::String::new(scope, name)?;
        obj.get(scope, key.into())
    }
    let fail = || RunError::Internal("failed to install ArrayBuffer resize".to_string());
    let global = scope.get_current_context().global(scope);
    let proto = get(scope, global, "ArrayBuffer")
        .and_then(|c| v8::Local::<v8::Object>::try_from(c).ok())
        .and_then(|c| get(scope, c, "prototype"))
        .and_then(|p| v8::Local::<v8::Object>::try_from(p).ok())
        .ok_or_else(fail)?;
    let original = get(scope, proto, "resize")
        .and_then(|f| v8::Local::<v8::Function>::try_from(f).ok())
        .ok_or_else(fail)?;
    let name = v8::String::new(scope, "resize").ok_or_else(fail)?;
    // Kept under a private key: as the wrapper's data it made every isolate boot slower.
    let private_name = v8::String::new(scope, "iso4.resize").ok_or_else(fail)?;
    let private = v8::Private::for_api(scope, Some(private_name));
    global
        .set_private(scope, private, original.into())
        .filter(|ok| *ok)
        .ok_or_else(fail)?;
    let wrapper = v8::Function::builder(resize_callback)
        .length(1)
        .constructor_behavior(v8::ConstructorBehavior::Throw)
        .build(scope)
        .ok_or_else(fail)?;
    wrapper.set_name(name);
    proto
        .define_own_property(
            scope,
            name.into(),
            wrapper.into(),
            v8::PropertyAttribute::DONT_ENUM,
        )
        .filter(|ok| *ok)
        .ok_or_else(fail)?;
    Ok(())
}

/// The original `resize`, then, if it grew the buffer, the hard-line check
/// before the guest can write into the new pages: over it, the run ends here.
pub(crate) fn resize_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let global = scope.get_current_context().global(scope);
    let original = v8::String::new(scope, "iso4.resize")
        .map(|name| v8::Private::for_api(scope, Some(name)))
        .and_then(|private| global.get_private(scope, private))
        .and_then(|f| v8::Local::<v8::Function>::try_from(f).ok());
    let reason = scope.get_slot::<Arc<ReasonCell>>().cloned();
    // Fails closed: without the original or the reason slot, nothing is resized.
    let (Some(original), Some(reason)) = (original, reason) else {
        match v8::String::new(scope, "[iso4] ArrayBuffer resize is unavailable") {
            Some(message) => {
                let error = v8::Exception::error(scope, message);
                scope.throw_exception(error);
            }
            None => {
                terminate_here(scope);
            }
        }
        return;
    };
    let length = |this: v8::Local<v8::Object>| {
        v8::Local::<v8::ArrayBuffer>::try_from(this).map_or(0, |b| b.byte_length())
    };
    let before = length(args.this());
    let Some(result) = original.call(scope, args.this().into(), &[args.get(0)]) else {
        return;
    };
    rv.set(result);
    if length(args.this()) <= before {
        return;
    }
    if reason.get().is_none() && heap_check(scope, &reason).is_some_and(|(_, over)| over) {
        reason.set(TerminationReason::Memory);
        terminate_here(scope);
    }
}

/// Reads a value the host sent. A buffer above the cap goes to the allocator,
/// which refuses it: the run fails for memory, not "failed to deserialize".
pub(super) fn deserialize_host_value<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    bytes: &[u8],
) -> Option<v8::Local<'s, v8::Value>> {
    let value = deserialize_host_bytes(scope, bytes)?;
    // Runs guest-patchable JS, so only after the cap is back.
    crate::blob::rehydrate_web_types(scope, bytes, value)
}

/// [`deserialize_host_value`] without web types. The cap is lifted only for
/// the V8 read, which runs no JS.
pub(super) fn deserialize_host_bytes<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    bytes: &[u8],
) -> Option<v8::Local<'s, v8::Value>> {
    let state = scope.get_slot::<Arc<BudgetAllocState>>().cloned();
    let Some(state) = state.filter(|s| s.capped()) else {
        return crate::blob::deserialize_value(scope, bytes);
    };
    let value = {
        let _lift = LiftedCap::new(&state);
        crate::blob::deserialize_value(scope, bytes)
    };
    if value.is_none() && state.refused.load(Ordering::Relaxed) {
        state.reason.set(TerminationReason::Memory);
    }
    value
}

/// Lifts the size cap; restores it on drop.
struct LiftedCap<'a>(&'a BudgetAllocState);

impl<'a> LiftedCap<'a> {
    fn new(state: &'a BudgetAllocState) -> Self {
        state.max.store(UNCAPPED_MAX_BUFFER, Ordering::Relaxed);
        state.refused.store(false, Ordering::Relaxed);
        Self(state)
    }
}

impl Drop for LiftedCap<'_> {
    fn drop(&mut self) {
        let max = self.0.budget.min(UNCAPPED_MAX_BUFFER);
        self.0.max.store(max, Ordering::Relaxed);
    }
}

/// Wire the dynamic `import()` handler and the reason slot it reports into.
pub(super) fn install_dynamic_import(isolate: &mut v8::OwnedIsolate, reason: &Arc<ReasonCell>) {
    isolate.set_slot(Arc::clone(reason));
    isolate.set_host_import_module_dynamically_callback(dynamic_import_callback);
}

/// Tracks how much CPU the guest's own thread has burned.
///
/// `enter()` / `leave()` bracket each period when V8 is actually running JS
/// — one epoch per turn, entered when a turn starts executing and left at
/// turn exit, on whichever core loop thread runs the turn, so time parked
/// between turns (bridge waits, waits for a core) is never counted.
/// Compile/instantiate time is excluded by entering only right before
/// `module.evaluate()` in the start turn.
///
/// The epoch reads the executing thread's CPU clock, not the wall clock, so
/// time descheduled behind other threads is not charged. An epoch opens and
/// closes on one thread, inside one turn. V8's background threads (GC,
/// compilation) are outside any one thread's clock, so not attributed.
pub struct CpuBudget {
    accumulated_ns: AtomicU64,
    epoch: Mutex<Option<CpuEpoch>>,
}

/// An open epoch: the executing thread's clock, for the watchdog to read
/// remotely, and that thread's reading when the epoch opened. The owning
/// thread closes the epoch with its own cheaper read of the same counter.
struct CpuEpoch {
    clock: crate::cpuclock::ThreadClock,
    start_ns: u64,
}

impl CpuBudget {
    pub fn new() -> Self {
        Self {
            accumulated_ns: AtomicU64::new(0),
            epoch: Mutex::new(None),
        }
    }

    /// Mark the start of a V8 execution epoch on the calling thread.
    pub fn enter(&self) {
        let epoch = CpuEpoch {
            clock: crate::cpuclock::ThreadClock::current(),
            start_ns: crate::cpuclock::self_ns(),
        };
        *self.epoch.lock().unwrap_or_else(|p| p.into_inner()) = Some(epoch);
    }

    /// End the current epoch and accumulate the CPU it burned. Runs on the
    /// executing thread, so it reads its own clock directly.
    pub fn leave(&self) {
        let now_ns = crate::cpuclock::self_ns();
        let mut g = self.epoch.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(e) = g.take() {
            self.accumulated_ns
                .fetch_add(now_ns.saturating_sub(e.start_ns), Ordering::Relaxed);
        }
    }

    /// Total CPU burned so far, including any epoch still open. Reading an
    /// open epoch takes the executing thread's clock remotely.
    fn elapsed_ns(&self) -> u64 {
        let base = self.accumulated_ns.load(Ordering::Relaxed);
        let active = self
            .epoch
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|e| e.clock.read_ns().saturating_sub(e.start_ns))
            .unwrap_or(0);
        base + active
    }

    /// Total accumulated CPU time in milliseconds.
    pub fn elapsed_ms(&self) -> u64 {
        self.elapsed_ns() / 1_000_000
    }

    /// Total accumulated CPU time in milliseconds with microsecond
    /// resolution. The integer `elapsed_ms` is enough for the CPU guard; the
    /// run result reports this precise value so sub-millisecond runs don't
    /// read as `0`.
    pub fn elapsed_ms_precise(&self) -> f64 {
        (self.elapsed_ns() as f64 / 1_000.0).round() / 1_000.0
    }
}

/// Wall-clock elapsed time since `start` in milliseconds, rounded to
/// microsecond resolution (three decimal places). The wire carries
/// durations as f64, so sub-millisecond runs stay visible.
pub(crate) fn elapsed_ms(start: std::time::Instant) -> f64 {
    (start.elapsed().as_secs_f64() * 1_000_000.0).round() / 1_000.0
}

/// Everything that lives as long as an isolate: the isolate itself, its
/// context, the once-per-instance installs (console, web runtime, async
/// context), and the evaluated prefix module. One-off runs build the same
/// state per run (`OneoffRun`); a warm instance builds one, then keeps it
/// across calls as a [`SharedCore`] that takes turns on the core loops.
pub struct InstanceCore<I = v8::OwnedIsolate> {
    // Field order is drop order: the Globals must die before the isolate.
    pub(super) context: v8::Global<v8::Context>,
    pub(super) prefix_module: v8::Global<v8::Module>,
    pub(super) isolate: I,
    /// Per-run state table. The once-per-instance native installs (console,
    /// web runtime, waitUntil, bridge stubs) hold a raw pointer into this
    /// Box (stable address) and route by the attributed run token.
    pub(super) run_table: CoreTable,
    /// Termination-reason slot shared with the near-heap callback and the
    /// ArrayBuffer allocator, which are registered once per isolate. Reset
    /// per call, which is why it is a [`ReasonCell`].
    pub(super) reason: Arc<ReasonCell>,
    /// The allocator state; the allocator holds its own reference too. Its
    /// `used` counter accumulates across calls: the cap is per instance.
    pub(super) alloc_state: Arc<BudgetAllocState>,
    /// The near-heap callback's data; declared after `isolate` so it drops after it.
    #[allow(dead_code, reason = "held only so it drops after the isolate")]
    near_heap: Box<NearHeapData>,
    /// Bridge-stub identity slots (see [`super::bridge::StubSlot`]): the pointees of every
    /// stub `Function` ever created in this context. Per-run bindings live
    /// in the run table; these Boxes only carry the name + table pointer.
    pub(super) stub_slots: CoreStubs,
    /// The instance's watchdog registration (see [`InstanceGuard`]): warm-up
    /// and every turn of every call publish their budgets through it.
    pub(super) guard: InstanceGuard,
    /// True until the first call: warm-up console output (the prefix's
    /// `console.log`s) is sitting in the table's `setup_logs` and is
    /// delivered on the cold-start call's result instead of being dropped.
    pub(super) warmup_logs_pending: bool,
    /// The wire run id of the turn owner this instance processed last: the
    /// culprit named in an `ERR_INSTANCE_RESET` sweep.
    pub(super) last_culprit_run_id: u32,
    /// The OOM handler's data; declared after `isolate` so it drops after it.
    pub(crate) oom: Box<OomRecord>,
}

/// An [`InstanceCore`] whose isolate is shared: any core loop thread may lock
/// it for one turn.
pub(super) type SharedCore = InstanceCore<v8::SharedIsolate>;

/// The core's run table, movable with a shared core.
pub(super) struct CoreTable(Box<RunTable>);

// SAFETY: covers the table's `Cell`s, `RefCell`s and the `Rc`s in its run
// entries. A shared core lives in a warm unit's body; only the loop thread
// holding the unit (its state machine and the body's Mutex admit one) touches
// them, itself or through native callbacks under the isolate's Locker it
// holds, and only a loop thread drops the body (outside locks, in the Done
// branch). No `Rc` clone outlives one callback outside the table.
unsafe impl Send for CoreTable {}

impl std::ops::Deref for CoreTable {
    type Target = RunTable;
    fn deref(&self) -> &RunTable {
        &self.0
    }
}

/// The core's bridge-stub slots, movable with a shared core.
pub(super) struct CoreStubs(StubSlots);

impl std::ops::Deref for CoreStubs {
    type Target = StubSlots;
    fn deref(&self) -> &StubSlots {
        &self.0
    }
}

impl std::ops::DerefMut for CoreStubs {
    fn deref_mut(&mut self) -> &mut StubSlots {
        &mut self.0
    }
}

impl InstanceCore {
    /// Share the isolate so it can take turns on the core loops. Called on
    /// the thread that created it; the error carries the reason.
    pub(super) fn into_shared(self) -> Result<SharedCore, String> {
        let InstanceCore {
            context,
            prefix_module,
            isolate,
            run_table,
            reason,
            alloc_state,
            near_heap,
            stub_slots,
            guard,
            warmup_logs_pending,
            last_culprit_run_id,
            oom,
        } = self;
        // Rule for code that runs on a shared isolate: no v8::Weak, no cppgc.
        // SAFETY: the isolate is still on its creating thread (`OwnedIsolate`
        // is !Send). What hangs off it is Send or touched only under its
        // Locker, as for a one-off (`OneoffRun::first_turn`), plus the
        // `SoftLine` slot (a u64) and the prefix's `StubSlot` Boxes, owned by
        // this core and moved with it.
        let isolate = match unsafe { isolate.try_into_shared() } {
            Ok(shared) => shared,
            Err(e) => {
                let detail = format!("could not share the instance's isolate: {e}");
                // The Globals go before the isolate, as the field order says.
                drop((context, prefix_module));
                drop(e.into_isolate());
                return Err(detail);
            }
        };
        Ok(SharedCore {
            context,
            prefix_module,
            isolate,
            run_table,
            reason,
            alloc_state,
            near_heap,
            stub_slots,
            guard,
            warmup_logs_pending,
            last_culprit_run_id,
            oom,
        })
    }
}

/// Build an isolate with the heap cap, budget ArrayBuffer allocator, and
/// near-heap callback wired to `reason` — the CreateParams dance shared by
/// one-off setup (`OneoffRun`), warm instance creation, and
/// `prepare()` validation. `hard_memory_mb == 0` means uncapped.
/// The caller keeps `near_heap` alive past the isolate.
pub(super) fn new_capped_isolate(
    hard_memory_mb: u32,
    reason: &Arc<ReasonCell>,
    oom: &OomRecord,
    near_heap: &NearHeapData,
) -> (v8::OwnedIsolate, Arc<BudgetAllocState>) {
    // Uncapped too: the allocator's collections keep dropped buffers from piling up.
    let alloc_state = Arc::new(BudgetAllocState::new(hard_memory_mb, reason));

    let mut isolate = {
        let params = crate::snapshot::create_params();
        let params = if hard_memory_mb > 0 {
            params.heap_limits(0, hard_memory_mb as usize * 1024 * 1024)
        } else {
            params
        };
        let raw = Arc::into_raw(Arc::clone(&alloc_state));
        // SAFETY: the allocator owns the leaked reference until `budget_alloc_drop`;
        // `max` lives in that state.
        let params = unsafe {
            params.array_buffer_allocator(crate::native::new_budget_allocator(
                raw,
                &BUDGET_ALLOC_VTABLE,
                alloc_state.max.as_ptr(),
            ))
        };
        v8::Isolate::new(params)
    };
    // Never removed: its data is the allocator's state, alive until V8 destroys
    // the allocator, after the isolate's last collection.
    isolate.add_gc_epilogue_callback(
        gc_epilogue,
        Arc::as_ptr(&alloc_state) as *mut c_void,
        v8::GCType::kGCTypeMarkSweepCompact,
    );
    alloc_state.handle.set(isolate.thread_safe_handle()).ok();
    isolate.set_slot(Arc::clone(&alloc_state));
    // Sent once at creation (workerd does too); with incremental marking off it
    // starts no collection, and the level does not persist.
    isolate.memory_pressure_notification(v8::MemoryPressureLevel::Moderate);
    // SAFETY: `oom` outlives the isolate: declared before it as a local, after it
    // as an InstanceCore field.
    unsafe { crate::native::set_oom_error_handler(&mut isolate, oom) };
    isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
    isolate.set_host_initialize_import_meta_object_callback(host_import_meta_callback);
    install_dynamic_import(&mut isolate, reason);
    // Atomics.wait throws: a blocking sleep here is a DoS primitive.
    isolate.set_allow_atomics_wait(false);
    isolate.set_allow_wasm_code_generation_callback(deny_wasm_codegen);

    if hard_memory_mb > 0 {
        isolate.set_slot(HeapLine(u64::from(hard_memory_mb) << 20));
        near_heap.handle.set(isolate.thread_safe_handle()).ok();
        // `near_heap` outlives the isolate, like `oom`: the callback derefs it.
        let raw = near_heap as *const NearHeapData as *mut c_void;
        isolate.add_near_heap_limit_callback(near_heap_limit_cb, raw);
    }

    (isolate, alloc_state)
}

/// Classify a warm-up failure: a memory-cap blow keeps its own code (the
/// user's fix is a smaller prefix or a bigger cap, not faster startup); any
/// other fired guard is the fixed time budget; otherwise the fallback stands.
fn warmup_error(reason: &ReasonCell, fallback: RunError) -> RunError {
    match reason.get() {
        Some(TerminationReason::Memory) => RunError::MemoryLimit,
        Some(TerminationReason::Import(m)) => RunError::Import(m.to_string()),
        Some(_) => RunError::WarmupLimit,
        None => fallback,
    }
}

/// Fixed budget for warm-up, deliberately not user-configurable —
/// Cloudflare's script-startup limit (1 s since 2025-10) is the model. The
/// wall guard spans the per-instance runtime installs plus prefix
/// evaluation; the CPU meter counts prefix evaluation only. Isolate boot
/// itself (~0.2 ms, cannot loop) precedes the guards and is excluded — it is
/// not sandbox-controllable, so there is nothing to police. Warm-up is never
/// billed to the request that triggered it; blowing this budget reports
/// `ERR_WARMUP_LIMIT`.
pub const WARMUP_WALL_MS: u32 = 1_000;
/// CPU half of the warm-up budget; see [`WARMUP_WALL_MS`].
pub const WARMUP_CPU_MS: u32 = 1_000;

/// The prefix an instance evaluates at cold start: validated source plus the
/// globals declared at `prepare()` time, replayed into the fresh context.
#[derive(Clone, Copy)]
pub struct PrefixSpec<'a> {
    pub code: &'a str,
    pub filename: &'a str,
    /// The full `prepare()`-time global defs — value globals installed before
    /// the prefix evaluates, bridge callables as throwing placeholders.
    pub globals: &'a [HostGlobalDef],
    /// A V8 code cache made from exactly `code`, consumed at compile.
    pub code_cache: Option<&'a [u8]>,
    /// Puts `env.db` into the context.
    pub database: Option<&'a Arc<dyn Database>>,
}

/// Build a fresh isolate + context, run the boot fixups, and
/// evaluate the prefix — all under the fixed warm-up budget. This is the
/// cold-start half of a warm instance; its `WarmBody` turns are the
/// per-call half. A guard fired during warm-up reports `ERR_WARMUP_LIMIT` (the
/// caller's limits are not armed, so neither timeout code would be honest);
/// blowing the heap cap keeps `ERR_MEMORY_LIMIT`.
pub fn create_instance_core(
    prefix: PrefixSpec<'_>,
    imports: &[ImportBinding],
    hard_memory_mb: u32,
    oom: OomRunLabel,
    brand_key: Option<String>,
) -> Result<InstanceCore, FailureOutput> {
    init_platform();
    let start = std::time::Instant::now();

    let mut run_table = RunTable::boxed();
    run_table.database = prefix.database.cloned();
    *run_table.copies.get_mut() = prefix.database.map(|database| database.copies());
    let reason = Arc::new(ReasonCell::new());
    let oom = OomRecord::new(oom);
    let near_heap = NearHeapData::new(&reason, hard_memory_mb);
    let (mut isolate, alloc_state) = new_capped_isolate(hard_memory_mb, &reason, &oom, &near_heap);
    if let Some(key) = brand_key {
        crate::webcodec::set_brand_key(&mut isolate, key);
    }

    let handle = isolate.thread_safe_handle();
    let warmup_budget = Arc::new(CpuBudget::new());
    // The instance's watchdog registration, reused by every later call.
    // Warm-up runs under the fixed warm-up target.
    let guard = InstanceGuard::new(handle.clone(), Arc::clone(&reason), &alloc_state);
    guard.set(GuardTarget {
        budget: Arc::clone(&warmup_budget),
        cpu_cap_ms: WARMUP_CPU_MS,
        wall_deadline: Some(start + Duration::from_millis(WARMUP_WALL_MS as u64)),
    });

    let table_ptr: *const RunTable = &*run_table;
    let setup = (|| -> Result<(v8::Global<v8::Context>, v8::Global<v8::Module>), RunError> {
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        // No run entry exists during prefix evaluation: a setup-time
        // waitUntil or setTimeout throws, and warm-up console output lands
        // in setup_logs.
        crate::snapshot::boot_context(scope, table_ptr).map_err(RunError::Internal)?;
        // Enter the CPU meter for compile + evaluate only — isolate boot
        // is ours, the prefix's code is what the budget polices.
        warmup_budget.enter();
        let prefix_module = {
            v8::tc_scope!(let tc, scope);
            evaluate_prefix_module(tc, prefix, imports)?
        };
        warmup_budget.leave();
        Ok((v8::Global::new(scope, context), prefix_module))
    })();
    warmup_budget.leave();
    // Clearing the target serializes with any in-flight fire under the
    // target lock: after this line, a fire that won the race has already
    // set the reason cell, so the verdict below observes it — no join.
    guard.clear();
    // A prefix that ends evaluation over the line fails like a callback blow-out.
    if reason.get().is_none() && heap_check(&mut isolate, &reason).is_some_and(|(_, over)| over) {
        reason.set(TerminationReason::Memory);
    }

    match setup {
        // A guard that fired *after* evaluation completed still taints: the
        // pending terminate may have landed anywhere. Fired guard ⇒ discard,
        // no exceptions to the doctrine.
        Ok(_) if reason.get().is_some() => Err(failure(
            warmup_error(&reason, RunError::WarmupLimit),
            &run_table.setup_logs.borrow(),
            start,
        )),
        Ok((context, prefix_module)) => {
            handle.cancel_terminate_execution();
            Ok(InstanceCore {
                context,
                prefix_module,
                isolate,
                run_table: CoreTable(run_table),
                reason,
                alloc_state,
                near_heap,
                stub_slots: CoreStubs(StubSlots::new()),
                guard,
                warmup_logs_pending: true,
                last_culprit_run_id: 0,
                oom,
            })
        }
        Err(error) => Err(failure(
            warmup_error(&reason, error),
            &run_table.setup_logs.borrow(),
            start,
        )),
    }
}

/// Runs `read` in the context of an isolate that lives only for it: for a value
/// of the host, with no customer code. Works on any thread that may run V8.
pub(super) fn with_short_isolate(
    hard_memory_mb: u32,
    brand_key: &str,
    read: impl FnOnce(&mut v8::PinScope) -> Result<(), RunError>,
) -> Result<(), RunError> {
    init_platform();
    let run_table = RunTable::boxed();
    let reason = Arc::new(ReasonCell::new());
    let oom = OomRecord::new(OomRunLabel {
        prefix_id: None,
        run: crate::v8::OomRun::None,
    });
    let near_heap = NearHeapData::new(&reason, hard_memory_mb);
    let (mut isolate, _alloc_state) = new_capped_isolate(hard_memory_mb, &reason, &oom, &near_heap);
    crate::webcodec::set_brand_key(&mut isolate, brand_key.to_string());
    let done = {
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        crate::snapshot::boot_context(scope, &*run_table)
            .map_err(RunError::Internal)
            .and_then(|()| read(scope))
    };
    done.map_err(|e| warmup_error(&reason, e))
}

/// Seconds an instance must be idle before it settles its heap once (one GC,
/// then a fresh reading for the registry) and parks indefinitely. `0` = off,
/// which is the shipped default: V8 returns a dropped instance's pages on its
/// own, so the settle only pays off where warmth must stay resident in a
/// container tight enough to feel the garbage. `--idle-settle-secs` turns it
/// on.
#[cfg(not(test))]
const IDLE_SETTLE_DEFAULT_SECS: u64 = 0;
/// The suite exercises the feature, shortened — 30 s of sleeping per test is
/// not worth it.
#[cfg(test)]
const IDLE_SETTLE_DEFAULT_SECS: u64 = 1;

/// Set once by `Engine::start`; a lazy `init_platform` keeps the default.
static IDLE_SETTLE_SECS: OnceLock<u64> = OnceLock::new();

pub(crate) fn set_idle_settle_secs(secs: u64) {
    let _ = IDLE_SETTLE_SECS.set(secs);
}

/// How long an idle instance waits before settling, `None` when off.
pub(crate) fn idle_settle_after() -> Option<Duration> {
    match IDLE_SETTLE_SECS
        .get()
        .copied()
        .unwrap_or(IDLE_SETTLE_DEFAULT_SECS)
    {
        0 => None,
        secs => Some(Duration::from_secs(secs)),
    }
}

/// One statistics read: `used_heap_size` and the reported memory, objects
/// plus buffers (`used_heap_size + external_memory`).
#[derive(Clone, Copy, Debug)]
pub(super) struct MemoryReading {
    pub heap: u64,
    pub memory: u64,
    /// Taken right after a full collection.
    pub collected: bool,
}

pub(super) fn memory_reading(isolate: &mut v8::Isolate) -> MemoryReading {
    let stats = isolate.get_heap_statistics();
    let heap = stats.used_heap_size() as u64;
    MemoryReading {
        heap,
        memory: heap + stats.external_memory() as u64,
        collected: false,
    }
}

/// What is left up to the hard line, garbage counted as used unless `collect`;
/// `None`: uncapped. A collection can end the run.
pub(super) fn free_memory(isolate: &mut v8::Isolate, collect: bool) -> Option<u64> {
    let line = isolate.get_slot::<HeapLine>()?.0;
    if collect {
        isolate.memory_pressure_notification(v8::MemoryPressureLevel::Critical);
    }
    Some(line.saturating_sub(memory_reading(isolate).memory))
}

/// Sets a warm instance's soft line (`0`: none).
pub(super) fn set_soft_line(isolate: &mut v8::Isolate, soft_memory_mb: u32) {
    if soft_memory_mb > 0 {
        isolate.set_slot(SoftLine(u64::from(soft_memory_mb) << 20));
    }
}

/// The end-of-call reading and whether the call taints. Over the soft line
/// only by buffers, one collection first: V8 leaves dropped buffers counted.
/// Remove with our own V8 build (Cloudflare external-memory patch).
pub(super) fn finish_reading(
    isolate: &mut v8::Isolate,
    read: Option<MemoryReading>,
    tainted: bool,
) -> (MemoryReading, bool) {
    let read = read.unwrap_or_else(|| memory_reading(isolate));
    let soft = isolate.get_slot::<SoftLine>().map_or(u64::MAX, |s| s.0);
    if tainted || read.collected || read.memory <= soft || read.heap > soft {
        return (read, tainted);
    }
    isolate.memory_pressure_notification(v8::MemoryPressureLevel::Critical);
    // The collection can fire the near-heap callback: a terminate is pending.
    let fired = isolate
        .get_slot::<Arc<ReasonCell>>()
        .is_some_and(|r| r.get().is_some());
    (memory_reading(isolate), fired)
}

/// The reading after JS and whether its run fails (`None`: uncapped); the
/// line is checked against `memory`, objects plus buffers. Over it, or past
/// the external step, it collects once; capped, that reading decides.
pub(super) fn heap_check(
    isolate: &mut v8::Isolate,
    reason: &ReasonCell,
) -> Option<(MemoryReading, bool)> {
    let Some(line) = isolate.get_slot::<HeapLine>().map(|l| l.0) else {
        // Uncapped needs only the external total, a counter read.
        let ext = isolate.adjust_amount_of_external_allocated_memory(0) as u64;
        if isolate
            .get_slot::<Arc<BudgetAllocState>>()
            .is_some_and(|s| s.ext_due(ext))
        {
            // Remove with our own V8 build (Cloudflare external-memory patch).
            isolate.memory_pressure_notification(v8::MemoryPressureLevel::Critical);
        }
        return None;
    };
    let read = memory_reading(isolate);
    let ext_due = isolate
        .get_slot::<Arc<BudgetAllocState>>()
        .is_some_and(|s| s.ext_due(read.memory - read.heap));
    if read.memory <= line && !ext_due {
        return Some((read, false));
    }
    // Collecting promotes live young objects to the old generation; past 1.5
    // lines the callback's one raise (2 lines) might not hold them: V8 aborts.
    // Heap only: dropped buffers stay in `external_memory` until collected.
    if read.heap > line + line / 2 {
        return Some((read, true));
    }
    // One full collection, sometimes two (low-memory: two to seven).
    // Remove with our own V8 build (Cloudflare external-memory patch).
    isolate.memory_pressure_notification(v8::MemoryPressureLevel::Critical);
    let read = MemoryReading {
        collected: true,
        ..memory_reading(isolate)
    };
    Some((read, reason.get().is_some() || read.memory > line))
}

/// One full collection when an instance goes idle — V8's own memory reducer
/// never runs here: nothing pumps the platform loop.
pub(super) fn settle_heap(isolate: &mut v8::Isolate) {
    isolate.low_memory_notification();
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU32;

    use super::*;
    use crate::testval::TestValue as WireValue;
    use crate::types::HostGlobalDef;
    use crate::v8::testsupport::{
        bridge_resp_err_full, bridge_resp_ok, call_spec, get_default, host_import, run_code,
        test_io, value_of,
    };
    use crate::v8::{execute, run_call_on_core, CallOutcome, RunIo};

    // ── Memory limits ─────────────────────────────────────────────────────

    #[test]
    fn allocating_too_much_memory_via_heap_is_memory_limit() {
        // V8 heap objects (strings): covered by heap_limits + near-heap callback.
        let err = run_code(
            r#"
            const arrays = [];
            while (true) { arrays.push('x'.repeat(1_000_000)); }
            "#,
            "<test>",
            Limits {
                hard_memory_mb: 32,
                wall_time_ms: 10_000,
                cpu_time_ms: 10_000,
                ..Default::default()
            },
        )
        .map_err(|f| f.error)
        .unwrap_err();
        assert!(
            matches!(err, RunError::MemoryLimit),
            "expected MemoryLimit, got {err:?}"
        );
    }

    #[test]
    fn allocating_too_much_memory_via_typed_array_is_memory_limit() {
        // ArrayBuffer backing stores: covered by the custom BudgetAllocState.
        let err = run_code(
            r#"
            const arrays = [];
            while (true) { arrays.push(new Uint8Array(1024 * 1024)); }
            "#,
            "<test>",
            Limits {
                hard_memory_mb: 32,
                wall_time_ms: 10_000,
                cpu_time_ms: 10_000,
                ..Default::default()
            },
        )
        .map_err(|f| f.error)
        .unwrap_err();
        assert!(
            matches!(err, RunError::MemoryLimit),
            "expected MemoryLimit, got {err:?}"
        );
    }

    /// Doubles a 1 MB one-byte string to `MB` MB as a cons string, flattens
    /// it and keeps it alive.
    const FLATTEN: &str = "let s = 'x'.repeat(1024 * 1024);\n\
        while (s.length < MB * 1024 * 1024) s = s + s;\n\
        s.charCodeAt(s.length - 1);\n\
        globalThis.keep = s;";

    fn capped(mb: u32) -> Limits {
        Limits {
            hard_memory_mb: mb,
            wall_time_ms: 10_000,
            cpu_time_ms: 10_000,
            ..Default::default()
        }
    }

    fn call_on(core: &mut InstanceCore, name: &str) -> CallOutcome {
        run_call_on_core(
            core,
            &[],
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec(name, &[]),
        )
    }

    /// 64 MB at a 32 MB cap fails without collecting; the isolate drops over
    /// its limit, and the teardown callback must find its data alive.
    #[test]
    fn a_flatten_at_the_cap_survives_isolate_teardown() {
        let code = format!("{}\nexport default s.length", FLATTEN.replace("MB", "64"));
        let err = run_code(&code, "<test>", capped(32))
            .map(|_| ())
            .map_err(|f| f.error);
        assert!(matches!(err, Err(RunError::MemoryLimit)), "got {err:?}");

        // The warm-up error path drops the isolate the same way; over the
        // line, the memory verdict wins over the prefix's own throw.
        init_platform();
        let code = format!("{}\nthrow new Error('boom')", FLATTEN.replace("MB", "64"));
        let prefix = PrefixSpec {
            code: &code,
            filename: "<prefix>",
            globals: &[],
            code_cache: None,
            database: None,
        };
        let err = create_instance_core(prefix, &[], 32, crate::v8::OomRunLabel::NONE, None)
            .map(|_| ())
            .map_err(|f| f.error);
        assert!(matches!(err, Err(RunError::MemoryLimit)), "got {err:?}");
    }

    /// The flatten's own call fails rather than a later GC aborting the
    /// process (64 MB at a 32 MB cap: no collection).
    #[test]
    fn a_flatten_past_the_cap_ends_its_own_call_not_the_process() {
        init_platform();
        let code = format!(
            "export function flatten() {{ {} return s.length }}",
            FLATTEN.replace("MB", "64")
        );
        let prefix = PrefixSpec {
            code: &code,
            filename: "<prefix>",
            globals: &[],
            code_cache: None,
            database: None,
        };
        let mut core = create_instance_core(prefix, &[], 32, crate::v8::OomRunLabel::NONE, None)
            .expect("prefix warms up");
        let flatten = call_on(&mut core, "flatten");
        assert!(flatten.tainted);
        let err = flatten.result.map(|_| ()).map_err(|f| f.error);
        assert!(matches!(err, Err(RunError::MemoryLimit)), "got {err:?}");
        drop(core);

        let after = run_code("export default 1 + 1", "<test>", Limits::default());
        assert!(after.is_ok(), "the process keeps serving");
    }

    /// The check runs at the end of every turn (64 MB at 32 MB: no collection).
    #[test]
    fn a_later_turn_over_the_cap_fails_the_run() {
        init_platform();
        let code = format!(
            "export async function late() {{\n\
                 await new Promise((r) => setTimeout(r, 1));\n{}\nreturn s.length\n}}",
            FLATTEN.replace("MB", "64")
        );
        let prefix = PrefixSpec {
            code: &code,
            filename: "<prefix>",
            globals: &[],
            code_cache: None,
            database: None,
        };
        let mut core = create_instance_core(prefix, &[], 32, crate::v8::OomRunLabel::NONE, None)
            .expect("prefix warms up");
        let out = call_on(&mut core, "late");
        assert!(out.tainted);
        let err = out.result.map(|_| ()).map_err(|f| f.error);
        assert!(matches!(err, Err(RunError::MemoryLimit)), "got {err:?}");
    }

    /// 40 MB live at a 32 MB cap: the collection fires the callback, the run
    /// fails, and the process lives.
    #[test]
    fn live_data_over_the_cap_fails_after_the_collection() {
        init_platform();
        let prefix = PrefixSpec {
            code: "export function grow() {\n\
                       let s = 'x'.repeat(5 * 1024 * 1024)\n\
                       while (s.length < 40 * 1024 * 1024) s = s + s\n\
                       s.charCodeAt(s.length - 1)\n\
                       globalThis.keep = s\n\
                       return s.length\n\
                   }",
            filename: "<prefix>",
            globals: &[],
            code_cache: None,
            database: None,
        };
        let mut core = create_instance_core(prefix, &[], 32, crate::v8::OomRunLabel::NONE, None)
            .expect("prefix warms up");
        let out = call_on(&mut core, "grow");
        assert!(out.tainted);
        let err = out.result.map(|_| ()).map_err(|f| f.error);
        assert!(matches!(err, Err(RunError::MemoryLimit)), "got {err:?}");
        drop(core);

        let after = run_code("export default 1 + 1", "<test>", Limits::default());
        assert!(after.is_ok(), "the process keeps serving");
    }

    /// About 98 MB dropped plus a 48 MB string end over a 128 MB line; the
    /// check's collection clears them, so garbage does not fail a run.
    #[test]
    fn garbage_over_the_cap_is_collected_not_failed() {
        init_platform();
        let prefix = PrefixSpec {
            code: "export const ready = true",
            filename: "<prefix>",
            globals: &[],
            code_cache: None,
            database: None,
        };
        let mut core = create_instance_core(prefix, &[], 128, crate::v8::OomRunLabel::NONE, None)
            .expect("prefix warms up");
        {
            v8::scope!(let scope, &mut core.isolate);
            let context = v8::Local::new(scope, &core.context);
            let scope = &mut v8::ContextScope::new(scope, context);
            let src = "let junk = []\n\
                for (let i = 0; i < 1250; i++) junk.push(new Array(10000).fill(i))\n\
                junk = null\n\
                let t = 'y'.repeat(3 * 1024 * 1024)\n\
                while (t.length < 48 * 1024 * 1024) t = t + t\n\
                t.charCodeAt(t.length - 1)";
            let src = v8::String::new(scope, src).unwrap();
            v8::Script::compile(scope, src, None)
                .unwrap()
                .run(scope)
                .unwrap();
        }
        let line = 128 << 20;
        let before = memory_reading(&mut core.isolate).memory;
        assert!(before > line, "the setup must end over the line: {before}");
        let (after, over) = heap_check(&mut core.isolate, &core.reason).unwrap();
        assert!(
            !over && after.memory <= line,
            "{before} -> {}",
            after.memory
        );
        assert!(core.reason.get().is_none());
    }

    /// A run with waitUntil work is checked before its early Result leaves
    /// (64 MB at a 32 MB cap: no collection).
    #[test]
    fn a_run_over_the_cap_fails_before_its_early_result() {
        let code = format!(
            "waitUntil(new Promise(() => {{}}))\n{}\nexport default s.length",
            FLATTEN.replace("MB", "64")
        );
        let limits = Limits {
            grace_ms: 1_000,
            ..capped(32)
        };
        let err = run_code(&code, "<test>", limits)
            .map(|_| ())
            .map_err(|f| f.error);
        assert!(matches!(err, Err(RunError::MemoryLimit)), "got {err:?}");
    }

    // ── One limit: objects plus buffers ───────────────────────────────────

    /// 40 MB of flat string, held.
    const OBJECTS_40: &str = "let s = 'x'.repeat(5 * 1024 * 1024)\n\
        while (s.length < 40 * 1024 * 1024) s = s + s\n\
        s.charCodeAt(s.length - 1)\n\
        globalThis.objects = s\n";
    /// 40 MB of ArrayBuffer, held.
    const BUFFER_40: &str = "globalThis.buffer = new Uint8Array(40 << 20)\n";

    fn one_off(code: &str, limits: Limits) -> Result<(), RunError> {
        let code = format!("{code}export default 1");
        run_code(&code, "<test>", limits)
            .map(|_| ())
            .map_err(|f| f.error)
    }

    #[test]
    fn a_one_off_holding_objects_plus_buffers_over_the_cap_fails() {
        assert!(one_off(OBJECTS_40, capped(64)).is_ok(), "objects alone fit");
        assert!(one_off(BUFFER_40, capped(64)).is_ok(), "buffers alone fit");
        let both = one_off(&format!("{OBJECTS_40}{BUFFER_40}"), capped(64));
        assert!(matches!(both, Err(RunError::MemoryLimit)), "got {both:?}");
    }

    /// 64 MB warm prefix: hard line 87. 40 MB of objects plus 56 MB of
    /// buffers is over it in total, under it each.
    #[test]
    fn a_warm_call_holding_objects_plus_buffers_over_the_hard_line_fails() {
        init_platform();
        let code = format!(
            "export function hold() {{\n{OBJECTS_40}\
             globalThis.buffer = new Uint8Array(56 << 20)\nreturn 1 }}"
        );
        let prefix = PrefixSpec {
            code: &code,
            filename: "<prefix>",
            globals: &[],
            code_cache: None,
            database: None,
        };
        let mut core = create_instance_core(prefix, &[], 87, crate::v8::OomRunLabel::NONE, None)
            .expect("prefix warms up");
        let out = call_on(&mut core, "hold");
        assert!(out.tainted);
        let err = out.result.map(|_| ()).map_err(|f| f.error);
        assert!(matches!(err, Err(RunError::MemoryLimit)), "got {err:?}");
    }

    /// Dropped buffers count in `external_memory` until collected: a turn
    /// ending far over the line in total, with a small heap, collects first.
    #[test]
    fn dropped_buffers_over_the_cap_are_collected_not_failed() {
        init_platform();
        let prefix = PrefixSpec {
            code: "export const ready = true",
            filename: "<prefix>",
            globals: &[],
            code_cache: None,
            database: None,
        };
        let mut core = create_instance_core(prefix, &[], 64, crate::v8::OomRunLabel::NONE, None)
            .expect("prefix warms up");
        {
            v8::scope!(let scope, &mut core.isolate);
            let context = v8::Local::new(scope, &core.context);
            let scope = &mut v8::ContextScope::new(scope, context);
            let src = "let bufs = [new Uint8Array(30 << 20), new Uint8Array(30 << 20)]\n\
                let g = 'y'.repeat(3 * 1024 * 1024)\n\
                while (g.length < 48 * 1024 * 1024) g = g + g\n\
                g.charCodeAt(g.length - 1)\n\
                bufs = null\n\
                g = null";
            let src = v8::String::new(scope, src).unwrap();
            v8::Script::compile(scope, src, None)
                .unwrap()
                .run(scope)
                .unwrap();
        }
        let line = 64 << 20;
        let before = memory_reading(&mut core.isolate);
        assert!(
            before.memory > line && before.heap <= line + line / 2,
            "the setup must end over the line, its heap under the shortcut: {before:?}"
        );
        let (after, over) = heap_check(&mut core.isolate, &core.reason).unwrap();
        assert!(!over && after.memory <= line, "{before:?} -> {after:?}");
        assert!(core.reason.get().is_none());
    }

    /// A resized buffer counts at its new size: 40 MB of objects plus 20 MB
    /// fits 64, plus 40 MB does not.
    #[test]
    fn a_resizable_buffer_grown_past_the_cap_fails() {
        let grown = |mb: u32| {
            format!(
                "{OBJECTS_40}globalThis.grown = \
                 new ArrayBuffer(1 << 20, {{ maxByteLength: 64 << 20 }})\n\
                 grown.resize({mb} << 20)\n"
            )
        };
        assert!(one_off(&grown(20), capped(64)).is_ok(), "20 + 40 fits");
        let err = one_off(&grown(40), capped(64));
        assert!(matches!(err, Err(RunError::MemoryLimit)), "got {err:?}");
    }

    #[test]
    fn an_uncapped_run_holding_large_buffers_passes() {
        let code = "globalThis.big = [new Uint8Array(64 << 20), new Uint8Array(64 << 20)]\n";
        assert!(one_off(code, capped(0)).is_ok());
    }

    // ── Buffer holes ──────────────────────────────────────────────────────

    fn buffer_core(code: &str, hard_memory_mb: u32) -> InstanceCore {
        init_platform();
        let prefix = PrefixSpec {
            code,
            filename: "<prefix>",
            globals: &[],
            code_cache: None,
            database: None,
        };
        create_instance_core(
            prefix,
            &[],
            hard_memory_mb,
            crate::v8::OomRunLabel::NONE,
            None,
        )
        .expect("prefix warms up")
    }

    fn call_fails_for_memory(out: CallOutcome) {
        assert!(out.tainted);
        let err = out.result.map(|_| ()).map_err(|f| f.error);
        assert!(matches!(err, Err(RunError::MemoryLimit)), "got {err:?}");
    }

    /// V8 CHECKs on a 32 GiB external change, which would abort the process;
    /// above the cap is a catchable RangeError instead, capped (hard line) and
    /// uncapped (32 GiB - 1).
    #[test]
    fn a_40_gib_buffer_is_a_range_error_not_a_crash() {
        let code = "let r = 'none'\n\
                    try { globalThis.b = new ArrayBuffer(40 * 1024 ** 3); r = 'ok' }\n\
                    catch (e) { r = e.name }\n\
                    export default r";
        for mb in [128, 0] {
            let out = run_code(code, "<test>", capped(mb)).expect("runs");
            assert_eq!(
                get_default(&out).as_deref(),
                Some("RangeError"),
                "memoryMb {mb}"
            );
        }
        let after = run_code("export default 1 + 1", "<test>", Limits::default());
        assert!(after.is_ok(), "the process keeps serving");
    }

    /// Above the cap, a length, `maxByteLength` or `transfer()` length throws
    /// before anything is reserved; the run goes on. Measured before the cap:
    /// the resizable buffer and `transfer()` got the memory and wrote it.
    #[test]
    fn a_buffer_above_the_cap_is_a_catchable_range_error() {
        let code = "const t = (f) => { try { f(); return 'ok' } catch (e) { return e.name } }\n\
            export default [\n\
              t(() => new ArrayBuffer(1 << 30)),\n\
              t(() => new Uint8Array(new ArrayBuffer(1 << 30, { maxByteLength: 1 << 30 })).fill(1)),\n\
              t(() => new Uint8Array(new ArrayBuffer(0, { maxByteLength: 1 << 30 })).fill(1)),\n\
              t(() => new Uint8Array(new ArrayBuffer(0, { maxByteLength: 1 << 20 }).transfer(1 << 30)).fill(1)),\n\
              t(() => new ArrayBuffer(8).transfer(1 << 30)),\n\
              t(() => new Uint8Array(new ArrayBuffer(8, { maxByteLength: 1 << 20 })).fill(1)),\n\
            ].join()";
        for mb in [32, 128] {
            let before = crate::rss::process_rss_bytes().unwrap_or(0);
            let out = run_code(code, "<test>", capped(mb));
            let grew = crate::rss::process_rss_bytes()
                .unwrap_or(0)
                .saturating_sub(before);
            let out = out.map_err(|f| f.error).expect("runs");
            assert_eq!(
                get_default(&out).as_deref(),
                Some("RangeError,RangeError,RangeError,RangeError,RangeError,ok"),
                "memoryMb {mb}"
            );
            assert!(grew < 512 << 20, "memoryMb {mb}: RSS grew by {grew} bytes");
        }
    }

    /// Growth bypasses the allocator; the check while a step runs stops it.
    #[test]
    fn a_resizable_buffer_grown_in_one_step_is_stopped() {
        let mut core = buffer_core(
            "export function grow() {\n\
                 globalThis.keep = new Uint8Array(100 << 20)\n\
                 let ab = new ArrayBuffer(1 << 20, { maxByteLength: 150 << 20 })\n\
                 ab.resize(150 << 20)\n\
                 const u = new Uint8Array(ab)\n\
                 for (let i = 0; i < u.length; i++) u[i] = 1\n\
                 ab = null\n\
                 return u.length\n\
             }",
            160,
        );
        call_fails_for_memory(call_on(&mut core, "grow"));
    }

    /// The write after a resize never runs: the run ends inside `resize`.
    /// Proof: the log line right before the write is missing.
    #[test]
    fn a_write_after_a_big_resize_is_never_reached() {
        for write in [
            "u.fill(1)",
            "u.copyWithin(1, 0)",
            "u.set(u.subarray(0, u.length / 2), u.length / 2)",
        ] {
            let code = format!(
                "console.log('start')\n\
                 globalThis.keep = new Uint8Array(100 << 20)\n\
                 const ab = new ArrayBuffer(0, {{ maxByteLength: 128 << 20 }})\n\
                 ab.resize(128 << 20)\n\
                 const u = new Uint8Array(ab)\n\
                 console.log('write')\n{write}\n\
                 export default 1"
            );
            let fail = run_code(&code, "<test>", capped(128)).expect_err("fails");
            assert!(
                matches!(fail.error, RunError::MemoryLimit),
                "{write}: got {:?}",
                fail.error
            );
            assert_eq!(fail.stdout, ["start"], "{write}");
        }
    }

    /// Pins the wrapper's name, length, source text, attributes, results and
    /// error texts; bad receivers read `[object Number]` and `#<Object>`.
    #[test]
    fn resize_behaves_like_the_original() {
        let code = "const r = ArrayBuffer.prototype.resize\n\
            const d = Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'resize')\n\
            const err = (f) => { try { f(); return 'none' } catch (e) { return e.constructor.name + ': ' + e.message } }\n\
            const ab = new ArrayBuffer(8, { maxByteLength: 16 })\n\
            ab.resize(12)\n\
            const grown = ab.byteLength\n\
            ab.resize()\n\
            const detached = new ArrayBuffer(8, { maxByteLength: 16 }); detached.transfer()\n\
            export default JSON.stringify([\n\
              r.name, r.length, String(r), d.writable, d.enumerable, d.configurable,\n\
              Object.hasOwn(r, 'prototype'), grown, ab.byteLength,\n\
              err(() => new r()), err(() => r.call(42, 1)), err(() => r.call(undefined, 1)),\n\
              err(() => new ArrayBuffer(8).resize(4)),\n\
              err(() => ab.resize(17)), err(() => detached.resize(1)), err(() => ab.resize(-1)),\n\
            ])";
        let expected = r#"["resize",1,"function resize() { [native code] }",true,false,true,false,12,0,"TypeError: r is not a constructor","TypeError: Method ArrayBuffer.prototype.resize called on incompatible receiver [object Number]","TypeError: Method ArrayBuffer.prototype.resize called on incompatible receiver #<Object>","TypeError: Method ArrayBuffer.prototype.resize called on incompatible receiver #<ArrayBuffer>","RangeError: ArrayBuffer.prototype.resize: Invalid length parameter","TypeError: Cannot perform ArrayBuffer.prototype.resize on a detached ArrayBuffer","RangeError: ArrayBuffer.prototype.resize: Invalid length parameter"]"#;
        for mb in [128, 0] {
            let out = run_code(code, "<test>", capped(mb)).expect("runs");
            assert_eq!(
                get_default(&out).as_deref(),
                Some(expected),
                "memoryMb {mb}"
            );
        }
    }

    /// V8's 32 GiB check is on: a 40 GiB `maxByteLength` is above the cap, so
    /// no resize reaches the check, capped and uncapped.
    #[test]
    fn a_40_gib_resizable_buffer_is_a_range_error_not_a_crash() {
        let code = "let r = 'none'\n\
                    try {\n\
                      globalThis.b = new ArrayBuffer(0, { maxByteLength: 40 * 1024 ** 3 })\n\
                      b.resize(40 * 1024 ** 3); r = 'ok'\n\
                    } catch (e) { r = e.name }\n\
                    export default r";
        for mb in [128, 0] {
            let out = run_code(code, "<test>", capped(mb)).expect("runs");
            assert_eq!(
                get_default(&out).as_deref(),
                Some("RangeError"),
                "memoryMb {mb}"
            );
        }
    }

    /// The guest cannot catch its way past a refused buffer.
    #[test]
    fn catching_the_refusal_in_a_loop_still_fails_for_memory() {
        let code = "globalThis.keep = new Uint8Array(20 << 20)\n\
                    for (;;) { try { new ArrayBuffer(20 << 20) } catch {} }\n";
        let limits = Limits {
            cpu_time_ms: 5_000,
            ..capped(32)
        };
        let err = one_off(code, limits);
        assert!(matches!(err, Err(RunError::MemoryLimit)), "got {err:?}");
    }

    /// Requests that each fit, held: the one that does not fit fails the run.
    #[test]
    fn many_buffers_just_under_the_cap_fail_at_the_cap() {
        let code = "const kept = []\n\
                    for (;;) kept.push(new Uint8Array((32 << 20) - 1))\n";
        let err = one_off(code, capped(64));
        assert!(matches!(err, Err(RunError::MemoryLimit)), "got {err:?}");
        let code = "const kept = []\n\
                    for (;;) { try { kept.push(new Uint8Array(4 << 20)) } catch {} }\n";
        let err = one_off(code, capped(64));
        assert!(matches!(err, Err(RunError::MemoryLimit)), "got {err:?}");
    }

    /// Small steps, each written, are stopped while the step runs.
    #[test]
    fn a_resizable_buffer_grown_in_steps_is_stopped() {
        let code = "const ab = new ArrayBuffer(0, { maxByteLength: 64 << 20 })\n\
                    for (let n = 1; ; n++) {\n\
                        ab.resize(n << 20)\n\
                        new Uint8Array(ab, (n - 1) << 20).fill(1)\n\
                    }\n";
        let limits = Limits {
            cpu_time_ms: 10_000,
            ..capped(64)
        };
        let err = one_off(code, limits);
        assert!(matches!(err, Err(RunError::MemoryLimit)), "got {err:?}");
    }

    /// `value` sent on the three host-to-sandbox paths at memoryMb 32:
    /// (call argument, bridge return, data global), each as (error, tainted);
    /// only the call argument reports taint, the other two are always false.
    fn host_value_outcomes(value: &WireValue) -> [(Result<(), RunError>, bool); 3] {
        let mut core = buffer_core("export function f(u) { return 1 }", 32);
        let out = run_call_on_core(
            &mut core,
            &[],
            capped(32),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("f", std::slice::from_ref(value)),
        );
        let arg = (out.result.map(|_| ()).map_err(|f| f.error), out.tainted);
        let sent = value.clone();
        let (result, responder) = crate::v8::testsupport::run_with_bridge(
            "export default (await host(), 1)",
            "host",
            capped(32),
            move |h| h.send(bridge_resp_ok(0, &sent)),
        );
        responder.join().unwrap();
        let bridge = (result.map(|_| ()).map_err(|f| f.error), false);
        let global = HostGlobalDef::Data {
            name: "data".to_string(),
            blob: crate::testval::to_blob(value),
            enumerable: false,
        };
        let result = execute(
            "export default typeof data",
            None,
            capped(32),
            &[global],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        let data = (result.map(|_| ()).map_err(|f| f.error), false);
        [arg, bridge, data]
    }

    /// A host buffer above the cap fails the run for memory, as before the
    /// cap; the call is tainted. Other bad blobs stay `Internal`.
    #[test]
    fn a_host_buffer_over_the_cap_is_a_memory_limit() {
        let outcomes = host_value_outcomes(&WireValue::Bytes(vec![1; 40 << 20]));
        for (path, (err, _)) in ["argument", "bridge", "data global"].iter().zip(&outcomes) {
            assert!(
                matches!(err, Err(RunError::MemoryLimit)),
                "{path}: got {err:?}"
            );
        }
        assert!(outcomes[0].1, "the call is tainted");
        // Cut inside the buffer's bytes, a blob this size is still Internal.
        let mut blob = crate::testval::to_blob(&WireValue::Bytes(vec![1; 40 << 20]));
        blob.truncate(blob.len() - (1 << 20));
        let global = HostGlobalDef::Data {
            name: "data".to_string(),
            blob,
            enumerable: false,
        };
        let err = execute(
            "export default typeof data",
            None,
            capped(32),
            &[global],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .map(|_| ())
        .map_err(|f| f.error);
        assert!(
            matches!(err, Err(RunError::Internal(_))),
            "corrupt: got {err:?}"
        );
    }

    /// The host-value paths that skip web types: bridge error fields and host
    /// module data leaves.
    #[test]
    fn a_host_buffer_over_the_cap_in_fields_or_a_module_is_a_memory_limit() {
        let big = WireValue::Object(vec![("b".to_string(), WireValue::Bytes(vec![1; 40 << 20]))]);
        let big_fields = big.clone();
        let (result, responder) = crate::v8::testsupport::run_with_bridge(
            "try { await host() } catch {}\nexport default 1",
            "host",
            capped(32),
            move |h| h.send(bridge_resp_err_full(0, "Error", "no", Some(&big_fields))),
        );
        responder.join().unwrap();
        let err = result.map(|_| ()).map_err(|f| f.error);
        assert!(
            matches!(err, Err(RunError::MemoryLimit)),
            "fields: got {err:?}"
        );

        let leaf = crate::types::HostModuleNode::Data(crate::testval::to_blob(&big));
        let imports = [host_import("conf:big", vec![("b", leaf)])];
        let code = "import { b } from 'conf:big'\nexport default 1";
        let err = execute(
            code,
            None,
            capped(32),
            &[],
            &imports,
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .map(|_| ())
        .map_err(|f| f.error);
        assert!(
            matches!(err, Err(RunError::MemoryLimit)),
            "one-off module: got {err:?}"
        );
        init_platform();
        let prefix = PrefixSpec {
            code,
            filename: "<prefix>",
            globals: &[],
            code_cache: None,
            database: None,
        };
        let err = create_instance_core(prefix, &imports, 32, crate::v8::OomRunLabel::NONE, None)
            .map(|_| ())
            .map_err(|f| f.error);
        assert!(
            matches!(err, Err(RunError::MemoryLimit)),
            "prefix module: got {err:?}"
        );
    }

    /// Guest JS that rehydration runs (here `Object.defineProperty`, patched
    /// by an earlier call) must see the normal cap, not the lifted one.
    #[test]
    fn rehydrating_a_host_value_runs_with_the_cap_in_force() {
        let mut core = buffer_core(
            "let r = 'not run'\n\
             export function patch() {\n\
                 const orig = Object.defineProperty\n\
                 Object.defineProperty = function (...a) {\n\
                     if (r === 'not run') {\n\
                         try { new ArrayBuffer(0, { maxByteLength: 1 << 30 }); r = 'ok' }\n\
                         catch (e) { r = e.name }\n\
                     }\n\
                     return orig.apply(this, a)\n\
                 }\n\
                 return 1\n\
             }\n\
             export function probe(res) { return [r, res instanceof Response] }",
            32,
        );
        let key =
            crate::webcodec::brand_key_for_token(&[0xab; crate::webcodec::DESCRIPTOR_TOKEN_LEN]);
        crate::webcodec::set_brand_key(&mut core.isolate, key.clone());
        assert!(!call_on(&mut core, "patch").tainted);
        let streamed = WireValue::Object(vec![
            (key, WireValue::Number(crate::webcodec::TAG_RESPONSE as f64)),
            ("status".to_string(), WireValue::Number(200.0)),
            ("statusText".to_string(), WireValue::String(String::new())),
            ("headers".to_string(), WireValue::Array(Vec::new())),
            ("body".to_string(), WireValue::Null),
            ("bodyStream".to_string(), WireValue::Number(1.0)),
        ]);
        let out = run_call_on_core(
            &mut core,
            &[],
            capped(32),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("probe", &[streamed]),
        );
        let exports = out.result.map_err(|f| f.error).expect("probe runs").exports;
        assert_eq!(
            crate::testval::from_blob(&exports),
            WireValue::Array(vec![
                WireValue::String("RangeError".to_string()),
                WireValue::Bool(true)
            ])
        );
    }

    /// After a host value was read, fitting or refused, the cap is back.
    #[test]
    fn the_cap_is_back_after_a_host_value_was_read() {
        let mut core = buffer_core(
            "export function f(u) { return 1 }\n\
             export function big() {\n\
                 try { new Uint8Array(64 << 20); return 'ok' } catch (e) { return e.name }\n\
             }",
            32,
        );
        for bytes in [1 << 20, 40 << 20] {
            run_call_on_core(
                &mut core,
                &[],
                capped(32),
                &[],
                &[],
                RunIo::None,
                Arc::new(AtomicU32::new(0)),
                &call_spec("f", &[WireValue::Bytes(vec![1; bytes])]),
            );
            let out = run_call_on_core(
                &mut core,
                &[],
                capped(32),
                &[],
                &[],
                RunIo::None,
                Arc::new(AtomicU32::new(0)),
                &call_spec("big", &[]),
            );
            let exports = out.result.map_err(|f| f.error).expect("big runs").exports;
            assert_eq!(
                crate::testval::from_blob(&exports),
                WireValue::String("RangeError".to_string()),
                "after a {bytes}-byte host value"
            );
        }
    }

    /// A buffer refused once, then taken after V8 collected, is not a memory
    /// failure: a later corrupt byte still reads as Internal.
    #[test]
    fn a_refusal_that_a_collect_cured_does_not_mark_a_later_failure() {
        let mut core = buffer_core(
            "export function garbage() { new Uint8Array(24 << 20).fill(1); return 1 }\n\
             export function f(...a) { return 1 }",
            32,
        );
        assert!(!call_on(&mut core, "garbage").tainted);
        let mut args_blob = crate::testval::to_blob(&WireValue::Array(vec![
            WireValue::Bytes(vec![1; 16 << 20]),
            WireValue::String("x".repeat(1000)),
        ]));
        args_blob.truncate(args_blob.len() - 500);
        let out = run_call_on_core(
            &mut core,
            &[],
            capped(32),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &crate::types::CallSpec {
                export_path: "f".to_string(),
                args_blob,
            },
        );
        let err = out.result.map(|_| ()).map_err(|f| f.error);
        assert!(matches!(err, Err(RunError::Internal(_))), "got {err:?}");
    }

    /// Dropped buffers do not pile up across warm calls, and the interrupt
    /// state settles.
    #[test]
    fn buffer_churn_across_warm_calls_does_not_leak() {
        let mut core = buffer_core(
            "export function churn() {\n\
                 for (let i = 0; i < 20; i++) new Uint8Array(8 << 20).fill(i)\n\
                 return 1\n\
             }\n\
             export function idle() { let x = 0; for (let i = 0; i < 1e5; i++) x += i; return x }",
            64,
        );
        for i in 0..100 {
            let out = call_on(&mut core, "churn");
            assert!(!out.tainted, "call {i} failed: {:?}", out.result.err());
            assert!(
                out.memory_bytes.unwrap() <= 64 << 20,
                "{}",
                out.memory_bytes.unwrap()
            );
        }
        core.isolate.low_memory_notification();
        let state = Arc::clone(&core.alloc_state);
        assert!(state.used.load(Ordering::Relaxed) <= 8 << 20);
        // A call without buffers lets any queued interrupt run.
        assert!(!call_on(&mut core, "idle").tainted);
        assert!(!state.pending.load(Ordering::SeqCst));
        assert_eq!(state.work.load(Ordering::SeqCst), 0);
    }

    /// Calls too short for the 10 ms poll: the turn-end check collects resized buffers.
    #[test]
    fn uncapped_warm_calls_dropping_resized_buffers_stay_bounded() {
        let mut core = buffer_core(
            "export function drop() {\n\
                 const b = new ArrayBuffer(0, { maxByteLength: 16 << 20 })\n\
                 b.resize(16 << 20)\n\
                 new Uint8Array(b)[0] = 1\n\
                 return 1\n\
             }",
            0,
        );
        for i in 0..50 {
            let out = call_on(&mut core, "drop");
            assert!(!out.tainted, "call {i} failed: {:?}", out.result.err());
            assert!(
                out.memory_bytes.unwrap() < 128 << 20,
                "call {i}: {}",
                out.memory_bytes.unwrap()
            );
        }
    }

    /// An interrupt queued when the isolate dies never runs; the watchdog's
    /// entries for a dropped instance go stale.
    #[test]
    fn teardown_with_a_pending_interrupt_and_a_ticking_watchdog() {
        for _ in 0..20 {
            let mut core = buffer_core(
                "export function spin() { const b = new Uint8Array(8 << 20); for (;;) b[0]++ }",
                64,
            );
            core.alloc_state.request(WORK_CHECK | WORK_COLLECT);
            let limits = Limits {
                cpu_time_ms: 30,
                ..capped(64)
            };
            let out = run_call_on_core(
                &mut core,
                &[],
                limits,
                &[],
                &[],
                RunIo::None,
                Arc::new(AtomicU32::new(0)),
                &call_spec("spin", &[]),
            );
            assert!(out.tainted);
            core.alloc_state.request(WORK_CHECK | WORK_COLLECT);
            drop(core);
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(run_code("export default 1", "<test>", Limits::default()).is_ok());
    }

    /// Without synchronous buffer sweeping, V8's retries after a refusal missed
    /// the frees: up to 28 of 40 failed on Linux under load.
    #[test]
    fn fresh_instances_churning_buffers_never_fail_on_garbage() {
        let failed = (0..40)
            .filter(|_| {
                let mut core = buffer_core(
                    "export function churn() {\n\
                         for (let i = 0; i < 10; i++) new Uint8Array(8 << 20).fill(i)\n\
                         return 1\n\
                     }",
                    48,
                );
                (0..10).any(|_| call_on(&mut core, "churn").tainted)
            })
            .count();
        assert_eq!(failed, 0, "instances failed on garbage");
    }

    #[test]
    fn many_isolates_churning_buffers_in_parallel() {
        init_platform();
        let threads: Vec<_> = (0..8)
            .map(|t| {
                std::thread::spawn(move || {
                    let code = "for (let i = 0; i < 40; i++) new Uint8Array(8 << 20).fill(i)\n";
                    let one = one_off(code, capped(if t % 2 == 0 { 64 } else { 0 }));
                    let mut core = buffer_core(
                        "export function churn() {\n\
                             for (let i = 0; i < 10; i++) new Uint8Array(8 << 20).fill(i)\n\
                             return 1\n\
                         }",
                        48,
                    );
                    let warm = (0..10).all(|_| !call_on(&mut core, "churn").tainted);
                    (one, warm)
                })
            })
            .collect();
        for t in threads {
            let (one, warm) = t.join().unwrap();
            assert!(one.is_ok(), "{one:?}");
            assert!(warm, "a warm instance failed on garbage");
        }
    }

    // ── Memory hard line: resizable growth and collections ────────────────

    /// Accepted gap: V8's 32 GiB check is on, so a host-sent resizable buffer
    /// grown by 40 GiB in one step aborts the process (here a child process).
    /// A control child grows it by 1 MB and exits normally. Skipped where the
    /// OS refuses to reserve 40 GiB (e.g. `ulimit -v`) or to commit it (the
    /// resize then throws its catchable `RangeError` before V8's check).
    /// To see the commit skip line by hand, run this test alone with
    /// `ISO4_TEST_40_GIB_CHILD=fake-commit-refused`.
    #[test]
    fn a_host_resizable_buffer_grown_by_40_gib_aborts_the_process() {
        use std::os::unix::process::ExitStatusExt;
        const CHILD: &str = "ISO4_TEST_40_GIB_CHILD";
        const GIB_40: usize = 40 << 30;
        if let Some(mode) = std::env::var_os(CHILD) {
            // Ask the OS directly first; a clamped maxByteLength below is a
            // failure, not a skip.
            // SAFETY: maps and unmaps fresh anonymous pages nothing else uses.
            let probe = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    GIB_40,
                    libc::PROT_NONE,
                    libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE,
                    -1,
                    0,
                )
            };
            if probe == libc::MAP_FAILED {
                println!("cannot reserve: {}", std::io::Error::last_os_error());
                return;
            }
            // SAFETY: `probe` is the mapping made just above.
            unsafe { libc::munmap(probe, GIB_40) };
            // V8 wire format: header, then '~' (resizable), length 0, then max.
            let blob = |mut max: usize| {
                let mut blob = vec![0xFF, 0x0F, b'~', 0];
                while max >= 0x80 {
                    blob.push(max as u8 | 0x80);
                    max >>= 7;
                }
                blob.push(max as u8);
                blob
            };
            let run = |max: usize, code: &str| {
                let global = HostGlobalDef::Data {
                    name: "data".to_string(),
                    blob: blob(max),
                    enumerable: false,
                };
                execute(
                    &format!(
                        "if (data.maxByteLength !== {max}) throw new Error('maxByteLength ' + data.maxByteLength)\n\
                         {code}\nexport default 1"
                    ),
                    None,
                    capped(128),
                    std::slice::from_ref(&global),
                    &[],
                    RunIo::None,
                    Arc::new(AtomicU32::new(0)),
                    None,
                )
                .map(|_| ())
                .map_err(|f| f.error)
            };
            if let Err(e) = run(GIB_40, "") {
                // V8 makes the buffer or fails, it never clamps: a failed read
                // while the same blob with a 1 MiB max works is V8 out of room.
                let refused =
                    matches!(&e, RunError::Internal(m) if m.contains("failed to materialise"));
                if refused && run(1 << 20, "").is_ok() {
                    println!("V8 cannot reserve: {e:?}");
                } else {
                    println!("no 40 GiB host buffer: {e:?}");
                }
                return;
            }
            println!("40 GiB reserved");
            let code = if mode == "control" {
                "data.resize(1 << 20)".to_string()
            } else if mode == "fake-commit-refused" {
                "throw new RangeError('ArrayBuffer.prototype.resize: Out of memory')".to_string()
            } else {
                format!("data.resize({GIB_40})")
            };
            println!("growing now");
            let out = run(GIB_40, &code);
            if let Err(RunError::RuntimeError(e)) = &out {
                if e.name == "RangeError" && e.message.contains("resize: Out of memory") {
                    println!("cannot commit: {out:?}");
                    return;
                }
            }
            println!("child survived: {out:?}");
            return;
        }
        let path = module_path!().split_once("::").expect("crate prefix").1;
        let name = format!("{path}::a_host_resizable_buffer_grown_by_40_gib_aborts_the_process");
        let child = |mode: &str| {
            let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([name.as_str(), "--exact", "--nocapture", "--test-threads=1"])
                .env(CHILD, mode)
                .output()
                .expect("child runs");
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            let report = format!(
                "{mode}: status {:?}\nstdout: {stdout}\nstderr: {stderr}",
                out.status
            );
            (out.status, stdout, stderr, report)
        };
        let (status, stdout, stderr, report) = child("grow");
        if status.success() && stdout.contains("cannot reserve: ") {
            eprintln!("SKIPPED: this environment cannot reserve 40 GiB of address space\n{report}");
            return;
        }
        if status.success() && stdout.contains("V8 cannot reserve: ") {
            eprintln!("SKIPPED: V8 cannot reserve 40 GiB for the buffer here\n{report}");
            return;
        }
        assert!(
            stdout.contains("40 GiB reserved"),
            "the child got no 40 GiB host buffer\n{report}"
        );
        if status.success() && stdout.contains("cannot commit: ") {
            eprintln!("SKIPPED: this environment cannot commit 40 GiB of memory\n{report}");
            return;
        }
        // V8's fatal error: SIGTRAP with `--hard-abort` (its default), else
        // SIGABRT. A Rust panic (exit 101) or a SIGKILL is not it.
        let v8_abort = matches!(status.signal(), Some(libc::SIGTRAP | libc::SIGABRT))
            || stderr.contains("Check failed");
        assert!(
            v8_abort && stdout.contains("growing now") && !stdout.contains("child survived"),
            "the 40 GiB growth did not abort in V8\n{report}"
        );
        let (status, stdout, _, report) = child("control");
        assert!(
            status.success() && stdout.contains("child survived: Ok(())"),
            "the control child did not exit normally\n{report}"
        );
    }

    unsafe extern "C" fn count_full_gcs(
        _isolate: v8::UnsafeRawIsolatePtr,
        _type: v8::GCType,
        _flags: v8::GCCallbackFlags,
        data: *mut c_void,
    ) {
        // SAFETY: `data` is the test's counter, removed before it goes.
        unsafe { &*(data as *const AtomicUsize) }.fetch_add(1, Ordering::Relaxed);
    }

    /// Over the hard line the check runs V8's memory-pressure call: one full
    /// collection, two when V8 sees enough free committed memory plus external
    /// memory (`CollectGarbageOnMemoryPressure`). Never more; the earlier
    /// `low_memory_notification` ran two to seven.
    #[test]
    fn the_hard_line_check_runs_one_or_two_full_collections() {
        let mut core = buffer_core("export const ready = true", 64);
        {
            v8::scope!(let scope, &mut core.isolate);
            let context = v8::Local::new(scope, &core.context);
            let scope = &mut v8::ContextScope::new(scope, context);
            let src = "let bufs = [new Uint8Array(30 << 20), new Uint8Array(30 << 20)]\n\
                bufs = null";
            let src = v8::String::new(scope, src).unwrap();
            v8::Script::compile(scope, src, None)
                .unwrap()
                .run(scope)
                .unwrap();
        }
        let line = 64 << 20;
        let before = memory_reading(&mut core.isolate);
        assert!(before.memory < line, "{before:?}");
        // Over the line by dropped buffers only, so the run goes on.
        core.isolate.set_slot(HeapLine(32 << 20));
        let count = AtomicUsize::new(0);
        let data = &count as *const AtomicUsize as *mut c_void;
        core.isolate.add_gc_epilogue_callback(
            count_full_gcs,
            data,
            v8::GCType::kGCTypeMarkSweepCompact,
        );
        let (after, over) = heap_check(&mut core.isolate, &core.reason).unwrap();
        core.isolate
            .remove_gc_epilogue_callback(count_full_gcs, data);
        assert!(!over && after.collected, "{before:?} -> {after:?}");
        let count = count.load(Ordering::Relaxed);
        assert!(
            (1..=2).contains(&count),
            "{count} full collections, {before:?} -> {after:?}"
        );
    }

    /// Objects count in the refusal: 40 MB held (seen by a full collection)
    /// plus a 30 MB buffer does not fit 64, though the buffer alone does.
    #[test]
    fn a_buffer_that_fits_only_without_the_objects_is_refused() {
        let mut core = buffer_core(
            &format!(
                "export function hold() {{\n{OBJECTS_40}return 1 }}\n\
                 export function take() {{\n\
                     console.log('before')\n\
                     globalThis.buffer = new Uint8Array(30 << 20)\n\
                     console.log('allocated')\n\
                     return 1\n\
                 }}"
            ),
            64,
        );
        assert!(!call_on(&mut core, "hold").tainted);
        core.isolate.low_memory_notification();
        let out = call_on(&mut core, "take");
        assert!(out.tainted);
        let fail = out.result.expect_err("refused");
        assert!(
            matches!(fail.error, RunError::MemoryLimit),
            "got {:?}",
            fail.error
        );
        assert_eq!(fail.stdout, ["before"], "the buffer was handed out");
    }

    /// 6 x 4 MB dropped at hard 32 (step 16): the allocator asks for a
    /// collection once 20 MB are counted, which frees the dropped ones.
    #[test]
    fn dropped_buffers_are_collected_after_one_step() {
        let mut core = buffer_core(
            "export function churn() {\n\
                 for (let i = 0; i < 6; i++) new Uint8Array(4 << 20).fill(i)\n\
                 let x = 0\n\
                 for (let i = 0; i < 1e5; i++) x += i\n\
                 return x\n\
             }",
            32,
        );
        assert!(!call_on(&mut core, "churn").tainted);
        let used = core.alloc_state.used.load(Ordering::Relaxed);
        assert!(used < 16 << 20, "{used} buffer bytes still counted");
    }

    /// A resizable buffer grown by 100 MB and dropped stays held: the resize's
    /// own check collected while it was live. The next step of growth frees it.
    #[test]
    fn a_resizable_growth_of_a_step_is_kept_until_the_next_step() {
        for mb in [160, 0] {
            let mut core = buffer_core(
                "function grow(mb) {\n\
                     const ab = new ArrayBuffer(0, { maxByteLength: mb << 20 })\n\
                     ab.resize(mb << 20)\n\
                     return ab.byteLength\n\
                 }\n\
                 export const grow100 = () => grow(100)\n\
                 export const grow70 = () => grow(70)\n\
                 export function idle() { let x = 0; for (let i = 0; i < 1e5; i++) x += i; return x }",
                mb,
            );
            let mut external_after = |name: &str| {
                assert!(!call_on(&mut core, name).tainted, "memoryMb {mb}");
                core.alloc_state.request(WORK_CHECK);
                assert!(!call_on(&mut core, "idle").tainted, "memoryMb {mb}");
                let read = memory_reading(&mut core.isolate);
                read.memory - read.heap
            };
            let held = external_after("grow100");
            assert!(held >= 100 << 20, "memoryMb {mb}: {held} held");
            // The 70 MB growth passes the step: the 100 MB go, the 70 MB stay.
            let after = external_after("grow70");
            assert!(
                (70 << 20..100 << 20).contains(&after),
                "memoryMb {mb}: {after}"
            );
        }
    }

    /// The external-growth rule of the check interrupt: growth under one step
    /// past the last full collection does not collect, growth over it does,
    /// and a collection that frees nothing does not trigger the next check.
    /// No JS runs: V8's own allocation-limit collections stay out of the count.
    #[test]
    fn the_external_growth_rule_collects_once_per_step() {
        let mut core = buffer_core("export const ready = true", 0);
        // Sets the rule's base (step 64 MB uncapped).
        core.isolate.low_memory_notification();
        let count = AtomicUsize::new(0);
        let data = &count as *const AtomicUsize as *mut c_void;
        core.isolate.add_gc_epilogue_callback(
            count_full_gcs,
            data,
            v8::GCType::kGCTypeMarkSweepCompact,
        );
        let state = Arc::as_ptr(&core.alloc_state) as *mut c_void;
        let check = |core: &mut InstanceCore| {
            core.alloc_state.work.fetch_or(WORK_CHECK, Ordering::SeqCst);
            // SAFETY: the isolate's own thread, its own allocator state.
            unsafe { memory_interrupt(core.isolate.as_raw_isolate_ptr(), state) };
            count.swap(0, Ordering::Relaxed)
        };
        let mut held = Vec::new();
        // A live host-made buffer of `mb`: V8's external total grows, the allocator's does not.
        let mut hold = |core: &mut InstanceCore, mb: usize| {
            v8::scope!(let scope, &mut core.isolate);
            let context = v8::Local::new(scope, &core.context);
            let scope = &mut v8::ContextScope::new(scope, context);
            let store = v8::ArrayBuffer::new_backing_store_from_vec(vec![1; mb << 20]);
            let buffer = v8::ArrayBuffer::with_backing_store(scope, &store.make_shared());
            held.push(v8::Global::new(scope, buffer));
        };
        hold(&mut core, 32);
        let under = check(&mut core);
        hold(&mut core, 48);
        let over = check(&mut core);
        // Both buffers are live: that collection freed nothing.
        let again = check(&mut core);
        drop(held);
        core.isolate
            .remove_gc_epilogue_callback(count_full_gcs, data);
        assert_eq!(under, 0, "32 MB is under the step");
        assert!(over > 0, "80 MB is over the step");
        assert_eq!(again, 0, "a collection that freed nothing triggered again");
    }

    /// The allocator state is not leaked or re-registered per call: its
    /// reference count and interrupt state settle over many warm calls.
    #[test]
    fn collect_rule_state_settles_over_many_warm_calls() {
        let mut core = buffer_core(
            "export function churn() {\n\
                 for (let i = 0; i < 10; i++) new Uint8Array(8 << 20).fill(i)\n\
                 return 1\n\
             }\n\
             export function idle() { let x = 0; for (let i = 0; i < 1e5; i++) x += i; return x }",
            48,
        );
        let refs = Arc::strong_count(&core.alloc_state);
        for i in 0..200 {
            assert!(!call_on(&mut core, "churn").tainted, "call {i}");
        }
        assert!(!call_on(&mut core, "idle").tainted);
        assert_eq!(Arc::strong_count(&core.alloc_state), refs);
        assert!(!core.alloc_state.pending.load(Ordering::SeqCst));
        assert_eq!(core.alloc_state.work.load(Ordering::SeqCst), 0);
    }

    /// Another thread requests collections and checks while instances churn,
    /// and on after they are dropped.
    #[test]
    fn teardown_while_collections_are_requested() {
        for _ in 0..20 {
            let mut core = buffer_core(
                "export function churn() {\n\
                     for (let i = 0; i < 10; i++) new Uint8Array(8 << 20).fill(i)\n\
                     return 1\n\
                 }",
                48,
            );
            let state = Arc::clone(&core.alloc_state);
            let stop = Arc::new(AtomicBool::new(false));
            let hammer = {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    let mut n = 0u64;
                    while !stop.load(Ordering::Relaxed) || n < 1000 {
                        state.request(WORK_COLLECT | WORK_CHECK);
                        n += 1;
                        std::thread::yield_now();
                    }
                })
            };
            for _ in 0..3 {
                assert!(!call_on(&mut core, "churn").tainted);
            }
            drop(core);
            stop.store(true, Ordering::Relaxed);
            hammer.join().unwrap();
        }
        assert!(run_code("export default 1", "<test>", Limits::default()).is_ok());
    }

    /// Each isolate's collect rules and object count are its own.
    #[test]
    fn many_isolates_refusing_on_objects_in_parallel() {
        init_platform();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    let mut core = buffer_core(
                        &format!(
                            "export function hold() {{\n{OBJECTS_40}return 1 }}\n\
                             export function take() {{ globalThis.b = new Uint8Array(30 << 20); return 1 }}\n\
                             export function churn() {{\n\
                                 for (let i = 0; i < 10; i++) new Uint8Array(8 << 20).fill(i)\n\
                                 return 1\n\
                             }}"
                        ),
                        64,
                    );
                    let churned = (0..10).all(|_| !call_on(&mut core, "churn").tainted);
                    assert!(!call_on(&mut core, "hold").tainted);
                    core.isolate.low_memory_notification();
                    let refused = call_on(&mut core, "take");
                    (churned, refused.result.err().map(|f| f.error))
                })
            })
            .collect();
        for t in threads {
            let (churned, refused) = t.join().unwrap();
            assert!(churned, "an instance failed on garbage");
            assert!(
                matches!(refused, Some(RunError::MemoryLimit)),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn the_near_heap_callback_raises_once_then_lets_teardown_through() {
        init_platform();
        const MIB: usize = 1024 * 1024;
        let reason = Arc::new(ReasonCell::new());
        let oom = OomRecord::new(crate::v8::OomRunLabel::NONE);
        let data = NearHeapData::new(&reason, 128);
        let raw = &*data as *const NearHeapData as *mut c_void;
        let (isolate, _alloc_state) = new_capped_isolate(128, &reason, &oom, &data);

        assert_eq!(near_heap_limit_cb(raw, 116 * MIB, 116 * MIB), 256 * MIB);
        assert!(matches!(reason.get(), Some(TerminationReason::Memory)));
        assert_eq!(near_heap_limit_cb(raw, 256 * MIB, 116 * MIB), 256 * MIB);
        drop(isolate);
        assert!(near_heap_limit_cb(raw, 256 * MIB, 116 * MIB) > 256 * MIB);
    }

    // ── CPU budget excludes async wait time ───────────────────────────────

    #[test]
    fn cpu_budget_does_not_count_time_waiting_on_bridge() {
        // A run with a tight cpuTimeMs limit (50 ms) but a slow bridge
        // response (100 ms sleep) must NOT hit ERR_CPU_TIMEOUT because
        // cpu_budget.leave() is called before the blocking bridge read.
        let (io, host) = test_io();

        let responder = std::thread::spawn(move || {
            let _ = host.recv();
            std::thread::sleep(Duration::from_millis(100));
            host.send(bridge_resp_ok(0, &WireValue::Number(1.0)));
        });

        let out = execute(
            "export default await myTool()",
            None,
            Limits {
                cpu_time_ms: 50,
                wall_time_ms: 5_000,
                ..Default::default()
            },
            &[HostGlobalDef::bridge("myTool")],
            &[],
            io,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        responder.join().unwrap();
        assert!(
            out.is_ok(),
            "expected Ok (bridge wait excluded from cpu), got: {:?}",
            out.map_err(|f| f.error)
        );
    }

    #[test]
    fn cpu_budget_does_not_count_a_descheduled_thread() {
        // An epoch spanning time the thread is NOT on a core accrues
        // nothing. Sleeping is the deterministic stand-in for starvation.
        let budget = CpuBudget::new();
        budget.enter();
        std::thread::sleep(Duration::from_millis(200));
        budget.leave();
        assert!(
            budget.elapsed_ms() < 20,
            "parked 200 ms charged {} ms of CPU",
            budget.elapsed_ms()
        );
    }

    #[test]
    fn cpu_budget_counts_what_the_thread_actually_burned() {
        // The other half: work inside the epoch IS counted, and the reported
        // figure tracks the thread's own clock rather than drifting off it.
        let clock = crate::cpuclock::ThreadClock::current();
        let budget = CpuBudget::new();
        let before = clock.read_ns();
        budget.enter();
        let spin = std::time::Instant::now();
        let mut x = 0u64;
        while spin.elapsed() < Duration::from_millis(50) {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
        }
        std::hint::black_box(x);
        budget.leave();
        let truth = (clock.read_ns() - before) as f64 / 1e6;
        let reported = budget.elapsed_ms_precise();
        assert!(
            (reported - truth).abs() < 2.0,
            "reported {reported} ms against {truth} ms on the thread's own clock"
        );
    }

    #[test]
    fn reported_cpu_stays_below_wall_when_cores_are_contended() {
        // A run is charged its own work, not the time it shared cores: under
        // oversubscription wall stretches while CPU does not.
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ready = Arc::new(std::sync::Barrier::new(cores * 4 + 1));
        let load: Vec<_> = (0..cores * 4)
            .map(|_| {
                let s = Arc::clone(&stop);
                let r = Arc::clone(&ready);
                std::thread::spawn(move || {
                    r.wait();
                    let mut x = 0u64;
                    while !s.load(Ordering::Relaxed) {
                        x = x.wrapping_mul(2862933555777941757).wrapping_add(3);
                    }
                    x
                })
            })
            .collect();
        ready.wait();

        // ~70 ms of CPU, so the run spans many scheduler slices.
        let out = run_code(
            "let x = 0; for (let i = 0; i < 100_000_000; i++) x = (x + i) & 1048575; export default x",
            "<test>",
            Limits::default(),
        );
        stop.store(true, Ordering::Relaxed);
        for t in load {
            t.join().unwrap();
        }

        let out = out.expect("the spin must finish: starvation costs wall, not CPU");
        // ~4x oversubscription puts this near 0.25; cpu tracking wall reads ~1.0.
        assert!(
            out.cpu_time_ms < out.wall_time_ms * 0.8,
            "cpu {} ms vs wall {} ms — cpu is tracking wall, not the core",
            out.cpu_time_ms,
            out.wall_time_ms
        );
    }

    #[test]
    fn cpu_budget_does_count_tight_sync_loop() {
        let err = run_code(
            "let x = 0; while (true) x++;",
            "<test>",
            Limits {
                cpu_time_ms: 100,
                wall_time_ms: 5_000,
                ..Default::default()
            },
        )
        .map_err(|f| f.error)
        .unwrap_err();
        assert!(
            matches!(err, RunError::CpuTimeout),
            "expected CpuTimeout, got {err:?}"
        );
    }

    // ── Warm instances: create/call split, taint, warm-up budget ──────

    /// A counting prefix: module-scope state observable through a call.
    const COUNTER_PREFIX: &str = "let n = 0\nexport function bump() { return ++n }";

    fn counter_core() -> InstanceCore {
        init_platform();
        create_instance_core(
            PrefixSpec {
                code: COUNTER_PREFIX,
                filename: "<prefix>",
                globals: &[],
                code_cache: None,
                database: None,
            },
            &[],
            0,
            crate::v8::OomRunLabel::NONE,
            None,
        )
        .expect("counter prefix warms up")
    }

    /// One `bump()` call on a warm core with the given limits.
    fn bump(core: &mut InstanceCore, limits: Limits) -> CallOutcome {
        let call = call_spec("bump", &[]);
        run_call_on_core(
            core,
            &[],
            limits,
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call,
        )
    }

    #[test]
    fn warm_core_keeps_module_state_across_calls() {
        let mut core = counter_core();
        for expected in 1..=3 {
            let outcome = bump(&mut core, Limits::default());
            assert!(!outcome.tainted);
            let out = outcome.result.expect("bump succeeds");
            assert_eq!(value_of(&out), WireValue::Number(f64::from(expected)));
        }
    }

    #[test]
    fn codegen_stays_denied_across_warm_calls_while_setup_products_work() {
        // The retained context is switched to deny-codegen on the first call
        // and must stay that way for every later call, while functions the
        // setup compiled at warm-up keep working.
        init_platform();
        let mut core = create_instance_core(
            PrefixSpec {
                code: "globalThis.mk = new Function('return 7')\n\
                       export default () => { \
                         const denied = (() => { try { new Function('1'); return 'allowed' } \
                           catch (e) { return e instanceof EvalError } })(); \
                         return [mk(), denied].join('|') }",
                filename: "<prefix>",
                globals: &[],
                code_cache: None,
                database: None,
            },
            &[],
            0,
            crate::v8::OomRunLabel::NONE,
            None,
        )
        .expect("setup using new Function warms up");
        for _ in 0..2 {
            let outcome = run_call_on_core(
                &mut core,
                &[],
                Limits::default(),
                &[],
                &[],
                RunIo::None,
                Arc::new(AtomicU32::new(0)),
                &call_spec("default", &[]),
            );
            assert!(!outcome.tainted);
            let out = outcome.result.expect("call succeeds");
            assert_eq!(value_of(&out), WireValue::String("7|true".to_string()));
        }
    }

    #[test]
    fn warm_core_reports_memory_usage() {
        let mut core = counter_core();
        let outcome = bump(&mut core, Limits::default());
        assert!(outcome.result.is_ok());
        assert!(
            outcome.memory_bytes.unwrap() > 0,
            "a live isolate has a non-empty heap"
        );
    }

    const MB16: u64 = 16 << 20;

    #[test]
    fn memory_reading_is_heap_plus_external() {
        let mut core = counter_core();
        {
            v8::scope!(let scope, &mut core.isolate);
            let context = v8::Local::new(scope, &core.context);
            let scope = &mut v8::ContextScope::new(scope, context);
            let src = v8::String::new(scope, "globalThis.held = new Uint8Array(16 << 20)").unwrap();
            v8::Script::compile(scope, src, None)
                .unwrap()
                .run(scope)
                .unwrap();
        }
        let read = memory_reading(&mut core.isolate);
        assert!(read.heap > 0);
        assert!(read.memory >= read.heap + MB16, "{read:?}");
    }

    /// A reason set by the time the soft-line collection ends taints the call.
    #[test]
    fn a_reason_after_the_soft_line_collection_taints() {
        let mut core = counter_core();
        set_soft_line(&mut core.isolate, 1);
        let held = MemoryReading {
            heap: 0,
            memory: 2 << 20,
            collected: false,
        };
        assert!(!finish_reading(&mut core.isolate, Some(held), false).1);
        core.reason.set(TerminationReason::Memory);
        assert!(finish_reading(&mut core.isolate, Some(held), false).1);
    }

    /// Objects alone over the soft line: the reading stands, no collection
    /// (the soft line never collects objects, DESIGN §4.1).
    #[test]
    fn objects_over_the_soft_line_are_not_collected() {
        let mut core = counter_core();
        set_soft_line(&mut core.isolate, 1);
        let held = MemoryReading {
            heap: 2 << 20,
            memory: 3 << 20,
            collected: false,
        };
        let (read, tainted) = finish_reading(&mut core.isolate, Some(held), false);
        assert!(!tainted);
        assert_eq!(
            (read.heap, read.memory),
            (held.heap, held.memory),
            "unchanged"
        );
    }

    #[test]
    fn a_warm_call_holding_a_buffer_reports_it() {
        init_platform();
        let mut core = create_instance_core(
            PrefixSpec {
                code: "const kept = []\n\
                       export function hold() { kept.push(new Uint8Array(16 << 20)); return 1 }",
                filename: "<prefix>",
                globals: &[],
                code_cache: None,
                database: None,
            },
            &[],
            0,
            crate::v8::OomRunLabel::NONE,
            None,
        )
        .expect("prefix warms up");
        let outcome = run_call_on_core(
            &mut core,
            &[],
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("hold", &[]),
        );
        assert!(outcome.result.is_ok());
        assert!(
            outcome.memory_bytes.unwrap() >= MB16,
            "{}",
            outcome.memory_bytes.unwrap()
        );
    }

    #[test]
    fn a_one_off_run_reports_its_memory() {
        init_platform();
        let (result, memory_bytes) = crate::v8::execute_with_io(
            "globalThis.held = new Uint8Array(16 << 20)\nexport default held.length",
            None,
            Limits::default(),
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
        );
        assert!(result.is_ok());
        assert!(memory_bytes >= MB16, "{memory_bytes}");
    }

    #[test]
    fn clean_exception_does_not_taint_and_state_survives() {
        init_platform();
        let mut core = create_instance_core(
            PrefixSpec {
                code: "let n = 0\n\
                       export function bump() { return ++n }\n\
                       export function boom() { throw new Error('x') }",
                filename: "<prefix>",
                globals: &[],
                code_cache: None,
                database: None,
            },
            &[],
            0,
            crate::v8::OomRunLabel::NONE,
            None,
        )
        .expect("prefix warms up");
        assert!(bump(&mut core, Limits::default()).result.is_ok());

        let call = call_spec("boom", &[]);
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
        assert!(
            !outcome.tainted,
            "an ordinary uncaught exception is a clean completion"
        );
        assert!(matches!(
            outcome.result.unwrap_err().error,
            RunError::RuntimeError(_)
        ));

        // The instance stays reusable and its state is intact: n continues.
        let out = bump(&mut core, Limits::default()).result.expect("bump");
        assert_eq!(value_of(&out), WireValue::Number(2.0));
    }

    #[test]
    fn warmup_budget_rejects_a_looping_prefix() {
        init_platform();
        let result = create_instance_core(
            PrefixSpec {
                code: "for (;;) {}",
                filename: "<prefix>",
                globals: &[],
                code_cache: None,
                database: None,
            },
            &[],
            0,
            crate::v8::OomRunLabel::NONE,
            None,
        );
        let Err(failure) = result else {
            panic!("a looping prefix cannot warm up");
        };
        assert!(matches!(failure.error, RunError::WarmupLimit));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn fill_random_fills_every_chunk() {
        let mut buf = [0u8; 600];
        assert!(fill_random(&mut buf));
        assert!(buf.chunks(256).all(|chunk| chunk.iter().any(|&b| b != 0)));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn v8_seeds_math_random_from_fill_random() {
        init_platform();
        let before = FILL_RANDOM_CALLS.get();
        let mut isolate = v8::Isolate::new(crate::snapshot::create_params());
        let out = {
            v8::scope!(let scope, &mut isolate);
            let context = v8::Context::new(scope, Default::default());
            let scope = &mut v8::ContextScope::new(scope, context);
            let src = v8::String::new(scope, "typeof Math.random()").unwrap();
            let value = v8::Script::compile(scope, src, None)
                .unwrap()
                .run(scope)
                .unwrap();
            value.to_rust_string_lossy(scope)
        };
        assert_eq!(out, "number");
        assert!(FILL_RANDOM_CALLS.get() > before);
    }
}
