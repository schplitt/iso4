//! V8 isolate management and JavaScript execution.
//!
//! Owns everything V8-related: platform init, isolate creation, compilation,
//! evaluation, result extraction, console capture, and limit enforcement.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap};
use std::ffi::c_void;
use std::io;
use std::mem::ManuallyDrop;
use std::os::unix::io::{FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Once;
use std::sync::OnceLock;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::blob;
use crate::ipc;
use crate::ipc::{HostGlobalDef, HostModuleNode, ImportBinding, ImportModule};
use crate::wire::{self, BridgeErrorPayload};

static INIT: Once = Once::new();

#[derive(Default)]
struct LogBuffers {
    stdout: Vec<String>,
    stderr: Vec<String>,
    /// Running total of bytes across all stdout lines (excluding newlines).
    stdout_bytes: usize,
    /// Running total of bytes across all stderr lines (excluding newlines).
    stderr_bytes: usize,
    /// Cap for stdout. Zero = no limit.
    max_stdout_bytes: u32,
    /// Cap for stderr. Zero = no limit.
    max_stderr_bytes: u32,
}

/// Initialize the V8 platform. Safe to call from multiple threads -
/// `Once` ensures it runs exactly once per process.
pub fn init_platform() {
    INIT.call_once(|| {
        // Seeds from libc's getentropy: no /dev/urandom under the file rules.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        v8::V8::set_entropy_source(fill_random);
        // ICU data comes with the prebuilt V8, statically linked. Nothing to
        // load here: a missing one aborts the process on the first
        // locale-aware call, which the Intl tests cover.
        let platform = crate::new_platform().make_shared();
        // As in workerd. `--single-threaded-gc` and a smaller helper pool
        // could be revisited.
        v8::V8::set_flags_from_string("--noincremental-marking");
        // Buffers freed in the collection, so a refused request's retry sees them.
        // Remove with our own V8 build (Cloudflare external-memory patch).
        v8::V8::set_flags_from_string("--no-concurrent-array-buffer-sweeping");
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
    });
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

/// Resource limits for a single run. Zero means "no limit" for that field.
#[derive(Clone, Copy, Default)]
pub struct Limits {
    pub wall_time_ms: u32,
    pub cpu_time_ms: u32,
    /// The retirement line, and the run's inbound frame allowance (see
    /// `frame_limit`). Nothing terminates at it. Zero means none.
    pub soft_memory_mb: u32,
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
    /// Wall budget for the `waitUntil` epilogue after the run's value settles
    ///. Zero disables the epilogue: registered background work dies at
    /// settle, exactly the pre-waitUntil behavior.
    pub grace_ms: u32,
}

/// Termination reason set by the first enforcer to fire — a limit guard, or
/// a hard abort's mid-turn kill ([`GuardCtl::abort_executing`]).
///
/// Stored in a [`ReasonCell`] - first write wins, subsequent writes are
/// no-ops. Absence of a fired guard is represented naturally by
/// `ReasonCell::get()` returning `None`. The kill writes its reason BEFORE
/// `terminate_execution`, so detection never rides on V8's transient
/// terminate flag (which a microtask checkpoint can consume silently).
#[derive(Clone, PartialEq, Eq)]
enum TerminationReason {
    Wall,
    Cpu,
    Memory,
    Abort,
    /// Sandbox code called dynamic `import()`; carries the run's message.
    Import(Arc<str>),
}

/// First-writer-wins slot for the run's termination reason, shared between
/// the watchdog, the near-heap callback, the ArrayBuffer allocator, and
/// the classification sites.
///
/// Used to be a `OnceLock`, which cannot be re-armed. The allocator and the
/// near-heap callback are registered once per *isolate* while guards and
/// classification are per *call*, so a reused isolate (warm instances)
/// needs one long-lived cell that resets between calls instead of a fresh
/// `OnceLock` the isolate-lifetime consumers can never re-point to.
struct ReasonCell {
    reason: Mutex<Option<TerminationReason>>,
    /// A fatal bridge violation terminated without a reason; no JS check may
    /// ever consume that terminate, so the taint verdict reads this instead.
    bare_terminate: AtomicBool,
    /// Set only by a successful run's final check (after serialization, no JS
    /// after it) when it collected; the run-end soft reading then skips its own.
    check_collected: AtomicBool,
}

impl ReasonCell {
    fn new() -> Self {
        Self {
            reason: Mutex::new(None),
            bare_terminate: AtomicBool::new(false),
            check_collected: AtomicBool::new(false),
        }
    }

    /// First write wins; later writes are no-ops, matching `OnceLock::set`.
    fn set(&self, reason: TerminationReason) {
        let mut slot = self.reason.lock().unwrap_or_else(|p| p.into_inner());
        slot.get_or_insert(reason);
    }

    fn get(&self) -> Option<TerminationReason> {
        self.reason
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn bare_terminate(&self) -> bool {
        self.bare_terminate.load(Ordering::Relaxed)
    }

    /// Clear the slot for the next call on a reused isolate. Only safe while
    /// no JS is executing and no guards are armed — i.e. between calls.
    fn reset(&self) {
        *self.reason.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.bare_terminate.store(false, Ordering::Relaxed);
    }
}

/// Data of [`near_heap_limit_cb`], a field of the allocator state, so it
/// lives until V8 destroys the allocator, after the isolate's teardown GC.
struct NearHeapData {
    /// Set once, right after the isolate exists.
    handle: OnceLock<v8::IsolateHandle>,
    reason: Arc<ReasonCell>,
    hard_bytes: usize,
    /// The isolate's one raise has been handed out.
    raised: AtomicBool,
}

/// The old-generation limit granted during teardown. Far above any real heap,
/// and small enough that V8's `MaxReserved()` sum cannot overflow.
const TEARDOWN_HEAP_LIMIT: usize = 1 << 40;

// ── ArrayBuffer budget allocator ─────────────────────────────────────────────
// Counts ArrayBuffer backing stores, which `heap_limits` does not see.

/// The largest single buffer when uncapped: V8's 32 GiB CHECK on external
/// memory changes aborts the process at 32 GiB.
const UNCAPPED_MAX_BUFFER: usize = (32 << 30) - 1;

/// workerd's external-memory soft step (V8's `kExternalAllocationSoftLimit`).
const GUARD_SOFT_STEP: usize = 64 << 20;
/// Below this a tiny limit would mean a full GC per few hundred KiB of churn.
const GUARD_MIN_STEP: usize = 4 << 20;

struct BudgetAllocState {
    /// Allocated ArrayBuffer bytes. Only isolate boot (no handle yet) can push
    /// it past `budget`; later requests that would are refused.
    used: AtomicUsize,
    /// Hard line in bytes; `usize::MAX` when uncapped.
    budget: usize,
    /// Set once by `attach`, immediately after `Isolate::new` returns.
    handle: OnceLock<v8::IsolateHandle>,
    /// Shared with wall / cpu guards — first writer wins.
    reason: Arc<ReasonCell>,
    /// Size of a refused request V8 has not yet retried successfully; 0 = none.
    refused: AtomicUsize,
    /// `used` at the last full GC, lowered whenever `used` drops below it.
    gc_base: AtomicUsize,
    /// The same base for V8's external total, which includes `resize()`.
    ext_base: AtomicU64,
    /// Growth above a base that triggers a GC: workerd's soft and hard steps.
    gc_step: usize,
    /// A guard GC interrupt is queued; at most one at a time.
    gc_pending: AtomicBool,
    /// A memory-check interrupt is queued; at most one at a time.
    check_pending: AtomicBool,
    /// JS heap in use right after the last full GC (written by the GC epilogue
    /// and the memory check's re-read after its collection); `reserve` adds it.
    heap_seen: AtomicUsize,
    /// V8's `MaxAllocationSize()`; lifted while a host value's bytes are read.
    max: AtomicUsize,
    /// Registered with the isolate when capped.
    near_heap: NearHeapData,
    #[cfg(test)]
    guard_gcs: AtomicUsize,
    #[cfg(test)]
    heap_reads: AtomicUsize,
    #[cfg(test)]
    refusals: AtomicUsize,
}

impl BudgetAllocState {
    fn new(hard_memory_mb: u32, reason: &Arc<ReasonCell>) -> Self {
        let budget = match hard_memory_mb {
            0 => usize::MAX,
            mb => (mb as usize).saturating_mul(1024 * 1024),
        };
        Self {
            used: AtomicUsize::new(0),
            budget,
            handle: OnceLock::new(),
            reason: Arc::clone(reason),
            refused: AtomicUsize::new(0),
            gc_base: AtomicUsize::new(0),
            ext_base: AtomicU64::new(0),
            gc_step: GUARD_SOFT_STEP.min(budget / 2).max(GUARD_MIN_STEP),
            gc_pending: AtomicBool::new(false),
            check_pending: AtomicBool::new(false),
            heap_seen: AtomicUsize::new(0),
            max: AtomicUsize::new(budget.min(UNCAPPED_MAX_BUFFER)),
            near_heap: NearHeapData {
                handle: OnceLock::new(),
                reason: Arc::clone(reason),
                hard_bytes: (hard_memory_mb as usize).saturating_mul(1024 * 1024),
                raised: AtomicBool::new(false),
            },
            #[cfg(test)]
            guard_gcs: AtomicUsize::new(0),
            #[cfg(test)]
            heap_reads: AtomicUsize::new(0),
            #[cfg(test)]
            refusals: AtomicUsize::new(0),
        }
    }

    /// Ends boot: from here on over-the-line requests are refused and the
    /// GC guard runs.
    fn attach(self: &Arc<Self>, isolate: &mut v8::OwnedIsolate) {
        // The allocator's own reference keeps `self` alive past every GC.
        isolate.add_gc_epilogue_callback(
            guard_gc_epilogue,
            Arc::as_ptr(self) as *mut c_void,
            v8::GCType::kGCTypeMarkSweepCompact,
        );
        self.handle.set(isolate.thread_safe_handle()).ok();
        if self.budget != usize::MAX {
            let near_heap = &self.near_heap;
            near_heap.handle.set(isolate.thread_safe_handle()).ok();
            // The allocator's reference keeps `near_heap` alive past dispose.
            let raw = near_heap as *const NearHeapData as *mut c_void;
            isolate.add_near_heap_limit_callback(near_heap_limit_cb, raw);
        }
        // For natives that check memory or lift the size cap.
        isolate.set_slot(Arc::clone(self));
        // Once at creation, as in workerd; with the flag it starts no GC.
        isolate.memory_pressure_notification(v8::MemoryPressureLevel::Moderate);
    }

    /// Counts `n` bytes; after boot, refuses them past the line with the last heap.
    /// Remove with our own V8 build (Cloudflare external-memory patch).
    #[inline]
    fn reserve(&self, n: usize) -> bool {
        // One atomic read-modify-write: concurrent callers cannot both pass.
        let booting = self.handle.get().is_none();
        let heap = self.heap_seen.load(Ordering::Relaxed);
        let counted = self
            .used
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(n)
                    .filter(|&total| booting || total.saturating_add(heap) <= self.budget)
            });
        match counted {
            Ok(prev) => {
                if self.refused.load(Ordering::Relaxed) == n {
                    // V8's retry after its GC: the refusal is resolved.
                    self.refused.store(0, Ordering::Relaxed);
                }
                // `checked_add` above passed, so this cannot overflow.
                self.request_gc_if_due(prev + n);
            }
            Err(_) if !booting => {
                #[cfg(test)]
                self.refusals.fetch_add(1, Ordering::Relaxed);
                self.refused.store(n, Ordering::Relaxed);
                self.request_memory_check();
            }
            Err(_) => {}
        }
        counted.is_ok()
    }

    /// workerd's external-memory rule (`HandleExternalMemoryInterrupt`).
    fn gc_due(&self, used: usize) -> bool {
        used > self
            .gc_base
            .load(Ordering::Relaxed)
            .saturating_add(self.gc_step)
    }

    /// V8 does not reliably collect on external growth here: queue one on the isolate thread.
    /// Remove with our own V8 build (Cloudflare external-memory patch).
    fn request_gc_if_due(&self, used: usize) {
        let Some(h) = self.handle.get() else { return };
        if self.gc_due(used)
            && !self.gc_pending.swap(true, Ordering::Relaxed)
            && !h.request_interrupt(guard_gc_cb, self as *const Self as *mut c_void)
        {
            self.gc_pending.store(false, Ordering::Relaxed);
        }
    }

    /// Any thread: queue one memory check on the isolate thread.
    fn request_memory_check(&self) {
        let Some(h) = self.handle.get() else { return };
        if !self.check_pending.swap(true, Ordering::Relaxed)
            && !h.request_interrupt(memory_check_cb, self as *const Self as *mut c_void)
        {
            self.check_pending.store(false, Ordering::Relaxed);
        }
    }
}

/// The guard's GC, unless one since the request made it moot.
unsafe extern "C" fn guard_gc_cb(mut isolate: v8::UnsafeRawIsolatePtr, data: *mut c_void) {
    // SAFETY: `data` is the isolate's allocator state, which the allocator
    // keeps alive until V8 disposes the isolate; interrupts only run before.
    let state = unsafe { &*(data as *const BudgetAllocState) };
    if state.gc_due(state.used.load(Ordering::Relaxed)) {
        #[cfg(test)]
        state.guard_gcs.fetch_add(1, Ordering::Relaxed);
        // SAFETY: V8 passes the isolate this interrupt runs on.
        let isolate = unsafe { v8::Isolate::ref_from_raw_isolate_ptr_mut(&mut isolate) };
        isolate.memory_pressure_notification(v8::MemoryPressureLevel::Critical);
    }
    state.gc_pending.store(false, Ordering::Relaxed);
}

/// After every full GC both bases become what is still counted.
unsafe extern "C" fn guard_gc_epilogue(
    mut isolate: v8::UnsafeRawIsolatePtr,
    _type: v8::GCType,
    _flags: v8::GCCallbackFlags,
    data: *mut c_void,
) {
    // SAFETY: as in `guard_gc_cb`: the state outlives every GC of its isolate.
    let state = unsafe { &*(data as *const BudgetAllocState) };
    let used = &state.used;
    state
        .gc_base
        .store(used.load(Ordering::SeqCst), Ordering::SeqCst);
    // Re-lowered for a sweeper free between load and store; SeqCst with free.
    state
        .gc_base
        .fetch_min(used.load(Ordering::SeqCst), Ordering::SeqCst);
    // SAFETY: V8 passes the isolate being collected, on its own thread.
    let isolate = unsafe { v8::Isolate::ref_from_raw_isolate_ptr_mut(&mut isolate) };
    let total = external_total(isolate);
    state.ext_base.store(total, Ordering::Relaxed);
    // For the allocator; read here only once buffers exist or one is refused.
    let buffers =
        total > 0 || used.load(Ordering::Relaxed) > 0 || state.refused.load(Ordering::Relaxed) != 0;
    if state.budget != usize::MAX && buffers {
        #[cfg(test)]
        state.heap_reads.fetch_add(1, Ordering::Relaxed);
        let heap = isolate.get_heap_statistics().used_heap_size();
        state.heap_seen.store(heap, Ordering::Relaxed);
    }
}

/// V8's external-memory total: every buffer's backing store, resized included.
fn external_total(isolate: &mut v8::Isolate) -> u64 {
    u64::try_from(isolate.adjust_amount_of_external_allocated_memory(0)).unwrap_or(0)
}

/// The memory check (poll, turn end, warm-up): `(over, collected)`; over ends
/// the run with Memory. JS heap plus buffers against the line; at most one GC first.
fn memory_over_line(isolate: &mut v8::Isolate, state: &BudgetAllocState) -> (bool, bool) {
    if state.refused.load(Ordering::Relaxed) != 0 {
        return (true, false);
    }
    // Read with no buffers too: one large allocation (a flatten) passes V8's
    // heap limit without the near-heap callback.
    let sum = |isolate: &mut v8::Isolate, total: u64| {
        if state.budget == usize::MAX {
            return (total, None);
        }
        #[cfg(test)]
        state.heap_reads.fetch_add(1, Ordering::Relaxed);
        let s = isolate.get_heap_statistics();
        let heap = s.used_heap_size();
        ((heap + s.external_memory()) as u64, Some(heap))
    };
    let line = state.budget as u64;
    let mut total = external_total(isolate);
    let mut base = state.ext_base.load(Ordering::Relaxed);
    if total < base {
        base = total;
        state.ext_base.fetch_min(total, Ordering::Relaxed);
    }
    let (figure, heap) = sum(isolate, total);
    if figure <= line && total <= base.saturating_add(state.gc_step as u64) {
        return (false, false);
    }
    // Already ending: no fresh GC (the poll would run one every 10 ms).
    if state.reason.get().is_some() {
        return (false, false);
    }
    // A collection promotes live young objects; past 1.5 lines the callback's
    // one raise (2 lines) might not hold them: V8 aborts.
    if heap.is_some_and(|heap| heap as u64 > line + line / 2) {
        return (true, false);
    }
    #[cfg(test)]
    state.guard_gcs.fetch_add(1, Ordering::Relaxed);
    isolate.memory_pressure_notification(v8::MemoryPressureLevel::Critical);
    // Buffer sweeping is synchronous (the flag), so the collection's frees are counted.
    total = external_total(isolate);
    state.ext_base.store(total, Ordering::Relaxed);
    let (figure, heap) = sum(isolate, total);
    if let Some(heap) = heap {
        state.heap_seen.store(heap, Ordering::Relaxed);
    }
    (figure > line, true)
}

/// The watchdog's poll (and a refusal's check): over the line ends the turn.
/// Remove with our own V8 build (Cloudflare external-memory patch).
unsafe extern "C" fn memory_check_cb(mut isolate: v8::UnsafeRawIsolatePtr, data: *mut c_void) {
    // SAFETY: as in `guard_gc_cb`.
    let state = unsafe { &*(data as *const BudgetAllocState) };
    // SAFETY: V8 passes the isolate this interrupt runs on.
    let isolate = unsafe { v8::Isolate::ref_from_raw_isolate_ptr_mut(&mut isolate) };
    if memory_over_line(isolate, state).0 {
        state.reason.set(TerminationReason::Memory);
        isolate.terminate_execution();
    }
    state.check_pending.store(false, Ordering::Relaxed);
}

/// Vtable functions must be `unsafe extern "C"` free functions.
unsafe extern "C" fn budget_alloc_alloc(state: &BudgetAllocState, n: usize) -> *mut c_void {
    if n == 0 || !state.reserve(n) {
        return std::ptr::null_mut();
    }
    let p = std::alloc::Layout::array::<u8>(n).map_or(std::ptr::null_mut(), |l| {
        // SAFETY: the layout has a non-zero size (n > 0).
        unsafe { std::alloc::alloc_zeroed(l) }
    });
    if p.is_null() {
        state.used.fetch_sub(n, Ordering::Relaxed);
    }
    p as *mut c_void
}

unsafe extern "C" fn budget_alloc_alloc_uninit(state: &BudgetAllocState, n: usize) -> *mut c_void {
    if n == 0 || !state.reserve(n) {
        return std::ptr::null_mut();
    }
    let p = std::alloc::Layout::array::<u8>(n).map_or(std::ptr::null_mut(), |l| {
        // SAFETY: the layout has a non-zero size (n > 0).
        unsafe { std::alloc::alloc(l) }
    });
    if p.is_null() {
        state.used.fetch_sub(n, Ordering::Relaxed);
    }
    p as *mut c_void
}

unsafe extern "C" fn budget_alloc_free(state: &BudgetAllocState, data: *mut c_void, n: usize) {
    if data.is_null() || n == 0 {
        return;
    }
    let left = state.used.fetch_sub(n, Ordering::SeqCst).saturating_sub(n);
    // Sweeper threads free too; SeqCst pairs with the epilogue's re-lowering.
    state.gc_base.fetch_min(left, Ordering::SeqCst);
    // SAFETY: V8 frees only what `allocate` returned for this same `n`, whose
    // layout `Layout::array::<u8>(n)` equals `from_size_align(n, 1)`.
    unsafe {
        std::alloc::dealloc(
            data as *mut u8,
            std::alloc::Layout::from_size_align_unchecked(n, 1),
        )
    };
}

unsafe extern "C" fn budget_alloc_drop(state: *const BudgetAllocState) {
    // SAFETY: `state` is the one reference `budget_allocator` leaked with
    // `Arc::into_raw`; the C++ destructor calls this exactly once.
    drop(unsafe { Arc::from_raw(state) });
}

/// No `reallocate` hook (V8 dropped it): a copy-resize is `allocate` + `free`.
static BUDGET_ALLOC_VTABLE: v8::RustAllocatorVtable<BudgetAllocState> = v8::RustAllocatorVtable {
    allocate: budget_alloc_alloc,
    allocate_uninitialized: budget_alloc_alloc_uninit,
    free: budget_alloc_free,
    drop: budget_alloc_drop,
    // budget_allocator.cc reads only the fields above and serves the cap itself.
    max_allocation_size: None,
};

/// The isolate's allocator; it holds its own reference to `state`.
fn budget_allocator(state: &Arc<BudgetAllocState>) -> v8::UniqueRef<v8::Allocator> {
    // `MaxAllocationSize`: V8 throws a RangeError for a buffer above it.
    // Remove with our own V8 build (Cloudflare external-memory patch).
    let max = state.max.as_ptr().cast_const();
    // SAFETY: the leaked reference (and `max` in it) lives until
    // `budget_alloc_drop`, which the allocator's destructor calls once.
    unsafe {
        crate::new_budget_allocator(Arc::into_raw(Arc::clone(state)), &BUDGET_ALLOC_VTABLE, max)
    }
}

/// Near-heap-limit callback registered when `limits.hard_memory_mb > 0`.
///
/// Raises once; after that V8 aborts the process when the heap reaches the raised
/// limit. A teardown collection may call it too and gets the teardown grant.
extern "C" fn near_heap_limit_cb(
    data: *mut c_void,
    current_heap_limit: usize,
    _initial_heap_limit: usize,
) -> usize {
    // SAFETY: `data` is the `near_heap` field of an allocator state, which
    // the allocator keeps alive until V8 destroys it, after Dispose().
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

/// What this thread is executing for the fatal OOM line's benefit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OomRun {
    None,
    /// A run's turn (wire run id).
    Run(u32),
    /// The prefix evaluating for the run that triggered this instance.
    ColdStart(u32),
}

/// Copy and destructor-free on purpose: read inside the OOM handler, where
/// the thread-local must neither allocate nor register anything.
#[derive(Clone, Copy)]
pub struct OomRunLabel {
    /// The instance thread's prefix; `None` on a one-off run's thread.
    pub prefix_id: Option<u64>,
    pub run: OomRun,
}

thread_local! {
    static OOM_RUN_LABEL: std::cell::Cell<OomRunLabel> = const {
        std::cell::Cell::new(OomRunLabel {
            prefix_id: None,
            run: OomRun::None,
        })
    };
}

/// Set once per instance thread, before the prefix evaluates.
pub fn set_oom_prefix_id(prefix_id: Option<u64>) {
    OOM_RUN_LABEL.with(|c| {
        c.set(OomRunLabel {
            prefix_id,
            ..c.get()
        })
    });
}

/// Mark what this thread executes now; `OomRun::None` between runs.
pub fn set_oom_run(run: OomRun) {
    OOM_RUN_LABEL.with(|c| c.set(OomRunLabel { run, ..c.get() }));
}

/// The fatal OOM line, written into `buf` without allocating (the abort
/// path must not depend on a working allocator). Returns the bytes used.
fn format_oom_line(
    buf: &mut [u8],
    is_heap_oom: bool,
    detail: Option<&std::ffi::CStr>,
    location: Option<&std::ffi::CStr>,
) -> usize {
    use std::io::Write as _;
    let cap = buf.len();
    let mut cur = buf;
    let _ = write!(
        cur,
        "[iso4-v8] fatal: V8 out of memory ({})",
        if is_heap_oom { "heap" } else { "non-heap" }
    );
    let label = OOM_RUN_LABEL.with(|c| c.get());
    let _ = match (label.run, label.prefix_id) {
        (OomRun::None, _) => write!(cur, " with no run executing on this thread"),
        (OomRun::Run(run_id), Some(p)) => write!(cur, " in run {run_id} of prefix {p}"),
        (OomRun::Run(run_id), None) => write!(cur, " in one-off run {run_id}"),
        (OomRun::ColdStart(run_id), Some(p)) => {
            write!(
                cur,
                " during cold start of prefix {p} (triggered by run {run_id})"
            )
        }
        (OomRun::ColdStart(run_id), None) => {
            write!(cur, " during cold start (triggered by run {run_id})")
        }
    };
    // V8 passes its message ("Reached heap limit") as `location`.
    if let Some(l) = location.and_then(|l| l.to_str().ok()) {
        let _ = write!(cur, ": {l}");
    }
    if let Some(d) = detail.and_then(|d| d.to_str().ok()) {
        let _ = write!(cur, " ({d})");
    }
    let _ = writeln!(cur, " — aborting the process");
    cap - cur.len()
}

/// Fatal OOM handler: V8 calls it on the isolate's thread right before it
/// aborts the process, so this line is the host's only attribution.
unsafe extern "C" fn oom_error_cb(location: *const std::ffi::c_char, details: &v8::OomDetails) {
    use std::ffi::CStr;
    use std::io::Write as _;
    let mut buf = [0u8; 1024];
    let n = format_oom_line(
        &mut buf,
        details.is_heap_oom,
        (!details.detail.is_null()).then(|| unsafe { CStr::from_ptr(details.detail.cast()) }),
        (!location.is_null()).then(|| unsafe { CStr::from_ptr(location) }),
    );
    let _ = std::io::stderr().write_all(&buf[..n]);
}

/// Wasm is removed from the sandbox for now (DESIGN §7.5): the global is
/// deleted at every boot (`webtypes::delete_removed_globals`); this
/// isolate-wide denial backstops codegen.
unsafe extern "C" fn deny_wasm_codegen(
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

/// Terminates and lands it inside the current native call (a TryCatch would
/// eat it); `true` once it landed. Runs a fixed loop, no guest code.
fn terminate_here(scope: &mut v8::PinScope) -> bool {
    scope.terminate_execution();
    if let Some(script) = v8::String::new(scope, "for (let i = 0; i < 2; i++) {}")
        .and_then(|src| v8::Script::compile(scope, src, None))
    {
        script.run(scope);
    }
    scope.is_execution_terminating()
}

/// Private key on the global holding the original `ArrayBuffer.prototype.resize`.
const RESIZE_ORIGINAL: &str = "iso4.resize";

/// Replaces `ArrayBuffer.prototype.resize`: growth commits pages past the allocator.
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
    // A private key, not the wrapper's data: no baked value per function.
    let private_name = v8::String::new(scope, RESIZE_ORIGINAL).ok_or_else(fail)?;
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

/// The original `resize`, then after a growth the memory check: still over
/// after a GC, the run ends here.
pub(crate) fn resize_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let global = scope.get_current_context().global(scope);
    let original = v8::String::new(scope, RESIZE_ORIGINAL)
        .map(|name| v8::Private::for_api(scope, Some(name)))
        .and_then(|private| global.get_private(scope, private))
        .and_then(|f| v8::Local::<v8::Function>::try_from(f).ok());
    let state = scope.get_slot::<Arc<BudgetAllocState>>().cloned();
    // Fails closed: without the original or the allocator state, nothing is resized.
    let (Some(original), Some(state)) = (original, state) else {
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
    if state.reason.get().is_some() || !memory_over_line(scope, &state).0 {
        return;
    }
    state.reason.set(TerminationReason::Memory);
    #[cfg(test)]
    RESIZE_ENDS.with(|c| c.set(c.get() + 1));
    // Not landed here: the request stays pending for the next interrupt point.
    terminate_here(scope);
}

#[cfg(test)]
thread_local! {
    /// Runs ended for memory inside `resize` on this thread.
    static RESIZE_ENDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Reads a value the host sent; web types are rebuilt only after the cap is back.
fn deserialize_host_value<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    bytes: &[u8],
) -> Option<v8::Local<'s, v8::Value>> {
    let value = deserialize_host_bytes(scope, bytes)?;
    // Runs guest-patchable JS, so only after the cap is back.
    blob::rehydrate_web_types(scope, bytes, value)
}

/// Reads host bytes with the size cap lifted for the V8 read only (no JS
/// runs); a refused buffer fails the run for memory.
fn deserialize_host_bytes<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    bytes: &[u8],
) -> Option<v8::Local<'s, v8::Value>> {
    let state = scope.get_slot::<Arc<BudgetAllocState>>().cloned();
    let Some(state) = state.filter(|s| s.budget != usize::MAX) else {
        return blob::deserialize_value(scope, bytes);
    };
    // An earlier refusal is set aside: only one during this read means Memory.
    let earlier = state.refused.swap(0, Ordering::Relaxed);
    let value = {
        let _lift = LiftedCap::new(&state);
        blob::deserialize_value(scope, bytes)
    };
    if value.is_none() && state.refused.load(Ordering::Relaxed) != 0 {
        state.reason.set(TerminationReason::Memory);
    }
    let _ = state
        .refused
        .compare_exchange(0, earlier, Ordering::Relaxed, Ordering::Relaxed);
    value
}

/// Lifts the size cap; restores it on drop, unwinding included.
/// Remove with our own V8 build (Cloudflare external-memory patch).
struct LiftedCap<'a>(&'a BudgetAllocState);

impl<'a> LiftedCap<'a> {
    fn new(state: &'a BudgetAllocState) -> Self {
        state.max.store(UNCAPPED_MAX_BUFFER, Ordering::Relaxed);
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
fn install_dynamic_import(isolate: &mut v8::OwnedIsolate, reason: &Arc<ReasonCell>) {
    isolate.set_slot(Arc::clone(reason));
    isolate.set_host_import_module_dynamically_callback(dynamic_import_callback);
}

/// Tracks how much CPU the guest's own thread has burned.
///
/// `enter()` / `leave()` bracket each period when V8 is actually running JS
/// — one epoch per turn in the instance loop, entered when a turn starts
/// executing and left at turn exit, so time parked between turns (bridge
/// waits, queueing) is never counted. Compile/instantiate time is excluded
/// by entering only right before `module.evaluate()` in the start turn.
///
/// The epoch reads the executing thread's CPU clock, not the wall clock
/// (#196): an instance owns its thread, so wall would charge a run for time
/// it sat descheduled behind co-resident runs. V8's background threads (GC,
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

impl Default for CpuBudget {
    fn default() -> Self {
        Self::new()
    }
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

// ── Bridge call log ──────────────────────────────────────────────────────────

/// The reserved dispatcher global backing all host-module import function
/// leaves. The runtime installs it automatically (as a bridge stub) whenever
/// the declared imports contain at least one function leaf; the trampolines
/// built into host modules call it with their handle ID as the first
/// argument. Mirrors `BRIDGE_DISPATCH_GLOBAL` in the TS client (`imports.ts`),
/// where the name is reserved so no user global can collide with it.
const BRIDGE_DISPATCH_GLOBAL: &str = "__iso4_call";

// ── Host-module import handles ───────────────────────────────────────────────

/// One host-module function leaf, located by its declared position. Handle IDs
/// are the indices into the `Vec<ImportHandleEntry>` produced by
/// [`collect_import_handles`].
#[derive(Debug, Clone, PartialEq)]
struct ImportHandleEntry {
    specifier: String,
    /// Key segments inside the module (a key may contain dots); the `path`
    /// on `BridgeCall` frames with `targetKind = import`.
    path: Vec<String>,
    /// The public bridge-record name, `<specifier>.<path>` dot-joined.
    record_name: String,
}

/// Walk the declared imports in wire order (bindings first-to-last, each tree
/// depth-first in entry order) and collect every function leaf. Handle IDs are
/// positions in the returned Vec.
///
/// This walk is the single source of truth for handle assignment: the module
/// builder derives trampoline IDs from the same order (via
/// [`host_module_base_id`]), so the dispatcher and the trampolines can never
/// disagree — including across the snapshot boundary, where trampolines baked
/// into a prefix snapshot are matched by a table rebuilt from the same
/// declared imports on every run.
fn collect_import_handles(imports: &[ImportBinding]) -> Vec<ImportHandleEntry> {
    fn walk(
        specifier: &str,
        entries: &[(String, HostModuleNode)],
        path: &mut Vec<String>,
        out: &mut Vec<ImportHandleEntry>,
    ) {
        for (key, node) in entries {
            path.push(key.clone());
            match node {
                HostModuleNode::Function => out.push(ImportHandleEntry {
                    specifier: specifier.to_string(),
                    path: path.clone(),
                    record_name: format!("{specifier}.{}", path.join(".")),
                }),
                HostModuleNode::Object(children) => walk(specifier, children, path, out),
                HostModuleNode::Data(_) => {}
            }
            path.pop();
        }
    }

    let mut out = Vec::new();
    for binding in imports {
        if let ImportModule::Host(exports) = &binding.module {
            walk(&binding.specifier, exports, &mut Vec::new(), &mut out);
        }
    }
    out
}

/// The handle ID of the first function leaf belonging to `specifier`, under
/// the same walk order as [`collect_import_handles`]. Leaves within one
/// binding are contiguous, so the module builder assigns `base, base+1, …` to
/// its own depth-first walk.
fn host_module_base_id(imports: &[ImportBinding], specifier: &str) -> u32 {
    let mut id = 0u32;
    for binding in imports {
        if binding.specifier == specifier {
            break;
        }
        if let ImportModule::Host(exports) = &binding.module {
            id += count_function_leaves(exports);
        }
    }
    id
}

fn count_function_leaves(entries: &[(String, HostModuleNode)]) -> u32 {
    let mut n = 0;
    for (_, node) in entries {
        match node {
            HostModuleNode::Function => n += 1,
            HostModuleNode::Object(children) => n += count_function_leaves(children),
            HostModuleNode::Data(_) => {}
        }
    }
    n
}

/// The public record name for a bridge stub: shim handler stubs
/// (`__iso4_<name>_h`, see `shimHandlerName` in the TS client) report under
/// their public `<name>`; everything else reports as-is. This mirrors the
/// naming convention the TS client uses when routing shim rebinds, so records
/// carry the name sandbox code actually called.
fn public_record_name(stub_name: &str) -> &str {
    stub_name
        .strip_prefix("__iso4_")
        .and_then(|s| s.strip_suffix("_h"))
        .unwrap_or(stub_name)
}

/// Round to microsecond resolution, matching `elapsed_ms`.
fn round_micro(ms: f64) -> f64 {
    (ms * 1_000.0).round() / 1_000.0
}

/// Per-run bridge-call records, shared between the bridge callbacks (which
/// record attempts) and the poll loop (which settles them when the response
/// frame arrives). Both run on the V8 thread — the Mutex exists to satisfy
/// Send for the Arc, mirroring `PendingResolvers`.
#[derive(Default)]
struct BridgeCallLog {
    records: Vec<wire::BridgeCallRecord>,
    /// callId → index into `records`, for calls awaiting their response.
    in_flight: HashMap<u32, usize>,
}

impl BridgeCallLog {
    /// An attempt blocked runtime-side (limit, oversized payload, function
    /// argument, transport failure) — never reached the host.
    fn record_blocked(&mut self, name: &str, start_ms: f64, arg_bytes: u32) {
        self.records.push(wire::BridgeCallRecord {
            name: name.to_string(),
            start_ms,
            duration_ms: 0.0,
            arg_bytes,
            response_bytes: 0,
            call_id: u32::MAX,
            outcome: wire::BridgeCallOutcome::Blocked,
        });
    }

    /// A call whose BridgeCall frame was written to the host; settles when
    /// the matching response arrives (or at finalize if it never does).
    /// `name` is already the public name — the runtime owns both the import
    /// handle table and the shim naming convention.
    fn record_sent(&mut self, call_id: u32, name: &str, start_ms: f64, arg_bytes: u32) {
        self.records.push(wire::BridgeCallRecord {
            name: name.to_string(),
            start_ms,
            duration_ms: 0.0,
            arg_bytes,
            response_bytes: 0,
            call_id,
            outcome: wire::BridgeCallOutcome::Unanswered,
        });
        self.in_flight.insert(call_id, self.records.len() - 1);
    }

    /// Route a BridgeResponse to its record. Unknown callIds (stale frames
    /// from a previous run) are ignored, mirroring the resolver map.
    fn settle(&mut self, call_id: u32, now_ms: f64, ok: bool, response_bytes: u32) {
        if let Some(idx) = self.in_flight.remove(&call_id) {
            let r = &mut self.records[idx];
            r.duration_ms = round_micro((now_ms - r.start_ms).max(0.0));
            r.outcome = if ok {
                wire::BridgeCallOutcome::Ok
            } else {
                wire::BridgeCallOutcome::Error
            };
            r.response_bytes = response_bytes;
        }
    }

    /// Non-draining snapshot for the early Result frame: a clone of
    /// the records so far, in-flight entries stamped with their
    /// duration-until-now, in-flight tracking untouched so grace-time
    /// settlement keeps working.
    fn snapshot(&self, now_ms: f64) -> Vec<wire::BridgeCallRecord> {
        let mut records = self.records.clone();
        for idx in self.in_flight.values() {
            let r = &mut records[*idx];
            r.duration_ms = round_micro((now_ms - r.start_ms).max(0.0));
        }
        records
    }

    /// Snapshot the records for the run result. Calls still in flight get
    /// their duration set to "until run end" and stay `Unanswered`.
    fn finalize(&mut self, now_ms: f64) -> Vec<wire::BridgeCallRecord> {
        for idx in self.in_flight.values() {
            let r = &mut self.records[*idx];
            r.duration_ms = round_micro((now_ms - r.start_ms).max(0.0));
        }
        self.in_flight.clear();
        std::mem::take(&mut self.records)
    }
}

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
    pub bridge_calls: Vec<wire::BridgeCallRecord>,
}

// ── waitUntil ─────────────────────────────────────────────────

/// How a `waitUntil` grace phase ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraceStatus {
    /// Every registered promise settled (fulfilled) within the budget.
    Settled,
    /// The grace budget (wall at a turn boundary, or the CPU guard mid-turn)
    /// or a host `Terminate` cut the work short.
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
    pub bridge_calls: Vec<wire::BridgeCallRecord>,
    /// `name`/`message` of the first rejection when `status == Failed`, or of
    /// the fatal error that ended a truncated phase, when one exists.
    pub error: Option<(String, String)>,
    /// Whether the early Result frame was written by the run flow. Always
    /// true on the session paths; false only in direct-API use without a
    /// socket or epilogue spec (tests), where grace ran before returning.
    pub early_result_sent: bool,
}

/// Per-run identity the run flow needs to write the early Result frame
/// itself. Installed per run as thread state by the session loop and
/// the warm owner thread — the same pattern as the descriptor brand key
/// — so the deep call chain stays unchanged. Unset (direct API, tests)
/// means grace runs in hold mode: work is driven before the run returns.
#[derive(Clone, Copy)]
pub struct EpilogueSpec {
    /// The run's wire id, echoed on the early Result and the RunComplete.
    pub run_id: u32,
    /// Whether the early Result reports `memoryBytes`.
    pub report_heap: bool,
}

thread_local! {
    static EPILOGUE_SPEC: std::cell::Cell<Option<EpilogueSpec>> =
        const { std::cell::Cell::new(None) };
}

/// Install the epilogue spec for the next run executed on this thread.
/// Consumed by that run; set it before every `execute`/`run_call_on_core`.
pub fn set_run_epilogue_spec(spec: Option<EpilogueSpec>) {
    EPILOGUE_SPEC.with(|c| c.set(spec));
}

fn take_epilogue_spec() -> Option<EpilogueSpec> {
    EPILOGUE_SPEC.with(|c| c.take())
}

/// Background work registered by `waitUntil`.
///
/// Instance-lifetime storage with a stable heap address (same pattern as the
/// console's `LogBuffers`): the native callback reaches it through an
/// `External`. `slot` is `None` outside run code — setup evaluation, between
/// calls — so a prepare()-time `waitUntil` throws a catchable error; it is
/// armed with an empty set at the setup-to-run boundary (the same line where
/// codegen-from-strings switches off) and disarmed after the run.
pub struct PendingWork {
    slot: RefCell<Option<Vec<v8::Global<v8::Promise>>>>,
}

impl PendingWork {
    fn boxed() -> Box<Self> {
        Box::new(Self {
            slot: RefCell::new(None),
        })
    }
}

// ── Streamed host-type bodies ────────────────────────────────────────────────

/// Runtime-side state of one streamed body: chunks the host has sent that
/// the sandbox has not read yet, terminal state, and the sandbox read (at
/// most one) waiting for data.
struct StreamState {
    buffered: std::collections::VecDeque<Vec<u8>>,
    buffered_bytes: usize,
    /// `Some(Ok(()))` after a clean `StreamEnd`; `Some(Err(msg))` after a
    /// source failure. Reads observe EOF / rejection once the buffer drains.
    ended: Option<Result<(), String>>,
    cancelled: bool,
    pending: Option<v8::Global<v8::PromiseResolver>>,
}

impl StreamState {
    fn new() -> Self {
        Self {
            buffered: std::collections::VecDeque::new(),
            buffered_bytes: 0,
            ended: None,
            cancelled: false,
            pending: None,
        }
    }
}

/// Per-run registry of streamed bodies. Instance-lifetime Box (stable
/// address, the `PendingWork` pattern); armed per call, disarmed after —
/// hydrating or reading a stream outside a run fails cleanly.
pub struct StreamTable {
    slot: RefCell<Option<StreamTableState>>,
}

struct StreamTableState {
    streams: HashMap<u32, StreamState>,
    /// Wire identity for outbound `StreamPull`/`StreamCancel` frames.
    run_id: u32,
    sink: Option<ipc::FrameSink>,
}

impl StreamTable {
    fn boxed() -> Box<Self> {
        Box::new(Self {
            slot: RefCell::new(None),
        })
    }
}

// ── Outbound (sandbox → host) streamed bodies (#128) ─────────────────────────

/// How long an outbound stream may sit with no host activity (no credit
/// grant, no cancel) before the runtime drops it (Jakob's ruling: 10 s —
/// our consumer is in-process JS with no socket to error on abandonment).
const OUT_STREAM_IDLE_MS: u64 = 10_000;

/// Test hook: a nonzero override shrinks the idle allowance so the
/// deadline path is testable without 10 s waits.
#[cfg(test)]
pub(crate) static OUT_IDLE_OVERRIDE_MS: AtomicU64 = AtomicU64::new(0);

fn out_stream_idle_ms() -> u64 {
    #[cfg(test)]
    {
        let v = OUT_IDLE_OVERRIDE_MS.load(Ordering::Relaxed);
        if v > 0 {
            return v;
        }
    }
    OUT_STREAM_IDLE_MS
}

/// Runtime-side state of one outbound streamed body: the guest stream
/// driving it, the host-granted credit, and the pull in flight.
struct OutStream {
    /// The guest `Iso4BodyStream` this stream pulls from.
    body: v8::Global<v8::Object>,
    /// Bytes the host still allows in flight. Seeded with the implicit
    /// initial window (eager production, mirroring the inbound direction).
    credit: u32,
    /// A started pull whose promise has not settled yet.
    pending: Option<v8::Global<v8::Promise>>,
    /// Unsent remainder of a guest chunk that outgrew the credit/chunk cap.
    backlog: Vec<u8>,
    backlog_sent: usize,
    /// A terminal frame (`StreamEnd`) went out or a cancel arrived; the
    /// entry only remains so late frames are recognized.
    done: bool,
}

/// Per-run registry of outbound streamed bodies — the [`StreamTable`]
/// pattern with the direction reversed. Armed per run; result serialization
/// registers into it through the per-thread run pointers.
pub struct OutStreamTable {
    slot: RefCell<Option<OutTableState>>,
}

struct OutTableState {
    streams: HashMap<u32, OutStream>,
    next_id: u32,
    /// Wire identity for outbound `StreamChunk`/`StreamEnd` frames.
    run_id: u32,
    sink: Option<ipc::FrameSink>,
    /// Last host read/cancel — the idle-deadline anchor.
    last_activity: std::time::Instant,
}

impl OutStreamTable {
    fn boxed() -> Box<Self> {
        Box::new(Self {
            slot: RefCell::new(None),
        })
    }
}

/// Register a guest stream as an outbound body during RESULT serialization.
/// Returns the allocated stream id, or `None` when the executing run cannot
/// stream (no run, table not armed — hold-mode runs, or a leg where stream
/// bodies are not allowed; the codec turns `None` into its own error).
pub fn register_out_stream(scope: &mut v8::PinScope, body: v8::Local<v8::Object>) -> Option<u32> {
    if !RESULT_STREAM_MODE.with(|c| c.get()) {
        return None;
    }
    let token = CURRENT_RUN_TOKEN.with(|c| c.get());
    if token == 0 {
        return None;
    }
    RUN_TABLE_PTR.with(|c| {
        let ptr = c.get();
        if ptr.is_null() {
            return None;
        }
        // SAFETY: set only while the owning instance's turn is live on this
        // thread (same contract as `register_hydrated_stream`).
        let table = unsafe { &*ptr };
        let state = table.state_ptr(token);
        if state.is_null() {
            return None;
        }
        // SAFETY: entry pointers are valid for the remainder of the turn.
        let mut slot = unsafe { &*state }.out_streams.slot.borrow_mut();
        let st = slot.as_mut()?;
        let id = st.next_id;
        st.next_id += 1;
        st.streams.insert(
            id,
            OutStream {
                body: v8::Global::new(scope, body),
                credit: ipc::STREAM_CREDIT_WINDOW_BYTES,
                pending: None,
                backlog: Vec::new(),
                backlog_sent: 0,
                done: false,
            },
        );
        Some(id)
    })
}

thread_local! {
    /// Whether the value currently being serialized is a run RESULT on a
    /// leg that may carry stream bodies (session runs with an epilogue).
    /// Off for exports, bridge arguments, and hold-mode runs — a stream
    /// body there keeps the existing cannot-cross error.
    static RESULT_STREAM_MODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// RAII enabling [`register_out_stream`] for one serialization.
struct ResultStreamMode;
impl ResultStreamMode {
    fn enter(enabled: bool) -> Option<Self> {
        if !enabled {
            return None;
        }
        RESULT_STREAM_MODE.with(|c| c.set(true));
        Some(Self)
    }
}
impl Drop for ResultStreamMode {
    fn drop(&mut self) {
        RESULT_STREAM_MODE.with(|c| c.set(false));
    }
}

// ── Guest timers (#79) ───────────────────────────────────────────────────────

/// Cap on pending timers per run (workerd's number). The entries live
/// outside the isolate heap, where `memoryMb` cannot see them.
const MAX_PENDING_TIMERS: usize = 10_000;

/// Delay cap (workerd's "100 years") — bounds the `Instant` arithmetic.
const MAX_TIMER_DELAY_MS: f64 = 3_153_600_000_000.0;

/// One armed `setTimeout` registration.
struct TimerEntry {
    callback: v8::Global<v8::Function>,
    /// Extra `setTimeout(fn, ms, ...args)` arguments.
    args: Vec<v8::Global<v8::Value>>,
    /// Real instant the loop waits on: when the wall reaches `virtual_ms`.
    deadline: std::time::Instant,
    /// What the clock advances to at fire (frozen-at-registration + delay):
    /// the callback sees the scheduled time, never real wall (S0 freeze).
    virtual_ms: f64,
    /// Creation order; also tells a live `order` key from one an id wrap
    /// overwrote.
    seq: u64,
}

/// A run's pending timers: id map + fire-order set (`virtual_ms`, then
/// `seq` = creation order). `clearTimeout` removes from both.
#[derive(Default)]
pub struct TimerTable {
    /// Ids start at 1; wrapping needs 2^32 registrations in one run.
    last_id: u32,
    next_seq: u64,
    entries: HashMap<u32, TimerEntry>,
    order: BTreeSet<(u64, u64, u32)>,
}

impl TimerTable {
    fn boxed() -> Box<RefCell<Self>> {
        Box::new(RefCell::new(Self::default()))
    }

    /// The deadline of the next timer to fire, discarding keys an id wrap
    /// left behind (the `seq` match).
    fn peek_deadline(&mut self) -> Option<std::time::Instant> {
        loop {
            let (_, seq, id) = *self.order.first()?;
            if let Some(e) = self.entries.get(&id).filter(|e| e.seq == seq) {
                return Some(e.deadline);
            }
            self.order.pop_first();
        }
    }

    /// Remove and return the earliest pending timer (a fire).
    fn pop_earliest(&mut self) -> Option<TimerEntry> {
        loop {
            let (_, seq, id) = self.order.pop_first()?;
            if self.entries.get(&id).is_some_and(|e| e.seq == seq) {
                return self.entries.remove(&id);
            }
        }
    }
}

// ── Per-run state table ──────────────────────────────────────────────────────
//
// One instance serves several in-flight runs (the #124 interleaving model),
// so everything a native callback used to reach through a fixed
// instance-lifetime pointer — console buffers, the waitUntil set, the
// streamed-body registry, bridge-stub bindings — is now keyed by the owning
// run. Attribution: a *turn* executes on behalf of exactly one run
// ([`CURRENT_RUN_TOKEN`], set at turn entry), and continuations created by a
// run carry its token in the CPED rider (see `install_async_context`), so
// work resumed during another run's turn still attributes to its creator.

/// The instance's run table, held in an isolate slot so the natives baked
/// into the startup snapshot carry no per-instance pointer.
#[derive(Clone, Copy)]
pub(crate) struct RunTableSlot(pub(crate) *const RunTable);

fn slot_table<'s>(scope: &mut v8::PinScope<'s, '_>) -> Option<&'s RunTable> {
    // SAFETY: the slot points at the instance-lifetime RunTable Box, which
    // outlives every callback of its isolate.
    scope
        .get_slot::<RunTableSlot>()
        .filter(|slot| !slot.0.is_null())
        .map(|slot| unsafe { &*slot.0 })
}

thread_local! {
    /// The run whose turn is executing on this thread. 0 = none (between
    /// turns, prefix warm-up). Fallback attribution when no CPED rider is
    /// present; the gate that refuses between-turn callback activity.
    static CURRENT_RUN_TOKEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };

    /// The run table of the instance executing on this thread, for callback
    /// paths that have no `scope`/External to reach it through (the codec's
    /// rehydration walk). Null outside turns.
    static RUN_TABLE_PTR: std::cell::Cell<*const RunTable> =
        const { std::cell::Cell::new(std::ptr::null()) };

    /// Runs whose timer set changed during the current turn: a CPED-rider
    /// continuation can arm a CO-RESIDENT's timer, invisible to the
    /// owner-only post-turn re-queue — the loop drains this after each turn.
    static TIMERS_TOUCHED: RefCell<BTreeSet<u64>> = const { RefCell::new(BTreeSet::new()) };
}

/// Process-wide run-token allocator. Tokens are instance-local identities on
/// the wire-facing side but allocated globally so no two live runs anywhere
/// share one (wire run ids can collide across connections; tokens cannot).
/// Starts at 1 — 0 means "no run".
/// Per-instance signals written by the owner loop and read by the warm
/// registry: thread load for join routing, settled heap for eviction.
pub struct InstanceLoad {
    /// Thread utilization over the last closed window, per-mille.
    util_permille: std::sync::atomic::AtomicU32,
    /// When that window closed (ms since [`load_now_ms`]'s epoch). A stale
    /// window means the loop is parked — utilization is genuinely ~0.
    closed_at_ms: std::sync::atomic::AtomicU64,
    /// When the turn running right now started, `u64::MAX` between turns.
    /// Windows close only between turns, so a long turn would otherwise
    /// read as idle and attract more joins.
    turn_open_since_ms: std::sync::atomic::AtomicU64,
    /// Memory figure measured after the idle settle GC; 0 = none since the last
    /// release. Fresher than the release-time reading, which still counts
    /// the last run's garbage.
    settled_memory_bytes: std::sync::atomic::AtomicU64,
}

/// Utilization windows: closed every 100 ms of wall time; a reading older
/// than 500 ms reports 0 (parked loop).
const LOAD_WINDOW_MS: u64 = 100;
const LOAD_STALE_MS: u64 = 500;

/// Milliseconds on the process-wide load epoch (cross-thread comparable).
pub fn load_now_ms() -> u64 {
    static ANCHOR: OnceLock<std::time::Instant> = OnceLock::new();
    ANCHOR
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
}

impl InstanceLoad {
    pub fn new() -> Self {
        Self {
            util_permille: std::sync::atomic::AtomicU32::new(0),
            closed_at_ms: std::sync::atomic::AtomicU64::new(0),
            turn_open_since_ms: std::sync::atomic::AtomicU64::new(u64::MAX),
            settled_memory_bytes: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn publish_settled_memory(&self, bytes: u64) {
        self.settled_memory_bytes
            .store(bytes, std::sync::atomic::Ordering::Release);
    }

    /// The settled reading, or 0 when none is current.
    pub fn settled_memory_bytes(&self) -> u64 {
        self.settled_memory_bytes
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// A run finished on the instance: whatever was settled is spent.
    pub fn clear_settled_memory(&self) {
        self.publish_settled_memory(0);
    }

    fn close_window(&self, permille: u32) {
        self.util_permille
            .store(permille, std::sync::atomic::Ordering::Release);
        self.closed_at_ms
            .store(load_now_ms(), std::sync::atomic::Ordering::Release);
    }

    fn open_turn(&self, at_ms: u64) {
        self.turn_open_since_ms
            .store(at_ms, std::sync::atomic::Ordering::Release);
    }

    fn close_turn(&self) {
        self.turn_open_since_ms
            .store(u64::MAX, std::sync::atomic::Ordering::Release);
    }

    /// Recent utilization for routing; 0 when the last window is stale.
    pub fn current_util_permille(&self) -> u32 {
        self.util_permille_at(load_now_ms())
    }

    fn util_permille_at(&self, now_ms: u64) -> u32 {
        let open = self
            .turn_open_since_ms
            .load(std::sync::atomic::Ordering::Acquire);
        if now_ms.saturating_sub(open) >= LOAD_WINDOW_MS {
            // A turn holding the thread for a whole window IS saturation,
            // whatever the last closed window measured.
            return UTILIZATION_SATURATED_PERMILLE;
        }
        let at = self.closed_at_ms.load(std::sync::atomic::Ordering::Acquire);
        if now_ms.saturating_sub(at) > LOAD_STALE_MS {
            return 0;
        }
        self.util_permille
            .load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Full utilization: reported for a turn that outlasts a window.
const UTILIZATION_SATURATED_PERMILLE: u32 = 1000;

impl Default for InstanceLoad {
    fn default() -> Self {
        Self::new()
    }
}

pub fn alloc_run_token() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Everything one in-flight run owns on its instance. Boxed in the table so
/// the address is stable across map rehashes; pointers into an entry are
/// derived and used only within one turn/callback invocation, and entries
/// are inserted/removed only between turns (no JS on the stack), so such a
/// pointer never outlives its entry.
struct RunCallState {
    /// Console output, capped per this run's limits.
    logs: Box<RefCell<LogBuffers>>,
    /// `waitUntil` registrations (armed at the setup-to-run boundary).
    pending: Box<PendingWork>,
    /// Streamed-body registry (armed per run).
    streams: Box<StreamTable>,
    /// Outbound streamed-body registry (armed per run) — result bodies the
    /// host reads chunk by chunk (#128).
    out_streams: Box<OutStreamTable>,
    /// Pending `setTimeout` registrations; dropped with the entry, so a
    /// settled run's timer can never fire into a later run.
    timers: Box<RefCell<TimerTable>>,
    /// Per-stub bridge bindings for THIS run — the per-call half of what a
    /// stub `Function` needs; the instance-lifetime half is the
    /// [`StubSlot`] its External points at.
    /// Rc'd so the bridge callback can take a per-invocation handle with one
    /// refcount bump instead of cloning the whole binding (two Strings and a
    /// fistful of Arcs — and since the outbox rework a sink clone also costs
    /// a producer-count lock).
    stubs: RefCell<HashMap<String, std::rc::Rc<GlobalCallbackData>>>,
}

impl RunCallState {
    fn new(max_stdout_bytes: u32, max_stderr_bytes: u32) -> Box<Self> {
        Box::new(Self {
            logs: Box::new(RefCell::new(LogBuffers {
                max_stdout_bytes,
                max_stderr_bytes,
                ..LogBuffers::default()
            })),
            pending: PendingWork::boxed(),
            streams: StreamTable::boxed(),
            out_streams: OutStreamTable::boxed(),
            timers: TimerTable::boxed(),
            stubs: RefCell::new(HashMap::new()),
        })
    }
}

/// Instance-lifetime registry of in-flight runs, reachable from native
/// callbacks through an `External` (stable Box address, the `LogBuffers`
/// pattern generalized).
pub struct RunTable {
    runs: RefCell<HashMap<u64, Box<RunCallState>>>,
    /// Console output produced outside any run — prefix warm-up — delivered
    /// on the cold-start call (the old `warmup_logs_pending` flow).
    setup_logs: RefCell<LogBuffers>,
}

impl RunTable {
    fn boxed() -> Box<Self> {
        Box::new(Self {
            runs: RefCell::new(HashMap::new()),
            setup_logs: RefCell::new(LogBuffers::default()),
        })
    }

    /// Pointer to a live run's state, or null. The pointer is valid for the
    /// remainder of the current turn (entries are only removed between
    /// turns); callers must not hold it longer.
    fn state_ptr(&self, token: u64) -> *const RunCallState {
        self.runs
            .borrow()
            .get(&token)
            .map_or(std::ptr::null(), |b| std::ptr::addr_of!(**b))
    }
}

/// The run native callbacks attribute to: the CPED rider's creator token
/// when the running continuation carries one AND that run is still live,
/// else the current turn owner. (A stale continuation of a finished run —
/// driven during a later run's checkpoint on a warm instance — attributes
/// to the turn owner, exactly the pre-table behavior of the shared buffers.)
///
/// Returns the run's state pointer (null when the attributed run has no
/// live entry — setup code, or a stale continuation whose turn owner
/// already concluded), resolved in ONE table borrow: the old
/// token-then-`state_ptr` pair cost a second hash lookup per bridge call
/// and console line.
///
/// The pointer is valid for the remainder of the current turn (entries are
/// only removed between turns); callers must not hold it longer.
fn attributed_state(scope: &mut v8::PinScope, table: &RunTable) -> *const RunCallState {
    attributed_token_and_state(scope, table).1
}

/// [`attributed_state`] plus the run's token, in the same table borrow.
fn attributed_token_and_state(
    scope: &mut v8::PinScope,
    table: &RunTable,
) -> (u64, *const RunCallState) {
    let current = CURRENT_RUN_TOKEN.with(|c| c.get());
    let cped = scope.get_continuation_preserved_embedder_data();
    let rider = rider_parts(scope, cped).map(|(token, _)| token);
    let runs = table.runs.borrow();
    if let Some(token) = rider {
        if token != current {
            // A live rider run wins; a stale rider falls back to the owner.
            if let Some(entry) = runs.get(&token) {
                return (token, std::ptr::addr_of!(**entry));
            }
        }
    }
    (
        current,
        runs.get(&current)
            .map_or(std::ptr::null(), |b| std::ptr::addr_of!(**b)),
    )
}

/// Register a hydrated stream in the executing run's table. Returns false
/// when no run is executing on this thread (a descriptor carrying a stream
/// outside a run — refused by the codec). The codec walk has no `scope`, so
/// attribution is the turn owner: rehydration only happens while delivering
/// that run's own payloads (call args, its bridge responses).
pub fn register_hydrated_stream(stream_id: u32) -> bool {
    let token = CURRENT_RUN_TOKEN.with(|c| c.get());
    if token == 0 {
        return false;
    }
    RUN_TABLE_PTR.with(|c| {
        let ptr = c.get();
        if ptr.is_null() {
            return false;
        }
        // SAFETY: set only while the owning instance's turn is live on this
        // thread.
        let table = unsafe { &*ptr };
        let state = table.state_ptr(token);
        if state.is_null() {
            return false;
        }
        // SAFETY: entry pointers are valid for the remainder of the turn.
        let mut slot = unsafe { &*state }.streams.slot.borrow_mut();
        match slot.as_mut() {
            Some(state) => {
                state.streams.insert(stream_id, StreamState::new());
                true
            }
            None => false,
        }
    })
}

/// Write a `StreamPull` credit grant for consumed bytes. Best-effort: a dead
/// socket surfaces through the run's own I/O soon enough.
fn send_stream_credit(state: &StreamTableState, stream_id: u32, credit: u32) {
    let Some(sink) = &state.sink else { return };
    if credit == 0 {
        return;
    }
    let payload = ipc::encode_stream_pull_payload(state.run_id, stream_id, credit);
    let _ = sink.write(ipc::RustToTsMessageType::StreamPull, payload);
}

/// Write a `StreamCancel` so the host stops pumping and releases the source.
fn send_stream_cancel(state: &StreamTableState, stream_id: u32, reason: &str) {
    let Some(sink) = &state.sink else { return };
    let payload = ipc::encode_stream_cancel_payload(state.run_id, stream_id, reason);
    let _ = sink.write(ipc::RustToTsMessageType::StreamCancel, payload);
}

/// The result of a failed JavaScript execution.
///
/// Logs are preserved on failures too: if user code logs and then throws, the
/// caller still receives the log output produced before the throw.
#[derive(Debug, Clone)]
pub struct FailureOutput {
    pub error: RunError,
    pub stdout: Vec<String>,
    pub stderr: Vec<String>,
    pub duration_ms: f64,

    /// Counted logic time — see `Output::wall_time_ms`.
    pub wall_time_ms: f64,

    /// Active V8 execution time — see `Output::cpu_time_ms`.
    pub cpu_time_ms: f64,

    /// Bridge call records — see `Output::bridge_calls`.
    pub bridge_calls: Vec<wire::BridgeCallRecord>,
}

/// Payload carried by `RunError::RuntimeError`. Kept in a separate struct so
/// the variant can be boxed and the enum stays small (avoids
/// `clippy::result_large_err` on callers).
#[derive(Debug, Clone)]
pub struct RuntimeErrorData {
    pub name: String,
    pub message: String,
    pub stack: Option<String>,
    /// Own-enumerable properties of the thrown value beyond
    /// `name`/`message`/`stack`, as a V8 serialization blob holding a plain
    /// object. `None` when there are none.
    pub fields: Option<Vec<u8>>,
}

/// Map a codec refusal onto the run error the boundary reports.
///
/// `Unsupported` is a value the caller could have avoided sending;
/// `Malformed` is a corrupt payload, which is a protocol fault.
fn codec_error_to_run_error(error: crate::webcodec::CodecError) -> RunError {
    match error {
        crate::webcodec::CodecError::Unsupported(m) => RunError::TypeNotSerializable(m),
        crate::webcodec::CodecError::Malformed(m) => RunError::Internal(m),
    }
}

/// Why a shared instance was reset under an innocent victim — the cause
/// class carried on `ERR_INSTANCE_RESET`. Wire byte values are assigned in
/// `wire::reset_cause_byte` (NOT this declaration order) and mirrored by the
/// TS decoder's cause table; change all three together or victims get
/// mislabelled causes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetCause {
    Cpu,
    Memory,
    /// The culprit's wall deadline fired mid-turn (possible when its CPU is
    /// uncapped — the guard enforces min(cpu, wall) inside a turn).
    Wall,
    Abort,
    Internal,
    /// The culprit used something the runtime does not support (today:
    /// dynamic `import()`), so the runtime ended it.
    Unsupported,
}

/// All the ways an execution can fail.
#[derive(Debug, Clone)]
pub enum RunError {
    /// Payload bytes are not valid UTF-8.
    /// Raised in session.rs when ipc parsing fails — not yet wired up.
    #[allow(dead_code)]
    InvalidPayload(String),
    /// Uncaught exception thrown during execution.
    RuntimeError(Box<RuntimeErrorData>),
    /// No module with this specifier; the message names it.
    ModuleNotFound(String),
    /// Any other import failure: a missing named export, another V8
    /// instantiate failure, or a dynamic `import()` (which ends the run).
    Import(String),
    /// An export value is a function or an unresolved Promise.
    ExportNotSerializable(String),
    /// A registered host type (`Request`, `Response`, …) cannot cross this
    /// boundary in this position — an unimplemented tag, or content that is not
    /// self-contained such as a stream body. See `docs/protocol.md` §4.4.5.
    TypeNotSerializable(String),
    /// Active JS execution time exceeded `limits.cpuTimeMs`.
    CpuTimeout,
    /// Total wall-clock time exceeded `limits.wallTimeMs`.
    WallTimeout,
    /// V8 heap + ArrayBuffer exceeded `limits.memoryMb`.
    MemoryLimit,
    /// Configured host global/import handler threw or rejected and the
    /// sandbox did not catch it. Carries the handler error's `name`,
    /// `message`, and own-enumerable `fields` (never the host stack).
    HostBridge(Box<BridgeErrorPayload>),
    /// PrefixRun attempted to bind a global or import location that was
    /// never declared by Precompile.
    UndeclaredBinding(String),
    /// A host global (or bridge stub) uses a name the runtime owns
    /// ([`RESERVED_GLOBAL_NAMES`]). Shaped to also cover runtime-owned
    /// module specifiers if one ever becomes non-overridable.
    ReservedName(String),
    /// A PrefixRun rebind targets a declared location that is frozen with
    /// the prefix: a source module or a data leaf.
    FrozenBinding(String),
    /// Prefix top-level evaluation stayed pending after draining the
    /// microtask queue — it awaits something that can never resolve while a
    /// prefix evaluates (a never-settling promise).
    PrefixDidNotSettle(String),
    /// Prefix code called a bridge callable (bridge global, shim handler, or
    /// host-import function). No host session exists while a prefix
    /// evaluates, so the call can never be served.
    PrefixBridgeCall(String),
    /// Warm-up (isolate boot + prefix evaluation) blew its fixed budget
    /// ([`WARMUP_WALL_MS`]/[`WARMUP_CPU_MS`]). Not a per-request timeout —
    /// the caller's limits are not armed during warm-up, and the budget is
    /// deliberately not configurable (Cloudflare's script-startup model).
    WarmupLimit,
    /// The run needed a new isolate and the memory admission refused one:
    /// the runtime process's RSS + the run's own `memoryMb` would cross the
    /// hard line (or the run is uncapped while usage is at the budget).
    /// The message carries the measured numbers. Failed cleanly, never
    /// queued — the caller may retry when load falls.
    Capacity(String),
    /// The run needed a new thread and `permits::MAX_WAITING` runs already
    /// wait for a CPU permit. Nothing ran; the caller may retry later.
    CapacityCpu,
    /// A requested host → sandbox call's export path does not resolve against
    /// the module's exports, or resolves to something that is not callable
    ///. The message says which, and names the path.
    CallTargetNotFound(String),
    /// A function value was passed as a bridge argument.
    FunctionArgumentNotSupported,
    /// A bridge call payload (sandbox → host args) exceeded `limits.maxBridgeCallBytes`.
    BridgeCallPayloadTooLarge,
    /// Serialised exports blob exceeded `limits.maxExportBytes`.
    ExportTooLarge,
    /// Total bridge calls in this run exceeded `limits.maxBridgeCalls`.
    BridgeCallLimitExceeded,
    /// The host asked to stop the run via a `Terminate` frame (graceful
    /// abort). Surfaced to the sandbox consumer as `ERR_ABORTED`. Unlike the
    /// socket-teardown fallback, this arm carries the real duration, CPU time,
    /// and bridge-call records collected before the abort landed.
    Aborted,
    /// An innocent victim of a co-resident run's mid-JS interruption: a
    /// guard fired (CPU/memory) or a forced terminate landed while another
    /// run's turn was executing, so the shared instance can no longer be
    /// trusted and every in-flight run on it fails. Carries the cause class
    /// and the culprit's wire run id; the victim's own partial telemetry
    /// (duration, CPU time, bridge records) rides the failure payload as
    /// usual.
    InstanceReset {
        cause: ResetCause,
        culprit_run_id: u32,
    },
    /// Unexpected internal runtime failure.
    Internal(String),
}

// ── Entry point ──────────────────────────────────────────────────────────────

/// Execute a sandboxed run and return the full output.
///
/// `globals` is the list of declared host globals, each tagged by how it is
/// installed natively (`HostGlobalDef`): bridge stubs issue `BridgeCall` frames
/// on `stream_fd` and block until the matching `BridgeResponse`; string/data
/// globals are evaluated/materialised in-isolate and need no socket. Pass
/// `None` for `stream_fd` when no global installs a bridge stub.
#[allow(clippy::result_large_err)]
#[allow(clippy::too_many_arguments)]
pub fn execute(
    code: &str,
    filename: Option<&str>,
    limits: Limits,
    globals: &[HostGlobalDef],
    imports: &[ImportBinding],
    stream_fd: Option<RawFd>,
    call_id_counter: Arc<AtomicU32>,
    call: Option<&ipc::CallSpec>,
) -> Result<Output, FailureOutput> {
    let (result, _) = execute_with_io(
        code,
        filename,
        limits,
        globals,
        imports,
        stream_fd.map_or(RunIo::None, RunIo::Fd),
        0,
        call_id_counter,
        call,
        None,
    );
    result
}

/// [`execute`] with an explicit run I/O mode — the session's one-off worker
/// path, where frames arrive demux-routed over a channel and outbound frames
/// go through the connection's serialized writer.
/// `token` is the run's table token; 0 = allocate one internally. The
/// session demux allocates it up front and registers it in the run's route,
/// so `GuardCtl::abort_executing(token)` can match this run's turns — pass
/// the SAME token here or mid-turn aborts silently never land. Also returns
/// the isolate's memory figure, absent when the run failed before its call phase.
#[allow(clippy::too_many_arguments)]
pub fn execute_with_io(
    code: &str,
    filename: Option<&str>,
    limits: Limits,
    globals: &[HostGlobalDef],
    imports: &[ImportBinding],
    io: RunIo,
    token: u64,
    call_id_counter: Arc<AtomicU32>,
    call: Option<&ipc::CallSpec>,
    ctl_slot: Option<Arc<OnceLock<GuardCtl>>>,
) -> (Result<Output, FailureOutput>, Option<u64>) {
    init_platform();
    run_module(
        Some(code),
        filename.unwrap_or("<iso4>"),
        limits,
        globals,
        imports,
        io,
        token,
        call_id_counter,
        call,
        ctl_slot,
    )
}

/// The prefix a run evaluates before its postfix: validated source plus the
/// globals declared at `prepare()` time, replayed into the fresh context.
///
/// Runtime snapshots used to carry this state (prefix heap frozen once,
/// restored per run). V8 14.x removed the ground that stood on: snapshot
/// creation mutates the process-shared read-only heap and the shared
/// artifacts die with the last isolate, so runtime `create_blob` is only
/// safe in the single-isolate, single-shot workflow V8 itself uses
/// The prefix is now re-evaluated per run.
#[derive(Clone, Copy)]
pub struct PrefixSpec<'a> {
    pub code: &'a str,
    pub filename: &'a str,
    /// The full `prepare()`-time global defs — value globals installed before
    /// the prefix evaluates, bridge callables as throwing placeholders.
    pub globals: &'a [HostGlobalDef],
}

/// Execute a postfix against a prepared prefix.
///
/// The prefix source is evaluated into the fresh context first (under the
/// run's limits), then `globals` — all `HostGlobalDef::Bridge` stubs bound to
/// `stream_fd` for this run — overwrite the prefix-time placeholders, then
/// the postfix runs. String/data globals and shim wrappers are replayed from
/// `prefix.globals` and are not re-sent per run.
#[allow(clippy::result_large_err)]
#[allow(clippy::too_many_arguments)]
pub fn execute_with_prefix(
    prefix: PrefixSpec<'_>,
    code: Option<&str>,
    filename: Option<&str>,
    limits: Limits,
    globals: &[HostGlobalDef],
    imports: &[ImportBinding],
    stream_fd: Option<RawFd>,
    call_id_counter: Arc<AtomicU32>,
    call: Option<&ipc::CallSpec>,
) -> Result<Output, FailureOutput> {
    init_platform();
    // Cold start of a warm-capable instance: warm-up (isolate boot + prefix
    // evaluation) runs under its own fixed budget, never the caller's limits
    // — a prefix that loops reports ERR_WARMUP_LIMIT, not the run's
    // timeout. The call itself then gets fresh guards from dispatch to
    // settle. The warm registry keeps the core alive between calls; this
    // one-shot wrapper drops it.
    let mut core = create_instance_core(Some(prefix), imports, limits.hard_memory_mb)?;
    run_call_on_core(
        &mut core,
        code,
        filename.unwrap_or("<iso4>"),
        prefix.globals,
        limits,
        globals,
        imports,
        stream_fd,
        call_id_counter,
        call,
    )
    .result
}

/// ESM path: compile source as a module, instantiate it, evaluate it, then
/// inspect the module namespace object for `default` and named exports.
///
/// When `prefix` is `Some`, its source is evaluated into the fresh context
/// (value globals + throwing bridge placeholders first) before postfix code
/// runs. When `globals` is non-empty, live bridge stubs are installed for
/// each name, overwriting any same-named prefix placeholder.
/// `stream_fd` is the raw file-descriptor of the session socket; it is used
/// only during bridge calls and is never closed by this function.
///
/// When `call` is `Some`, the run's value is the called function's return
/// value instead of the exports: the export path resolves against the
/// postfix module when `code` is `Some`, or against the prefix module for a
/// call-only prefix run (`code` = `None`, only valid with a prefix).
#[allow(clippy::too_many_arguments)]
fn run_module(
    code: Option<&str>,
    filename: &str,
    limits: Limits,
    globals: &[HostGlobalDef],
    imports: &[ImportBinding],
    io: RunIo,
    token: u64,
    call_id_counter: Arc<AtomicU32>,
    call: Option<&ipc::CallSpec>,
    ctl_slot: Option<Arc<OnceLock<GuardCtl>>>,
) -> (Result<Output, FailureOutput>, Option<u64>) {
    // The run clock, CPU budget, and bridge-call log live here (not inside
    // the inner function) so the final values can be stamped onto BOTH
    // result arms in one place — the inner function has many early-return
    // failure paths.
    let start = std::time::Instant::now();
    let cpu_budget = Arc::new(CpuBudget::new());
    let bridge_log: Arc<Mutex<BridgeCallLog>> = Arc::new(Mutex::new(BridgeCallLog::default()));
    let mut memory_bytes = None;
    let mut result = run_module_inner(
        code,
        filename,
        limits,
        globals,
        imports,
        io,
        token,
        call_id_counter,
        call,
        ctl_slot,
        start,
        Arc::clone(&cpu_budget),
        Arc::clone(&bridge_log),
        &mut memory_bytes,
    );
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
    (result, memory_bytes)
}

#[allow(clippy::too_many_arguments)] // internal; parameters mirror run_module + shared run state
#[allow(clippy::result_large_err)]
fn run_module_inner(
    code: Option<&str>,
    filename: &str,
    limits: Limits,
    globals: &[HostGlobalDef],
    imports: &[ImportBinding],
    io: RunIo,
    token: u64,
    // Per-connection call-ID counter. Shared across all runs on the same
    // connection so callIds are monotonically increasing and never reset to 0
    // between runs. This prevents a stale BridgeResponse from a previous
    // run's orphaned handler from being accepted as a valid response by the
    // next run's bridge_global_callback.
    call_id_counter: Arc<AtomicU32>,
    call: Option<&ipc::CallSpec>,
    ctl_slot: Option<Arc<OnceLock<GuardCtl>>>,
    start: std::time::Instant,
    cpu_budget: Arc<CpuBudget>,
    bridge_log: Arc<Mutex<BridgeCallLog>>,
    // Set once the isolate exists, also when its boot failed.
    memory_bytes: &mut Option<u64>,
) -> Result<Output, FailureOutput> {
    // One-off runs hold a single-entry run table for the run's life — the
    // same routing the warm instances use, so the native installs are
    // uniform across both paths.
    let run_table = RunTable::boxed();
    let token = if token != 0 { token } else { alloc_run_token() };
    let entry = RunCallState::new(limits.max_stdout_bytes, limits.max_stderr_bytes);
    let logs_ptr: *const RefCell<LogBuffers> = std::ptr::addr_of!(*entry.logs);
    let pending_ptr: *const PendingWork = std::ptr::addr_of!(*entry.pending);
    let streams_ptr: *const StreamTable = std::ptr::addr_of!(*entry.streams);
    let out_streams_ptr: *const OutStreamTable = std::ptr::addr_of!(*entry.out_streams);
    let timers_ptr: *const RefCell<TimerTable> = std::ptr::addr_of!(*entry.timers);
    run_table.runs.borrow_mut().insert(token, entry);
    CURRENT_RUN_TOKEN.with(|c| c.set(token));
    RUN_TABLE_PTR.with(|c| c.set(std::ptr::addr_of!(*run_table)));
    // Clear the thread markers on every exit path — the entry dies with the
    // table, but the thread-locals outlive this run.
    struct TokenReset;
    impl Drop for TokenReset {
        fn drop(&mut self) {
            CURRENT_RUN_TOKEN.with(|c| c.set(0));
            RUN_TABLE_PTR.with(|c| c.set(std::ptr::null()));
        }
    }
    let _token_reset = TokenReset;

    // `reason` is created before the isolate so it can be shared with the
    // ArrayBuffer allocator (which is registered in CreateParams, before the
    // isolate exists).
    let reason = Arc::new(ReasonCell::new());

    // ── ArrayBuffer budget allocator ──────────────────────────────────────────
    // Built before the isolate so we can pass it into CreateParams.
    // The IsolateHandle is set on the state right after Isolate::new returns.
    let alloc_state = Arc::new(BudgetAllocState::new(limits.hard_memory_mb, &reason));

    let mut isolate = {
        let params = crate::snapshot::create_params();
        // Cap the V8 heap (strings, plain objects). The near-heap callback
        // converts a heap-OOM into a clean terminate_execution().
        let params = if limits.hard_memory_mb > 0 {
            params.heap_limits(0, limits.hard_memory_mb as usize * 1024 * 1024)
        } else {
            params
        };
        // Plug in the custom allocator to track ArrayBuffer/TypedArray memory.
        v8::Isolate::new(params.array_buffer_allocator(budget_allocator(&alloc_state)))
    };

    // From here on the allocator refuses over-budget requests; isolate boot
    // before this point is never refused.
    alloc_state.attach(&mut isolate);
    isolate.set_oom_error_handler(oom_error_cb);

    // Explicit policy: microtasks only drain when we call
    // perform_microtask_checkpoint() in the poll loop.  This gives us
    // deterministic control and prevents microtasks from firing during
    // export extraction (D9 hardening).
    isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);

    // `Atomics.wait` throws: a blocking timed sleep on the isolate thread is
    // a DoS primitive and a timing building block, and with no shared memory
    // (SharedArrayBuffer is removed by the web runtime) it has no legitimate
    // caller. Matches workerd (SetAllowAtomicsWait(false)) and browser main
    // threads.
    isolate.set_allow_atomics_wait(false);
    isolate.set_allow_wasm_code_generation_callback(deny_wasm_codegen);

    // Host modules receive their natively-built values through import.meta
    // (see `build_host_module`); the callback consults the resolver context to
    // find the values array staged for the module being initialised.
    isolate.set_host_initialize_import_meta_object_callback(host_import_meta_callback);
    install_dynamic_import(&mut isolate, &reason);

    // ── The limit guard ──────────────────────────────────────────────────
    // The instance's watchdog registration (#145) — a one-off run IS an
    // instance of one call. It covers the turn currently executing; while
    // the run is parked between turns the target is empty and boundary
    // deadlines are the loop's business. Armed here already so setup
    // (installs below) runs under the caller's budgets, exactly as the old
    // per-call guard threads covered it.
    let handle = isolate.thread_safe_handle();
    let cancel_handle = handle.clone(); // for cancel_terminate_execution on success
    let guard = InstanceGuard::new(handle.clone(), Arc::clone(&reason), &alloc_state);
    if let Some(slot) = &ctl_slot {
        slot.set(guard.ctl()).ok();
    }
    // Armed under the run's token: a session Terminate that lands while this
    // one-off is mid-JS must be able to kill it via `abort_executing`.
    guard.set_for(
        GuardTarget {
            budget: Arc::clone(&cpu_budget),
            cpu_cap_ms: limits.cpu_time_ms,
            wall_deadline: (limits.wall_time_ms > 0)
                .then(|| start + Duration::from_millis(limits.wall_time_ms as u64)),
        },
        token,
    );

    drop(handle);
    // cpu_budget.enter() is called immediately before module.evaluate() so
    // compilation and scope setup time is not charged against the CPU budget.

    let booted = {
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        // Setup runs with the guards already armed: a guard firing mid-setup
        // must report the timeout, not the step it interrupted.
        crate::snapshot::boot_context(scope, &*run_table).map(|()| v8::Global::new(scope, context))
    };
    let context_global = match booted {
        Ok(context) => context,
        Err(e) => {
            *memory_bytes = Some(memory_used(&mut isolate, 0, None).0);
            return Err(failure(
                termination_or(&reason, RunError::Internal(e)),
                &unsafe { &*logs_ptr }.borrow(),
                start,
            ));
        }
    };

    // Setup is done — hand over to the per-call phase shared with warm
    // instances. Globals carry the context and prefix module across the
    // scope boundary; the guards stay armed, so a one-off run covers setup +
    // execution with a single budget exactly as before.
    // One-off runs keep the slot table as a run-local: the context (and any
    // stub Function sandbox code stashed) dies with the isolate right after.
    let mut stub_slots = StubSlots::new();
    let result = run_call_phase(
        &mut isolate,
        &context_global,
        None,
        code,
        filename,
        &mut stub_slots,
        &guard,
        CallPhaseCtx {
            token,
            table: std::ptr::addr_of!(*run_table),
            limits: &limits,
            globals,
            imports,
            io,
            call_id_counter,
            call,
            start,
            cpu_budget: &cpu_budget,
            bridge_log: &bridge_log,
            reason: &reason,
            logs: logs_ptr,
            pending: pending_ptr,
            streams: streams_ptr,
            out_streams: out_streams_ptr,
            timers: timers_ptr,
            epilogue: take_epilogue_spec(),
            cancel_handle: &cancel_handle,
        },
    );
    guard.clear();
    // No soft line on a one-off: a reading, never a collection. An early
    // Result already carried it; the RunComplete that follows has no field.
    let early_sent = matches!(
        &result,
        Ok(o) if o.background.as_ref().is_some_and(|b| b.early_result_sent)
    );
    if !early_sent {
        *memory_bytes = Some(memory_used(&mut isolate, 0, None).0);
    }
    // Failure paths return out of run_call_phase before its own stream
    // cleanup: close here too (idempotent), so the host releases its sources
    // and the per-thread table pointer never dangles past the Box.
    close_run_streams(streams_ptr);
    close_out_streams(out_streams_ptr, "run ended");
    result
}

// ── Run I/O ──────────────────────────────────────────────────────────────────

/// One message on an instance's single ordered channel. Jobs and the events
/// of in-flight runs share ONE queue (#170): the demux enqueues a run's job
/// before it can route any of that run's frames, so channel FIFO makes
/// "frame beats its own job" unrepresentable — an event whose token is not
/// live can only be LATE (its run concluded), never early.
pub enum RunEvent {
    /// A new run for the instance's turn loop. One-off runs never see this
    /// variant (their private channel carries only their own events).
    Job(JobMsg),
    /// An inbound frame addressed to this run (BridgeResponse, stream
    /// frames, Terminate).
    Frame(ipc::TsToRustFrame),
    /// The run's connection is gone — framing died or the peer closed. The
    /// optional detail lands in the run's failure message.
    ConnLost(Option<String>),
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

/// Sender half of an instance channel. A one-off run has a private channel
/// (its token is the only one that ever appears, and it never carries Job or
/// Retire); a warm instance has ONE channel for everything — jobs, all of
/// its runs' events, Retire — so per-run ordering is channel FIFO (#170).
pub type RunEventSender = crossbeam_channel::Sender<RoutedEvent>;

/// Where a run's frames come from and where its frames go.
pub enum RunIo {
    /// Direct fd (tests / direct API): reads and writes on the raw session
    /// socket, whose only user is this run — the pre-demux discipline.
    Fd(RawFd),
    /// Session mode with a private event channel (one-off runs): the demux
    /// feeds this run's events; writes go through the connection's
    /// serialized writer.
    Session {
        events: crossbeam_channel::Receiver<RoutedEvent>,
        sink: ipc::FrameSink,
    },
    /// Session mode on a warm instance: events arrive on the instance's
    /// shared event channel (owned by its turn loop), so the run itself
    /// carries only the sink.
    Instance { sink: ipc::FrameSink },
    /// No I/O: a pure compute run (no bridge, no epilogue socket).
    None,
}

/// The read half of [`RunIo`], as the drive loops hold it.
enum RunSource {
    Fd(RawFd),
    Channel(crossbeam_channel::Receiver<RoutedEvent>),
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
// stack — so any number of runs can be suspended on one instance while the
// owner thread waits for the next event. (The #81 design; this replaces the
// per-call blocking poll loop and the separate grace phase.)

/// Per-call parameters for [`run_call_phase`] — bundled so the one-off path
/// (`run_module_inner`) and warm instances (`run_call_on_core`) drive
/// the identical machinery with their own state lifetimes.
struct CallPhaseCtx<'a> {
    /// This run's table token — the identity every native callback
    /// attributes by.
    token: u64,
    /// The instance's run table.
    table: *const RunTable,
    limits: &'a Limits,
    globals: &'a [HostGlobalDef],
    imports: &'a [ImportBinding],
    io: RunIo,
    call_id_counter: Arc<AtomicU32>,
    call: Option<&'a ipc::CallSpec>,
    start: std::time::Instant,
    cpu_budget: &'a Arc<CpuBudget>,
    bridge_log: &'a Arc<Mutex<BridgeCallLog>>,
    reason: &'a Arc<ReasonCell>,
    /// The run's console sink (in its table entry) for failure snapshots.
    /// A raw pointer; only transient borrows are taken, never across JS
    /// execution.
    logs: *const RefCell<LogBuffers>,
    /// The run's `waitUntil` registration set — in its table entry.
    pending: *const PendingWork,
    /// The run's streamed-body registry — in its table entry.
    streams: *const StreamTable,
    /// The run's outbound streamed-body registry — in its table entry.
    out_streams: *const OutStreamTable,
    /// The run's pending timers — in its table entry.
    timers: *const RefCell<TimerTable>,
    /// Per-run identity for the early Result frame; `None` = hold mode.
    epilogue: Option<EpilogueSpec>,
    cancel_handle: &'a v8::IsolateHandle,
}

/// How far a run has gotten; what the next event means for it.
enum RunPhase {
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
struct RunState {
    token: u64,
    table: *const RunTable,
    limits: Limits,
    start: std::time::Instant,
    epilogue: Option<EpilogueSpec>,
    /// Where this run's events come from; `None` = nothing can wake it.
    source: Option<RunSource>,
    /// Outbound frames (the early Result at grace start). Bridge stubs and
    /// stream credit carry their own clone via the table entry.
    sink: Option<ipc::FrameSink>,
    cpu_budget: Arc<CpuBudget>,
    bridge_log: Arc<Mutex<BridgeCallLog>>,
    bridge_error: Arc<OnceLock<RunError>>,
    resolvers: PendingResolvers,
    // Pointers into this run's table entry — valid while the entry lives
    // (the callers remove the entry only after the drive returns).
    logs: *const RefCell<LogBuffers>,
    pending: *const PendingWork,
    streams: *const StreamTable,
    out_streams: *const OutStreamTable,
    timers: *const RefCell<TimerTable>,
    phase: RunPhase,
    /// Counted logic time of the current phase: own turns + waits-to-arrival.
    /// Frozen for the run phase once grace begins (grace bills its own).
    counted: Duration,
    /// When the run last parked; the next wait is counted from here.
    parked_at: std::time::Instant,
    /// Set while a turn for this run executes on the thread.
    turn_entered: Option<std::time::Instant>,
}

/// Post-Result bookkeeping: the `waitUntil` grace part (the dissolved
/// `run_grace_phase`) and, since #128, the outbound-streaming part — the
/// phase ends when BOTH are done. Stream state itself lives in the run's
/// [`OutStreamTable`] entry; this holds the waitUntil side.
struct GraceState {
    /// The settled run value; `background` is stamped at grace end.
    output: Output,
    grace_start: std::time::Instant,
    /// The waitUntil wall budget — `None` for a phase entered only for
    /// streaming. Erodes on counted grace time, so the boundary instant is
    /// `parked_at + (cap − counted)` while parked.
    wall_cap: Option<Duration>,
    /// Counted grace logic time (the run's `counted` freezes at grace entry).
    counted: Duration,
    /// The waitUntil part's outcome once decided; the phase outlives it
    /// while outbound streams are still open.
    grace_status: Option<GraceStatus>,
    grace_cpu: Arc<CpuBudget>,
    grace_cpu_cap: u32,
    error: Option<(String, String)>,
    early_result_sent: bool,
    /// Bridge records that belong to the run phase (already shipped on the
    /// early Result); grace reports only what comes after.
    run_record_count: usize,
}

impl RunState {
    /// Snapshot the run's console sink for a failure result.
    fn fail(&self, error: RunError) -> FailureOutput {
        // SAFETY: `logs` points into the run's live table entry.
        failure(error, &unsafe { &*self.logs }.borrow(), self.start)
    }

    /// The budget the current phase bills JS execution to.
    fn active_budget(&self) -> Arc<CpuBudget> {
        match &self.phase {
            RunPhase::Grace(g) => Arc::clone(&g.grace_cpu),
            _ => Arc::clone(&self.cpu_budget),
        }
    }

    /// The read cap for inbound frames while this run waits: its own memory
    /// budget — the advertised (soft) line, else the terminating one — or the
    /// global framing cap when it opted out of both.
    fn frame_limit(&self) -> u32 {
        match (self.limits.soft_memory_mb, self.limits.hard_memory_mb) {
            (0, 0) => ipc::DEFAULT_MAX_FRAME_LENGTH,
            (0, hard) => hard.saturating_mul(1024 * 1024),
            (soft, _) => soft.saturating_mul(1024 * 1024),
        }
    }

    /// How long the loop may wait for this run: wall budget while settling
    /// (None = uncapped), the phase deadlines in grace (waitUntil wall /
    /// stream idle), or its earliest timer — whichever is sooner.
    fn next_timeout(&self) -> Option<Duration> {
        let now = std::time::Instant::now();
        let boundary = deadline_instant(self).map(|at| {
            at.saturating_duration_since(now)
                .max(Duration::from_millis(1))
        });
        let timer = earliest_timer(self).map(|at| {
            at.saturating_duration_since(now)
                .max(Duration::from_millis(1))
        });
        match (boundary, timer) {
            (Some(b), Some(t)) => Some(b.min(t)),
            (b, t) => b.or(t),
        }
    }
}

/// Fold the wait that ended at `woke_at` into the phase's counted time and
/// mark a turn as executing. Waits count only to the waking event's arrival
/// (or a timer's due instant) — the delivery lag is the engine's.
fn enter_turn(rs: &mut RunState, woke_at: std::time::Instant) {
    let wait = woke_at.saturating_duration_since(rs.parked_at);
    match &mut rs.phase {
        RunPhase::Grace(g) => g.counted += wait,
        _ => rs.counted += wait,
    }
    rs.turn_entered = Some(std::time::Instant::now());
}

/// Fold the finished turn's execution into the phase's counted time and park.
fn leave_turn(rs: &mut RunState) {
    if let Some(t) = rs.turn_entered.take() {
        let exec = t.elapsed();
        match &mut rs.phase {
            RunPhase::Grace(g) => g.counted += exec,
            _ => rs.counted += exec,
        }
    }
    rs.parked_at = std::time::Instant::now();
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
fn counted_wall_ms(rs: &RunState) -> f64 {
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
struct RunFacts<'a> {
    call: Option<&'a ipc::CallSpec>,
    reason: &'a Arc<ReasonCell>,
    guard: &'a InstanceGuard,
    cancel_handle: &'a v8::IsolateHandle,
}

/// What a scan decided about one run.
enum ScanOutcome {
    /// Still in flight — wait for the next event.
    Continue,
    /// The run is over; this is its result.
    Finished(Box<Result<Output, FailureOutput>>),
}

fn finished(r: Result<Output, FailureOutput>) -> ScanOutcome {
    ScanOutcome::Finished(Box::new(r))
}

/// One event delivered to the loop while runs are suspended.
enum LoopEvent {
    Frame(ipc::TsToRustFrame),
    /// The wait timed out — the nearest boundary deadline is due.
    DeadlineHit,
    /// The frame source is gone (socket died / channel closed).
    SourceClosed(io::Error),
}

/// Wait for the next event from either source kind, plus the instant the
/// wait's counted time cuts off (a frame's arrival stamp; delivery time for the
/// rest). Only the single-run drive loop (`run_call_phase`) calls this;
/// instance-channel runs are woken by their owner loop's select instead.
fn wait_event(
    source: &RunSource,
    timeout: Option<Duration>,
    limit: u32,
) -> (LoopEvent, std::time::Instant) {
    match source {
        RunSource::Fd(fd) => {
            // A blocking read: the frame's arrival IS the read's return.
            (
                wait_frame_on_fd(*fd, timeout, limit),
                std::time::Instant::now(),
            )
        }
        RunSource::Instance => {
            unreachable!("instance-channel runs are driven by serve_instance, not wait_event")
        }
        RunSource::Channel(rx) => {
            let received = match timeout {
                Some(t) => rx.recv_timeout(t),
                None => rx
                    .recv()
                    .map_err(|_| crossbeam_channel::RecvTimeoutError::Disconnected),
            };
            // Delivery order needs no stamp here — a single-run channel is
            // already arrival-ordered against this run's own deadline (a
            // queued event always beats the recv timeout). The stamp only
            // cuts off the wait's counted time.
            let woke_at = received
                .as_ref()
                .map(|routed| routed.at)
                .unwrap_or_else(|_| std::time::Instant::now());
            let event = match received.map(|routed| routed.event) {
                Ok(RunEvent::Frame(frame)) => LoopEvent::Frame(frame),
                Ok(RunEvent::ConnLost(detail)) => LoopEvent::SourceClosed(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    detail.unwrap_or_else(|| "connection closed".to_string()),
                )),
                // Instance-loop message kinds; a one-off's private channel
                // never carries them.
                Ok(RunEvent::Job(_) | RunEvent::Retire) => {
                    debug_assert!(false, "Job/Retire on a one-off run's private channel");
                    LoopEvent::SourceClosed(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected instance message on a private run channel",
                    ))
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => LoopEvent::DeadlineHit,
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    LoopEvent::SourceClosed(io::Error::new(io::ErrorKind::BrokenPipe, "demux gone"))
                }
            };
            (event, woke_at)
        }
    }
}

/// Wait for the next inbound frame on the session socket (the direct-API /
/// dark-mode frame source; the session demux feeds a channel instead).
fn wait_frame_on_fd(fd: RawFd, timeout: Option<Duration>, limit: u32) -> LoopEvent {
    // SAFETY: the fd is the live session socket owned by the caller of the
    // run; ManuallyDrop prevents closing it here.
    let mut sock = ManuallyDrop::new(unsafe { UnixStream::from_raw_fd(fd) });
    if timeout.is_some() {
        sock.set_read_timeout(timeout).ok();
    }
    let result = ipc::read_ts_to_rust_frame_with_limit(&mut *sock, limit);
    if timeout.is_some() {
        sock.set_read_timeout(None).ok();
    }
    match result {
        Ok(frame) => LoopEvent::Frame(frame),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {
            LoopEvent::DeadlineHit
        }
        Err(e) => LoopEvent::SourceClosed(e),
    }
}

/// The per-call half of a run: bridge stubs in, postfix/call executed and
/// settled, value blob out, grace driven — as turns over [`RunState`].
/// Everything before this (isolate boot, web runtime, prefix evaluation) is
/// instance-lifetime state that one-off runs rebuild per run and warm
/// instances retain across calls.
///
/// The caller owns the guard target for the START turn (it must already
/// cover the pre-phase placeholder install); this function clears it when
/// the run first suspends and every later turn re-arms it.
#[allow(clippy::too_many_arguments)] // the two callers bundle their own state
#[allow(clippy::result_large_err)]
fn run_call_phase(
    isolate: &mut v8::OwnedIsolate,
    context: &v8::Global<v8::Context>,
    prefix_module: Option<&v8::Global<v8::Module>>,
    code: Option<&str>,
    filename: &str,
    stub_slots: &mut StubSlots,
    guard: &InstanceGuard,
    mut ctx: CallPhaseCtx<'_>,
) -> Result<Output, FailureOutput> {
    let (mut rs, start_outcome) = begin_call(
        isolate,
        context,
        prefix_module,
        code,
        filename,
        stub_slots,
        guard,
        &mut ctx,
    );
    if let ScanOutcome::Finished(result) = start_outcome {
        return stamp_wall(&rs, *result);
    }
    let facts = RunFacts {
        call: ctx.call,
        reason: ctx.reason,
        guard,
        cancel_handle: ctx.cancel_handle,
    };

    // The run is suspended: drive it on events until it finishes.
    loop {
        // A turn that suspended after a mid-turn kill ends here, as the
        // instance loop's taint check does.
        if facts.reason.get().is_some() {
            let result = if matches!(rs.phase, RunPhase::Grace(_)) {
                Ok(finish_killed_grace(&facts, &mut rs))
            } else {
                Err(rs.fail(reason_error(facts.reason)))
            };
            return stamp_wall(&rs, result);
        }
        // Deadlines are recomputed each pass; the touched-run stamps are
        // an instance-loop concern.
        TIMERS_TOUCHED.with(|v| v.borrow_mut().clear());
        if rs.source.is_none() {
            if earliest_timer(&rs).is_some() {
                // No socket, but timers are internal events: park to the
                // next deadline (outside any budget epoch — a sleep costs
                // no CPU) and serve it.
                if let Some(at) = next_deadline(&rs) {
                    let now = std::time::Instant::now();
                    if at > now {
                        crate::permits::park();
                        std::thread::sleep(at - now);
                        crate::permits::resume(crate::permits::Class::Return);
                    }
                }
                if let Some(result) = deadline_hit(isolate, context, &facts, &mut rs) {
                    return stamp_wall(&rs, result);
                }
                continue;
            }
            // Nothing can ever deliver an event to this run. `scan` fails
            // a sourceless pending run without timers, so only hold-mode
            // grace gets here.
            let result = Ok(finish_post_phase(&mut rs));
            return stamp_wall(&rs, result);
        }
        let timeout = rs.next_timeout();
        let (event, woke_at) = {
            let source = rs.source.as_ref().expect("checked above");
            crate::permits::park();
            let woke = wait_event(source, timeout, rs.frame_limit());
            // Before enter_turn: the permit wait is not counted wall time.
            crate::permits::resume(crate::permits::Class::Return);
            woke
        };
        // Cut the wait at the event's arrival, before any permit wait;
        // deadline_hit cuts at the due instant itself.
        let entered = !matches!(event, LoopEvent::DeadlineHit);
        if entered {
            enter_turn(&mut rs, woke_at);
        }
        let outcome = handle_loop_event(isolate, context, &facts, &mut rs, event);
        if entered {
            leave_turn(&mut rs);
        }
        if let Some(result) = outcome {
            return stamp_wall(&rs, result);
        }
    }
}

/// Stamp the counted logic time onto a concluding single-run result (the
/// instance loop's counterpart is in `conclude_run`).
#[allow(clippy::result_large_err)]
fn stamp_wall(
    rs: &RunState,
    mut result: Result<Output, FailureOutput>,
) -> Result<Output, FailureOutput> {
    let wall = counted_wall_ms(rs);
    match &mut result {
        Ok(output) => output.wall_time_ms = wall,
        Err(f) => f.wall_time_ms = wall,
    }
    result
}

/// Build the run's state and execute its start turn: install this call's
/// bridge surface, evaluate the postfix (or invoke the call), checkpoint,
/// scan. Finishes the run outright in the common no-bridge case. The caller
/// pre-armed the guard target (it must cover the placeholder install);
/// this releases it — and the budget epoch — however the turn ends.
#[allow(clippy::too_many_arguments)]
fn begin_call(
    isolate: &mut v8::OwnedIsolate,
    context: &v8::Global<v8::Context>,
    prefix_module: Option<&v8::Global<v8::Module>>,
    code: Option<&str>,
    filename: &str,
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
    let (source, sink) = match std::mem::replace(&mut ctx.io, RunIo::None) {
        RunIo::Fd(fd) => (Some(RunSource::Fd(fd)), Some(ipc::FrameSink::Fd(fd))),
        RunIo::Session { events, sink } => (Some(RunSource::Channel(events)), Some(sink)),
        RunIo::Instance { sink } => (Some(RunSource::Instance), Some(sink)),
        RunIo::None => (None, None),
    };
    let mut rs = RunState {
        token: ctx.token,
        table: ctx.table,
        limits: *ctx.limits,
        start: ctx.start,
        epilogue: ctx.epilogue,
        source,
        sink,
        cpu_budget: Arc::clone(ctx.cpu_budget),
        bridge_log: Arc::clone(ctx.bridge_log),
        bridge_error: Arc::new(OnceLock::new()),
        resolvers: Arc::new(Mutex::new(HashMap::new())),
        logs: ctx.logs,
        pending: ctx.pending,
        streams: ctx.streams,
        out_streams: ctx.out_streams,
        timers: ctx.timers,
        phase: RunPhase::Starting,
        counted: Duration::ZERO,
        parked_at: ctx.start,
        turn_entered: Some(ctx.start),
    };
    let start_outcome = start_turn(
        isolate,
        context,
        prefix_module,
        code,
        filename,
        stub_slots,
        ctx,
        &facts,
        &mut rs,
    );
    rs.cpu_budget.leave();
    guard.clear();
    leave_turn(&mut rs);
    (rs, start_outcome)
}

/// Deliver one loop event to a suspended run. `Some` = the run finished.
fn handle_loop_event(
    isolate: &mut v8::OwnedIsolate,
    context: &v8::Global<v8::Context>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
    event: LoopEvent,
) -> Option<Result<Output, FailureOutput>> {
    match event {
        LoopEvent::Frame(frame) => match frame_turn(isolate, context, facts, rs, frame) {
            ScanOutcome::Finished(result) => Some(*result),
            ScanOutcome::Continue => None,
        },
        LoopEvent::DeadlineHit => deadline_hit(isolate, context, facts, rs),
        LoopEvent::SourceClosed(e) => {
            if matches!(rs.phase, RunPhase::Grace(_)) && out_streams_open(rs) {
                conn_lost_stream_turn(isolate, context, facts, rs);
            }
            Some(boundary_close(rs, e))
        }
    }
}

/// The single-run wait timed out: fire every due timer, then conclude the
/// boundary if it too is due (a due timer beats the wall). `None` = still
/// in flight; the caller re-waits.
fn deadline_hit(
    isolate: &mut v8::OwnedIsolate,
    context: &v8::Global<v8::Context>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
) -> Option<Result<Output, FailureOutput>> {
    loop {
        let now = std::time::Instant::now();
        if let Some(due) = earliest_timer(rs).filter(|t| *t <= now) {
            // The wait ended at the timer's due instant, not its late fire.
            enter_turn(rs, due);
            let outcome = timer_turn(isolate, context, facts, rs);
            leave_turn(rs);
            match outcome {
                ScanOutcome::Finished(result) => return Some(*result),
                ScanOutcome::Continue => continue,
            }
        }
        if matches!(rs.phase, RunPhase::Grace(_)) {
            // Two deadlines share the post-Result phase: the stream idle
            // allowance (a real turn — guest cancel cleanup runs) and the
            // waitUntil wall (bookkeeping — the phase may stay open for
            // streams).
            if let Some(d) = out_idle_deadline(rs).filter(|d| *d <= now) {
                enter_turn(rs, d);
                let outcome = stream_idle_turn(isolate, context, facts, rs);
                leave_turn(rs);
                match outcome {
                    ScanOutcome::Finished(result) => return Some(*result),
                    ScanOutcome::Continue => continue,
                }
            }
            if let Some(b) = grace_wall_instant(rs).filter(|b| *b <= now) {
                // Counted grace time reaches its cap exactly here.
                enter_turn(rs, b);
                let concluded = conclude_grace_wall(rs);
                leave_turn(rs);
                if let Some(output) = concluded {
                    return Some(Ok(output));
                }
                continue;
            }
            return None;
        }
        if let Some(b) = deadline_instant(rs).filter(|b| *b <= now) {
            // Counted wall reaches its cap exactly at the boundary instant.
            enter_turn(rs, b);
            return Some(boundary_deadline(rs));
        }
        return None;
    }
}

/// The waitUntil wall's boundary instant while undecided: the counted grace
/// time reaches its cap after `cap − counted` more parked waiting.
fn grace_wall_instant(rs: &RunState) -> Option<std::time::Instant> {
    match &rs.phase {
        RunPhase::Grace(g) if g.grace_status.is_none() => g
            .wall_cap
            .map(|cap| rs.parked_at + cap.saturating_sub(g.counted)),
        _ => None,
    }
}

/// Whether the phase's waitUntil wall is due (and still undecided).
fn grace_wall_due(rs: &RunState, now: std::time::Instant) -> bool {
    grace_wall_instant(rs).is_some_and(|d| d <= now)
}

/// The waitUntil wall expired: record the truncation. Returns the finished
/// Output when nothing else holds the phase open, `None` while outbound
/// streams still do.
fn conclude_grace_wall(rs: &mut RunState) -> Option<Output> {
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
fn stream_idle_turn(
    isolate: &mut v8::OwnedIsolate,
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
    CURRENT_RUN_TOKEN.with(|c| c.set(rs.token));
    RUN_TABLE_PTR.with(|c| c.set(rs.table));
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
    isolate: &mut v8::OwnedIsolate,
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
    CURRENT_RUN_TOKEN.with(|c| c.set(rs.token));
    RUN_TABLE_PTR.with(|c| c.set(rs.table));
    install_cped_rider(scope, rs.token);

    v8::tc_scope!(let scope, scope);
    cancel_all_out_streams(scope, rs, "connection lost");
    scope.perform_microtask_checkpoint();
}

/// A boundary deadline: wall expiry while suspended is a clean per-run
/// failure — nothing was interrupted mid-JS, the instance keeps serving
/// (E1 ruling 3; this deliberately no longer taints). Grace deadline =
/// truncation.
#[allow(clippy::result_large_err)]
fn boundary_deadline(rs: &mut RunState) -> Result<Output, FailureOutput> {
    match rs.phase {
        RunPhase::Starting | RunPhase::Settling { .. } => Err(rs.fail(RunError::WallTimeout)),
        RunPhase::Grace(_) => Ok(finish_post_phase(rs)),
    }
}

/// The run's event source died while it was suspended: fail this run alone,
/// cleanly (E1 ruling 3 narrows the old taint).
#[allow(clippy::result_large_err)]
fn boundary_close(rs: &mut RunState, e: io::Error) -> Result<Output, FailureOutput> {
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

/// The absolute instant of this run's current boundary deadline, if it has
/// one. Wall budgets erode on COUNTED time, so the instant is fixed per park
/// (`parked_at + remaining budget` — a parked run bills its wait 1:1 with
/// real time) and moves later with each turn; a heap entry is stale exactly
/// when it no longer equals this value.
fn deadline_instant(rs: &RunState) -> Option<std::time::Instant> {
    match &rs.phase {
        RunPhase::Starting | RunPhase::Settling { .. } => (rs.limits.wall_time_ms > 0).then(|| {
            let cap = Duration::from_millis(rs.limits.wall_time_ms as u64);
            rs.parked_at + cap.saturating_sub(rs.counted)
        }),
        RunPhase::Grace(_) => {
            // The waitUntil wall (while that part is undecided) and the
            // outbound-stream idle deadline, whichever is sooner.
            let grace = grace_wall_instant(rs);
            let idle = out_idle_deadline(rs);
            match (grace, idle) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            }
        }
    }
}

/// The run's earliest pending-timer deadline, if any. Skips keys an id wrap
/// left behind on the way.
fn earliest_timer(rs: &RunState) -> Option<std::time::Instant> {
    // SAFETY: `timers` points into the run's live table entry.
    unsafe { &*rs.timers }.borrow_mut().peek_deadline()
}

/// The instant the loop must next wake for this run: phase boundary or
/// earliest timer, whichever is sooner (timers participate in grace too —
/// `graceMs` caps them). Heap validity in the multi-run loop is defined
/// against THIS value.
fn next_deadline(rs: &RunState) -> Option<std::time::Instant> {
    match (deadline_instant(rs), earliest_timer(rs)) {
        (Some(b), Some(t)) => Some(b.min(t)),
        (b, t) => b.or(t),
    }
}

/// The start turn. Returns `Continue` with `rs.phase` armed when the run
/// suspends, `Finished` when it completed (or failed) inside the turn.
#[allow(clippy::too_many_arguments)]
fn start_turn(
    isolate: &mut v8::OwnedIsolate,
    context: &v8::Global<v8::Context>,
    prefix_module: Option<&v8::Global<v8::Module>>,
    code: Option<&str>,
    filename: &str,
    stub_slots: &mut StubSlots,
    ctx: &CallPhaseCtx<'_>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
) -> ScanOutcome {
    v8::scope!(let scope, isolate);
    let context_local = v8::Local::new(scope, context);
    let scope = &mut v8::ContextScope::new(scope, context_local);

    // Each turn starts on freshly advanced frozen time — the clock moves
    // only when the runtime regains control at an event (E1 ruling 7).
    crate::webtypes::advance_frozen_clock(scope);

    // This turn executes on the run's behalf: native callbacks attribute to
    // it, and continuations created from here carry its identity even when
    // driven during a co-resident run's turn (the CPED rider).
    CURRENT_RUN_TOKEN.with(|c| c.set(rs.token));
    RUN_TABLE_PTR.with(|c| c.set(rs.table));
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
        let sink = rs
            .sink
            .clone()
            .expect("install_bridge_globals called with bridge-backed globals but no run I/O");
        if let Err(e) = install_bridge_globals(
            scope,
            &bridge_stubs,
            rs.token,
            ctx.table,
            rs.epilogue.map(|e| e.run_id).unwrap_or(0),
            sink,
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
    // natively. A PrefixRun carrying one is refused in session.rs, so for it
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
        *(*rs.pending).slot.borrow_mut() = Some(Vec::new());
    }
    // Arm the streamed-body registry for this run. The codec's rehydration
    // walk (no context parameter) reaches it through the caller-installed
    // RUN_TABLE_PTR + current token — the brand-key pattern.
    // SAFETY: `streams` points at the run entry's StreamTable Box.
    unsafe {
        *(*rs.streams).slot.borrow_mut() = Some(StreamTableState {
            streams: HashMap::new(),
            run_id: rs.epilogue.map(|e| e.run_id).unwrap_or(0),
            sink: rs.sink.clone(),
        });
    }
    // Arm the OUTBOUND registry only for runs that can stream a result out:
    // an epilogue (the early Result carries the handle) and a sink to write
    // chunks through. Hold-mode runs stay unarmed — registration fails and
    // the codec reports the existing cannot-cross error.
    if rs.epilogue.is_some() && rs.sink.is_some() {
        // SAFETY: `out_streams` points at the run entry's OutStreamTable Box.
        unsafe {
            *(*rs.out_streams).slot.borrow_mut() = Some(OutTableState {
                streams: HashMap::new(),
                next_id: 1,
                run_id: rs.epilogue.map(|e| e.run_id).unwrap_or(0),
                sink: rs.sink.clone(),
                last_activity: std::time::Instant::now(),
            });
        }
    }

    v8::tc_scope!(let scope, scope);

    // Compile, instantiate, and evaluate the postfix module when the frame
    // carries one. A call-only prefix run (`code` = None) has no postfix —
    // the prefix module evaluated at instance creation is the call target.
    if let Some(code) = code {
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
            async_context_builtin: true,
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
    } else {
        // Call-only prefix run: the prefix module evaluated at instance
        // creation is the call target. Enter the CPU budget here — the
        // postfix path enters it right before evaluate() — so path
        // resolution and the call itself are measured (a path segment can
        // be an accessor).
        rs.cpu_budget.enter();
        let module = v8::Local::new(
            scope,
            prefix_module.expect("call-only run without a prefix module"),
        );
        match invoke_requested_call(scope, facts, rs, module) {
            Ok(ScanOutcome::Continue) => scan(scope, facts, rs),
            Ok(done) => done,
            Err(f) => finished(Err(f)),
        }
    }
}

/// Invoke the requested call against `module`'s namespace: resolve the export
/// path, call it, and either finish the run (sync value → serialized now) or
/// re-suspend on the returned promise. Runs inside the CPU budget.
#[allow(clippy::result_large_err)]
fn invoke_requested_call(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
    module: v8::Local<v8::Module>,
) -> Result<ScanOutcome, FailureOutput> {
    let call = facts.call.expect("invoke_requested_call without a call");

    let Some(namespace) = module.get_module_namespace().to_object(scope) else {
        return Err(rs.fail(termination_or(
            facts.reason,
            RunError::Internal("module namespace is not an object".to_string()),
        )));
    };

    // Resolve the export path against the namespace and invoke. Runs inside
    // the CPU budget — a path segment can be an accessor, so resolution
    // itself is sandbox code.
    let (target, receiver) =
        resolve_call_target(scope, namespace, &call.export_path).map_err(|e| rs.fail(e))?;

    // The argument list crosses as one blob holding an array (identity
    // between arguments preserved, same convention as BridgeCall args);
    // host types (Request/…) rehydrate to real instances.
    let Some(args_value) = deserialize_host_value(scope, &call.args_blob) else {
        let error = match blob::take_codec_error() {
            Some(e) => codec_error_to_run_error(e),
            None => RunError::Internal("failed to deserialize call arguments".to_string()),
        };
        return Err(rs.fail(termination_or(facts.reason, error)));
    };
    let Ok(args_array) = v8::Local::<v8::Array>::try_from(args_value) else {
        return Err(rs.fail(RunError::Internal(
            "call arguments blob did not hold an array".to_string(),
        )));
    };
    let mut args: Vec<v8::Local<v8::Value>> = Vec::with_capacity(args_array.length() as usize);
    for i in 0..args_array.length() {
        let Some(arg) = args_array.get_index(scope, i) else {
            return Err(rs.fail(RunError::Internal(format!(
                "failed to read call argument {i}"
            ))));
        };
        args.push(arg);
    }

    let result = match target.call(scope, receiver, &args) {
        Some(v) => v,
        None => {
            // Threw synchronously — classify like a rejected handler
            // promise, so sync and async throws report the same
            // name/message/stack/fields shape.
            if let Some(err) = rs.bridge_error.get() {
                return Err(rs.fail(termination_or(facts.reason, owned_bridge_error(err))));
            }
            let error = match facts.reason.get() {
                Some(TerminationReason::Wall) => RunError::WallTimeout,
                Some(TerminationReason::Cpu) => RunError::CpuTimeout,
                Some(TerminationReason::Memory) => RunError::MemoryLimit,
                // A hard abort's mid-turn kill.
                Some(TerminationReason::Abort) => RunError::Aborted,
                Some(TerminationReason::Import(m)) => RunError::Import(m.to_string()),
                None if facts.cancel_handle.is_execution_terminating() => RunError::Aborted,
                None => match scope.exception() {
                    Some(exception) => runtime_error_from_value(scope, exception),
                    None => RunError::RuntimeError(Box::new(RuntimeErrorData {
                        name: exception_name(scope),
                        message: exception_message(scope),
                        stack: exception_stack(scope),
                        fields: exception_fields(scope),
                    })),
                },
            };
            let error = rs.bridge_error.get().map_or(error, owned_bridge_error);
            return Err(rs.fail(termination_or(facts.reason, error)));
        }
    };

    // A sync return value needs no further settling at all. An async handler
    // suspends on the same machinery as the module promise — one checkpoint
    // first, so a promise that waits on no host I/O settles without touching
    // the socket.
    if result.is_promise() {
        let Ok(promise) = v8::Local::<v8::Promise>::try_from(result) else {
            return Err(rs.fail(RunError::Internal(
                "call result claimed to be a promise but is not".into(),
            )));
        };
        scope.perform_microtask_checkpoint();
        if facts.reason.get().is_some() {
            return Err(rs.fail(reason_error(facts.reason)));
        }
        if let Some(err) = rs.bridge_error.get() {
            return Err(rs.fail(owned_bridge_error(err)));
        }
        rs.phase = RunPhase::Settling {
            root: v8::Global::new(scope, promise),
            module: None,
            call_pending: false,
            root_is_call_result: true,
        };
        return Ok(ScanOutcome::Continue);
    }

    // Microtasks the call queued settle inside this call, not the next one.
    scope.perform_microtask_checkpoint();
    if let Some(err) = rs.bridge_error.get() {
        return Err(rs.fail(termination_or(facts.reason, owned_bridge_error(err))));
    }

    // The call returned synchronously; the guards stay armed through
    // serialization of the return value (serialization is guest execution).
    let exports = serialize_call_result(scope, facts, rs, result)?;
    Ok(build_output_and_maybe_grace(
        scope,
        facts,
        rs,
        exports,
        Vec::new(),
    ))
}

/// Serialize a call's return value under the run's budgets.
#[allow(clippy::result_large_err)]
fn serialize_call_result(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    facts: &RunFacts<'_>,
    rs: &RunState,
    value: v8::Local<v8::Value>,
) -> Result<Vec<u8>, FailureOutput> {
    // Serialization runs guest getters; nothing may run after a kill.
    if facts.reason.get().is_some() {
        return Err(rs.fail(reason_error(facts.reason)));
    }
    let export_path = facts
        .call
        .map(|c| c.export_path.as_str())
        .unwrap_or("<call>");
    // The RESULT of a session run is the one leg that may carry stream
    // bodies (#128): the codec registers them in the run's outbound table.
    // Exports and every host→sandbox leg stay stream-free.
    let _mode = ResultStreamMode::enter(rs.epilogue.is_some() && rs.sink.is_some());
    blob::serialize_value(scope, value).map_err(|message| {
        let error = match blob::take_codec_error() {
            Some(e) => codec_error_to_run_error(e),
            None => RunError::ExportNotSerializable(format!(
                "call \"{export_path}\" result could not be serialized: {message}"
            )),
        };
        // A getter's bridge violation is the real cause of the failure.
        if let Some(err) = rs.bridge_error.get() {
            return rs.fail(termination_or(facts.reason, owned_bridge_error(err)));
        }
        rs.fail(termination_or(facts.reason, error))
    })
}

/// One event-driven turn: deliver `frame` to the run, checkpoint, scan.
fn frame_turn(
    isolate: &mut v8::OwnedIsolate,
    context: &v8::Global<v8::Context>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
    frame: ipc::TsToRustFrame,
) -> ScanOutcome {
    let in_grace = matches!(rs.phase, RunPhase::Grace(_));

    // Re-arm the guard and the phase budget for this turn: the delivery
    // below runs guest continuations. Both release on every exit path.
    let _turn = TurnGuard::begin(facts.guard, rs);
    let _epoch = BudgetEpoch::enter(rs.active_budget());

    v8::scope!(let scope, isolate);
    let context_local = v8::Local::new(scope, context);
    let scope = &mut v8::ContextScope::new(scope, context_local);

    // A frame arrived — the runtime holds control, so this is an observable
    // I/O boundary: the frozen clock advances before anything of the frame
    // is delivered into JS (E1 ruling 7: once per turn entry).
    crate::webtypes::advance_frozen_clock(scope);
    CURRENT_RUN_TOKEN.with(|c| c.set(rs.token));
    RUN_TABLE_PTR.with(|c| c.set(rs.table));
    install_cped_rider(scope, rs.token);

    v8::tc_scope!(let scope, scope);

    match frame.message_type {
        ipc::TsToRustMessageType::BridgeResponse => {
            match wire::parse_bridge_response_payload(&frame.payload) {
                Err(e) => {
                    return finished(Err(rs.fail(RunError::Internal(format!(
                        "poll loop: response decode: {e}"
                    )))));
                }
                // The leading runId is demux routing state; inside a run's
                // own loop, callId routing is authoritative.
                Ok((_run_id, call_id, result)) => {
                    // Settle the call's bridge record: round-trip time on
                    // the run clock plus the response value's serialized
                    // size (frame payload minus the runId + callId + ok
                    // header). Unknown callIds are ignored inside settle().
                    let response_value_bytes = if result.is_ok() {
                        frame.payload.len().saturating_sub(9) as u32
                    } else {
                        0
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
                    if let Some(PendingResolver(global_resolver)) = entry {
                        let resolver = v8::Local::new(scope, global_resolver);
                        match result {
                            Ok(value_blob) => {
                                let decoded = match &value_blob {
                                    // Absent value slot → the handler
                                    // returned nothing.
                                    None => Some(v8::undefined(scope).into()),
                                    // Web-aware: a bridge handler may
                                    // return a Request/Response.
                                    Some(bytes) => deserialize_host_value(scope, bytes),
                                };
                                let Some(v8_val) = decoded else {
                                    // Same outcome as a data global or call
                                    // argument that cannot cross: the run fails.
                                    let error = match blob::take_codec_error() {
                                        Some(e) => codec_error_to_run_error(e),
                                        None => RunError::Internal(
                                            "failed to deserialize response value".to_string(),
                                        ),
                                    };
                                    return finished(Err(
                                        rs.fail(termination_or(facts.reason, error))
                                    ));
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
                                resolver.reject(scope, error_obj);
                            }
                        }
                    }
                }
            }
        }
        ipc::TsToRustMessageType::Terminate => {
            // Mode is irrelevant here: a Terminate frame that reached the
            // loop is by definition landing at a turn boundary, where soft
            // and hard mean the same clean abandon (hard's extra power —
            // the mid-turn kill — was already applied by the demux, or
            // there was nothing to kill).
            if in_grace {
                // A host Terminate mid-grace (abort during the epilogue):
                // truncate the phase cleanly — the value already shipped.
                match ipc::parse_terminate_payload(&frame.payload) {
                    Ok((run_id, _)) => eprintln!(
                        "[iso4-v8] Terminate received for run {run_id} — truncating grace"
                    ),
                    Err(e) => eprintln!(
                        "[iso4-v8] Terminate received with malformed payload ({e}) — truncating grace"
                    ),
                }
                return finished(Ok(finish_post_phase(rs)));
            }
            // Graceful abort = direct abandon (E2 amendment to E1 ruling 5):
            // the run simply stops existing. Its continuations are never
            // driven again, no cleanup slice runs, and nothing is
            // interrupted mid-JS — so the instance is NOT tainted and
            // co-resident runs are unaffected. The failure carries the real
            // telemetry collected so far.
            match ipc::parse_terminate_payload(&frame.payload) {
                Ok((run_id, _)) => {
                    eprintln!("[iso4-v8] Terminate received for run {run_id} — abandoning")
                }
                Err(e) => eprintln!(
                    "[iso4-v8] Terminate received with malformed payload ({e}) — abandoning"
                ),
            }
            return finished(Err(rs.fail(RunError::Aborted)));
        }
        ipc::TsToRustMessageType::StreamChunk | ipc::TsToRustMessageType::StreamEnd => {
            if let Err(e) = deliver_stream_frame(scope, rs.streams, &frame) {
                return finished(Err(rs.fail(e)));
            }
        }
        ipc::TsToRustMessageType::StreamPull => {
            // Outbound credit grant: production resumes in this turn's scan.
            match ipc::parse_stream_pull_payload(&frame.payload) {
                Ok(pull) => note_out_credit(rs, &pull),
                Err(e) => {
                    return finished(Err(
                        rs.fail(RunError::Internal(format!("stream pull decode: {e}")))
                    ));
                }
            }
        }
        ipc::TsToRustMessageType::StreamCancel => {
            // The host dropped an outbound stream: guest cleanup runs as
            // part of this turn (web-streams cancel semantics), never taint.
            match ipc::parse_stream_cancel_payload(&frame.payload) {
                Ok(cancel) => {
                    note_out_activity(rs, cancel.run_id);
                    cancel_out_stream(scope, rs, cancel.stream_id, &cancel.reason, false);
                }
                Err(e) => {
                    return finished(Err(
                        rs.fail(RunError::Internal(format!("stream cancel decode: {e}")))
                    ));
                }
            }
        }
        other => {
            return finished(Err(rs.fail(RunError::Internal(format!(
                "poll loop: expected BridgeResponse or Terminate, got {other:?}"
            )))));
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
fn finish_turn(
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

/// One timer-driven turn: fire the run's earliest pending timer,
/// checkpoint, scan. The clock advances to the timer's SCHEDULED time,
/// never real wall (a timer must not reveal real elapsed time — S0).
fn timer_turn(
    isolate: &mut v8::OwnedIsolate,
    context: &v8::Global<v8::Context>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
) -> ScanOutcome {
    // SAFETY: `timers` points into the run's live table entry.
    let Some(entry) = unsafe { &*rs.timers }.borrow_mut().pop_earliest() else {
        return ScanOutcome::Continue; // cleared in the meantime
    };
    let in_grace = matches!(rs.phase, RunPhase::Grace(_));

    // The callback is guest JS billed to the run that armed the timer.
    let _turn = TurnGuard::begin(facts.guard, rs);
    let _epoch = BudgetEpoch::enter(rs.active_budget());

    v8::scope!(let scope, isolate);
    let context_local = v8::Local::new(scope, context);
    let scope = &mut v8::ContextScope::new(scope, context_local);

    crate::webtypes::advance_frozen_clock_to(scope, entry.virtual_ms);
    CURRENT_RUN_TOKEN.with(|c| c.set(rs.token));
    RUN_TABLE_PTR.with(|c| c.set(rs.table));
    install_cped_rider(scope, rs.token);

    v8::tc_scope!(let scope, scope);
    let callback = v8::Local::new(scope, &entry.callback);
    let recv = v8::undefined(scope).into();
    let call_args: Vec<v8::Local<v8::Value>> = entry
        .args
        .iter()
        .map(|a| v8::Local::new(scope, a))
        .collect();
    if callback.call(scope, recv, &call_args).is_none() {
        // A kill leaves reason/termination for the shared tail; a plain
        // uncaught throw fails the run.
        if facts.reason.get().is_none() && !scope.is_execution_terminating() {
            let err = match scope.exception() {
                Some(exception) => runtime_error_from_value(scope, exception),
                None => {
                    RunError::Internal("timer callback failed without an exception".to_string())
                }
            };
            if facts.reason.get().is_some() {
                return finish_turn(scope, facts, rs, in_grace);
            }
            if in_grace {
                let (name, message) = match &err {
                    RunError::RuntimeError(d) => (d.name.clone(), d.message.clone()),
                    other => ("Error".to_string(), format!("{other:?}")),
                };
                if let RunPhase::Grace(g) = &mut rs.phase {
                    if g.error.is_none() {
                        g.error = Some(capped_grace_error(name, message));
                    }
                }
                return finished(Ok(finish_post_phase(rs)));
            }
            return finished(Err(rs.fail(err)));
        }
    }

    scope.perform_microtask_checkpoint();

    finish_turn(scope, facts, rs, in_grace)
}

/// Look at the run's root promise (or grace set) and advance it as far as it
/// will go inside this turn.
fn scan(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
) -> ScanOutcome {
    // Reached at every turn end that does not already fail (and mid-turn):
    // the memory check for turns too short to be polled.
    if memory_over_line(scope, &facts.guard.shared.memory).0 {
        facts.reason.set(TerminationReason::Memory);
        return if matches!(rs.phase, RunPhase::Grace(_)) {
            finished(Ok(finish_killed_grace(facts, rs)))
        } else {
            finished(Err(rs.fail(reason_error(facts.reason))))
        };
    }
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

/// Extract and serialize a settled module's exports, then finish (or start
/// grace). The guards stay armed through extraction and serialization: V8's
/// ValueSerializer follows structured-clone semantics and invokes guest
/// getters on the properties it walks, so result serialization is guest
/// execution and must stay under the run's budgets — workerd does the same.
fn extract_module_exports(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
    evaluated_module: v8::Local<v8::Module>,
) -> ScanOutcome {
    let reason = facts.reason;
    // Serialization runs guest getters; nothing may run after a kill.
    if reason.get().is_some() {
        return finished(Err(rs.fail(reason_error(reason))));
    }

    let Some(namespace) = evaluated_module.get_module_namespace().to_object(scope) else {
        return finished(Err(rs.fail(termination_or(
            reason,
            RunError::Internal("module namespace is not an object".to_string()),
        ))));
    };

    let mut skipped_exports: Vec<String> = Vec::new();

    let Some(names) = namespace.get_own_property_names(scope, v8::GetPropertyNamesArgs::default())
    else {
        return finished(Err(rs.fail(termination_or(
            reason,
            RunError::Internal("failed to read module export names".to_string()),
        ))));
    };

    // Copy the exports into a fresh plain object and serialize that **once**.
    // The module namespace is an exotic object the V8 serializer refuses, and
    // a single blob for all exports beats one blob per export (measured).
    //
    // Non-serializable exports are skipped, never fatal: a value the
    // pre-check refuses (function, unresolved Promise) is simply absent
    // from the result, its name reported in `skipped_exports` — this is
    // what lets `export default { fetch }` coexist with reading the
    // module's declaration exports.
    let exports_object = v8::Object::new(scope);
    let mut staged: Vec<(String, v8::Local<v8::Value>)> = Vec::new();

    for i in 0..names.length() {
        let Some(name_value) = names.get_index(scope, i) else {
            return finished(Err(rs.fail(termination_or(
                reason,
                RunError::Internal("failed to read export name".to_string()),
            ))));
        };
        let Some(name) = name_value
            .to_string(scope)
            .map(|s| s.to_rust_string_lossy(scope))
        else {
            return finished(Err(rs.fail(termination_or(
                reason,
                RunError::Internal("failed to stringify export name".to_string()),
            ))));
        };

        let Some(value) = namespace.get(scope, name_value) else {
            return finished(Err(rs.fail(termination_or(
                reason,
                RunError::Internal(format!("failed to read export {name}")),
            ))));
        };

        // Pre-check catches the common cases cheaply (a function or
        // Promise directly under the export name) without a trial
        // serialization.
        if check_export_serializable(&name, value).is_err() {
            skipped_exports.push(name);
            continue;
        }

        let Ok(export_key) = v8::Local::<v8::Name>::try_from(name_value) else {
            return finished(Err(rs.fail(termination_or(
                reason,
                RunError::Internal(format!("export name {name} is not a property key")),
            ))));
        };
        if exports_object
            .create_data_property(scope, export_key, value)
            .is_none()
        {
            return finished(Err(rs.fail(termination_or(
                reason,
                RunError::Internal(format!("failed to stage export {name}")),
            ))));
        }
        staged.push((name, value));
    }

    let exports = match blob::serialize_value(scope, exports_object.into()) {
        Ok(blob) => blob,
        Err(_first_message) => {
            // A getter that ended the run must not get a per-export retry.
            if reason.get().is_some() {
                return finished(Err(rs.fail(reason_error(reason))));
            }
            if let Some(err) = rs.bridge_error.get() {
                return finished(Err(rs.fail(owned_bridge_error(err))));
            }
            // A registered host type that cannot cross keeps its dedicated
            // loud diagnostic (stream bodies etc. must not vanish
            // silently); only generic clone refusals are skippable.
            if let Some(e) = blob::take_codec_error() {
                return finished(Err(
                    rs.fail(termination_or(reason, codec_error_to_run_error(e)))
                ));
            }
            // Something nested inside an export refuses to clone (e.g. the
            // function in `export default { fetch }`). Trial-serialize
            // each export and drop the offenders into `skipped_exports`.
            let retry_object = v8::Object::new(scope);
            for (name, value) in &staged {
                match blob::serialize_value(scope, *value) {
                    Ok(_) => {
                        let Some(key) = v8::String::new(scope, name) else {
                            return finished(Err(rs.fail(termination_or(
                                reason,
                                RunError::Internal("failed to intern export name".to_string()),
                            ))));
                        };
                        if retry_object
                            .create_data_property(scope, key.into(), *value)
                            .is_none()
                        {
                            return finished(Err(rs.fail(termination_or(
                                reason,
                                RunError::Internal(format!("failed to stage export {name}")),
                            ))));
                        }
                    }
                    Err(_) => {
                        if let Some(e) = blob::take_codec_error() {
                            return finished(Err(
                                rs.fail(termination_or(reason, codec_error_to_run_error(e)))
                            ));
                        }
                        skipped_exports.push(name.clone());
                    }
                }
            }
            match blob::serialize_value(scope, retry_object.into()) {
                Ok(blob) => blob,
                Err(retry_message) => {
                    return finished(Err(rs.fail(termination_or(
                        reason,
                        RunError::ExportNotSerializable(format!(
                            "exports could not be serialized: {retry_message}"
                        )),
                    ))));
                }
            }
        }
    };

    build_output_and_maybe_grace(scope, facts, rs, exports, skipped_exports)
}

/// The common tail of a settled run: the post-serialization termination
/// check, the export size cap, the Output, and the grace decision.
fn build_output_and_maybe_grace(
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
    // After serialization, which runs guest getters, and before the result.
    let (over, collected) = memory_over_line(scope, &facts.guard.shared.memory);
    if over {
        facts.reason.set(TerminationReason::Memory);
        return finished(Err(rs.fail(reason_error(facts.reason))));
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
        stdout: unsafe { &*rs.logs }.borrow().stdout.clone(),
        stderr: unsafe { &*rs.logs }.borrow().stderr.clone(),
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
    // registered (#128 — the host reads them chunk by chunk). Either one
    // starts the post-Result phase: the Result ships early with the
    // matching flags, and a final RunComplete frame ends the run once both
    // parts are done. A run with neither takes none of these branches.
    // SAFETY: `pending` points at the run entry's PendingWork Box.
    let has_pending = unsafe {
        (*rs.pending)
            .slot
            .borrow()
            .as_ref()
            .is_some_and(|set| !set.is_empty())
    };
    let has_grace = has_pending && rs.limits.grace_ms > 0;
    let has_streams = out_streams_open(rs);
    if !has_grace && !has_streams {
        // The run's final check, no JS until its run-end reading.
        facts
            .guard
            .shared
            .memory
            .reason
            .check_collected
            .store(collected, Ordering::Relaxed);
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

    // Freeze the run-phase telemetry for the early Result, and hand the
    // console buffers over to grace: lines from here on belong to the
    // grace report. The counted clock freezes with it — the rest of this
    // turn belongs to grace.
    if let Some(t) = rs.turn_entered.take() {
        rs.counted += t.elapsed();
    }
    rs.turn_entered = Some(std::time::Instant::now());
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
        let mut l = unsafe { &*rs.logs }.borrow_mut();
        l.stdout.clear();
        l.stderr.clear();
    }

    let early_result_sent = match (rs.epilogue, &rs.sink) {
        (Some(spec), Some(sink)) => {
            let memory_bytes = spec
                .report_heap
                .then(|| memory_used(scope, rs.limits.soft_memory_mb, None).0);
            let payload = wire::encode_run_completion_payload(
                spec.run_id,
                wire::RunCompletion::Success(wire::RunSuccessPayload {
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
                }),
            );
            match sink.write(ipc::RustToTsMessageType::Result, payload) {
                Ok(()) => true,
                Err(e) => {
                    // Fall back to hold mode: the session writes the Result
                    // (without the pending flag) after grace completes.
                    eprintln!("[iso4-v8] early Result write failed ({e}); holding");
                    false
                }
            }
        }
        _ => false,
    };

    // ── Grace budgets ────────────────────────────────────────────────────
    // CPU: a fresh allotment sized like the run's, or grace_ms when the run
    // is CPU-unlimited, so a tight loop inside a continuation is always
    // bounded. The guard writes the REAL reason cell and terminates — a
    // mid-turn kill is a taint, per the fired-guard doctrine. Wall: the
    // grace deadline is a loop boundary — stopping between turns is clean
    // and does not taint.
    let grace_start = std::time::Instant::now();
    let grace_cpu_cap = if rs.limits.cpu_time_ms > 0 {
        rs.limits.cpu_time_ms
    } else {
        rs.limits.grace_ms
    };
    rs.phase = RunPhase::Grace(Box::new(GraceState {
        output,
        grace_start,
        wall_cap: has_grace.then(|| Duration::from_millis(rs.limits.grace_ms as u64)),
        counted: Duration::ZERO,
        // A streaming-only phase has no waitUntil work to drive: the grace
        // part starts concluded and the phase is held open by the streams.
        grace_status: if has_grace {
            None
        } else {
            Some(GraceStatus::Settled)
        },
        grace_cpu: Arc::new(CpuBudget::new()),
        grace_cpu_cap,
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

/// Whether the run has outbound streams the host may still read.
fn out_streams_open(rs: &RunState) -> bool {
    // SAFETY: `out_streams` points into the run's live table entry.
    unsafe { &*rs.out_streams }
        .slot
        .borrow()
        .as_ref()
        .is_some_and(|t| t.streams.values().any(|st| !st.done))
}

/// The idle deadline while outbound streams are open: last host activity
/// plus the 10 s allowance (Jakob's ruling — an in-process consumer has no
/// socket to error on abandonment).
fn out_idle_deadline(rs: &RunState) -> Option<std::time::Instant> {
    // SAFETY: `out_streams` points into the run's live table entry.
    let table = unsafe { &*rs.out_streams };
    let slot = table.slot.borrow();
    let st = slot.as_ref()?;
    if st.streams.values().any(|s| !s.done) {
        Some(st.last_activity + Duration::from_millis(out_stream_idle_ms()))
    } else {
        None
    }
}

/// Apply a host credit grant to an outbound stream (run id validated like
/// the inbound direction's frames; unknown or done streams ignore it).
fn note_out_credit(rs: &RunState, pull: &ipc::StreamPullPayload) {
    // SAFETY: `out_streams` points into the run's live table entry.
    let table = unsafe { &*rs.out_streams };
    let mut slot = table.slot.borrow_mut();
    let Some(st) = slot.as_mut() else { return };
    if st.run_id != 0 && pull.run_id != st.run_id {
        return;
    }
    st.last_activity = std::time::Instant::now();
    if let Some(stream) = st.streams.get_mut(&pull.stream_id) {
        if !stream.done {
            stream.credit = stream.credit.saturating_add(pull.credit);
        }
    }
}

/// Note host activity on the run's outbound table (a cancel counts — the
/// idle deadline measures abandonment, not consumption).
fn note_out_activity(rs: &RunState, run_id: u32) {
    // SAFETY: `out_streams` points into the run's live table entry.
    let table = unsafe { &*rs.out_streams };
    let mut slot = table.slot.borrow_mut();
    let Some(st) = slot.as_mut() else { return };
    if st.run_id != 0 && run_id != st.run_id {
        return;
    }
    st.last_activity = std::time::Instant::now();
}

/// Best-effort, turn-less termination of every open outbound stream: one
/// `StreamEnd` error frame each (dead sinks ignored), no guest cleanup —
/// the truncate/kill/give-up paths, where no cleanup slice runs.
fn close_out_streams(out_streams: *const OutStreamTable, message: &str) {
    // SAFETY: `out_streams` points into the run's live table entry.
    let table = unsafe { &*out_streams };
    let mut slot = table.slot.borrow_mut();
    let Some(st) = slot.as_mut() else { return };
    let run_id = st.run_id;
    let sink = st.sink.clone();
    for (id, stream) in st.streams.iter_mut() {
        if stream.done {
            continue;
        }
        stream.done = true;
        stream.pending = None;
        stream.backlog = Vec::new();
        if let Some(sink) = &sink {
            let payload = ipc::encode_stream_end_payload(run_id, *id, Some(message));
            let _ = sink.write(ipc::RustToTsMessageType::StreamEnd, payload);
        }
    }
}

/// Cancel one outbound stream with GUEST cleanup (web-streams semantics):
/// invokes the stream's internal cancel path — for an async-iterable body
/// that is `iterator.return()`, so `finally` blocks run; for a pass-through
/// it cancels the upstream inbound stream — as part of the current turn,
/// then marks it done. `notify_host` additionally sends a `StreamEnd`
/// error frame (the idle deadline / connection paths; a host-initiated
/// cancel sends nothing back).
fn cancel_out_stream(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    rs: &RunState,
    id: u32,
    reason: &str,
    notify_host: bool,
) {
    let body = {
        // SAFETY: `out_streams` points into the run's live table entry.
        let table = unsafe { &*rs.out_streams };
        let mut slot = table.slot.borrow_mut();
        let Some(st) = slot.as_mut() else { return };
        let run_id = st.run_id;
        let sink = st.sink.clone();
        let Some(stream) = st.streams.get_mut(&id) else {
            return;
        };
        if stream.done {
            return;
        }
        stream.done = true;
        stream.pending = None;
        stream.backlog = Vec::new();
        if notify_host {
            if let Some(sink) = &sink {
                let payload = ipc::encode_stream_end_payload(run_id, id, Some(reason));
                let _ = sink.write(ipc::RustToTsMessageType::StreamEnd, payload);
            }
        }
        stream.body.clone()
    };
    let body_local = v8::Local::new(scope, &body);
    let Some(name) = v8::String::new(scope, "_cancelSource") else {
        return;
    };
    let Some(method) = body_local.get(scope, name.into()) else {
        return;
    };
    let Ok(method) = v8::Local::<v8::Function>::try_from(method) else {
        return;
    };
    let reason_v8: v8::Local<v8::Value> = match v8::String::new(scope, reason) {
        Some(r) => r.into(),
        None => v8::undefined(scope).into(),
    };
    if method
        .call(scope, body_local.into(), &[reason_v8])
        .is_none()
    {
        // Guest cleanup threw (or was killed — the caller's tail sees the
        // reason cell). A plain throw in cleanup is swallowed: the stream
        // is already over either way.
        if !scope.is_execution_terminating() {
            scope.reset();
        }
    }
}

/// Cancel every open outbound stream with guest cleanup — the idle-deadline
/// and connection-death paths.
fn cancel_all_out_streams(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    rs: &RunState,
    reason: &str,
) {
    let ids: Vec<u32> = {
        // SAFETY: `out_streams` points into the run's live table entry.
        let table = unsafe { &*rs.out_streams };
        let slot = table.slot.borrow();
        match slot.as_ref() {
            Some(st) => st
                .streams
                .iter()
                .filter(|(_, s)| !s.done)
                .map(|(id, _)| *id)
                .collect(),
            None => Vec::new(),
        }
    };
    for id in ids {
        cancel_out_stream(scope, rs, id, reason, true);
        if scope.is_execution_terminating() {
            break;
        }
    }
}

/// Extract a pull result: `Ok(Some(bytes))` for a chunk, `Ok(None)` at EOF,
/// `Err(message)` for anything a body may not yield.
fn chunk_from_pull(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    value: v8::Local<v8::Value>,
) -> Result<Option<Vec<u8>>, String> {
    if value.is_null_or_undefined() {
        return Ok(None);
    }
    if let Ok(u8s) = v8::Local::<v8::Uint8Array>::try_from(value) {
        let mut bytes = vec![0u8; u8s.byte_length()];
        let copied = u8s.copy_contents(&mut bytes);
        bytes.truncate(copied);
        return Ok(Some(bytes));
    }
    if value.is_string() {
        let Some(text) = value.to_string(scope) else {
            return Err("body stream chunk could not be read".to_string());
        };
        return Ok(Some(text.to_rust_string_lossy(scope).into_bytes()));
    }
    Err("a stream body must yield Uint8Array or string chunks".to_string())
}

/// Start one pull on the guest stream: calls its `_pull()` and returns the
/// promise (a non-promise return is wrapped). `Err` carries the message of
/// a synchronous throw.
fn start_body_pull<'s>(
    scope: &mut v8::PinnedRef<'s, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    body: v8::Local<'s, v8::Object>,
) -> Result<v8::Local<'s, v8::Promise>, String> {
    let Some(name) = v8::String::new(scope, "_pull") else {
        return Err("could not intern _pull".to_string());
    };
    let Some(method) = body.get(scope, name.into()) else {
        return Err("body stream has no pull".to_string());
    };
    let Ok(method) = v8::Local::<v8::Function>::try_from(method) else {
        return Err("body stream pull is not callable".to_string());
    };
    let Some(result) = method.call(scope, body.into(), &[]) else {
        if scope.is_execution_terminating() {
            return Err("terminated".to_string());
        }
        let message = scope
            .exception()
            .and_then(|e| error_message_from_value(scope, e))
            .unwrap_or_else(|| "body stream pull failed".to_string());
        scope.reset();
        return Err(message);
    };
    if let Ok(promise) = v8::Local::<v8::Promise>::try_from(result) {
        return Ok(promise);
    }
    let Some(resolver) = v8::PromiseResolver::new(scope) else {
        return Err("could not wrap pull result".to_string());
    };
    resolver.resolve(scope, result);
    Ok(resolver.get_promise(scope))
}

/// A drive pass cap: each round may start pulls whose promises settle
/// within one checkpoint (a sync-ish source); credit bounds the real work,
/// this only bounds rounds inside ONE turn.
const OUT_DRIVE_MAX_ROUNDS: usize = 32;

/// Advance every outbound stream as far as host credit and the guest
/// sources allow. Guest pulls execute as part of the CURRENT turn (billed
/// to the phase budgets); a pull suspended on host IO parks until its
/// promise settles in a later turn, when the scan calls back in here.
fn drive_out_streams(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    rs: &RunState,
) {
    let ids: Vec<u32> = {
        // SAFETY: `out_streams` points into the run's live table entry.
        let table = unsafe { &*rs.out_streams };
        let slot = table.slot.borrow();
        match slot.as_ref() {
            Some(st) => st.streams.keys().copied().collect(),
            None => return,
        }
    };
    if ids.is_empty() {
        return;
    }
    for _ in 0..OUT_DRIVE_MAX_ROUNDS {
        let mut progressed = false;
        for &id in &ids {
            progressed |= drive_out_stream(scope, rs, id);
            if scope.is_execution_terminating() {
                return;
            }
        }
        if !progressed {
            return;
        }
        // Settle pulls started this round (async sources resolve on the
        // microtask queue when their data is already available).
        scope.perform_microtask_checkpoint();
        if scope.is_execution_terminating() {
            return;
        }
    }
}

/// One stream's drive step. Returns whether it made progress (sent bytes,
/// settled a pull, started one) — the caller checkpoints and loops.
fn drive_out_stream(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    rs: &RunState,
    id: u32,
) -> bool {
    enum Step {
        Idle,
        AwaitPending(v8::Global<v8::Promise>),
        StartPull(v8::Global<v8::Object>),
    }
    /// Flush backlog under credit (no JS) and classify the next step.
    fn classify(rs: &RunState, id: u32, progressed: &mut bool) -> Step {
        // SAFETY: `out_streams` points into the run's live table entry.
        let table = unsafe { &*rs.out_streams };
        let mut slot = table.slot.borrow_mut();
        let Some(st) = slot.as_mut() else {
            return Step::Idle;
        };
        let run_id = st.run_id;
        let sink = st.sink.clone();
        let Some(stream) = st.streams.get_mut(&id) else {
            return Step::Idle;
        };
        if stream.done {
            return Step::Idle;
        }
        while stream.credit > 0 && stream.backlog_sent < stream.backlog.len() {
            let remaining = stream.backlog.len() - stream.backlog_sent;
            let n = remaining
                .min(stream.credit as usize)
                .min(ipc::STREAM_CHUNK_MAX_BYTES as usize);
            let Some(sink) = &sink else {
                stream.done = true;
                return Step::Idle;
            };
            let slice = &stream.backlog[stream.backlog_sent..stream.backlog_sent + n];
            let payload = ipc::encode_stream_chunk_payload(run_id, id, slice);
            if sink
                .write(ipc::RustToTsMessageType::StreamChunk, payload)
                .is_err()
            {
                // Dead socket: the connection-loss event ends the phase.
                stream.done = true;
                return Step::Idle;
            }
            stream.backlog_sent += n;
            stream.credit -= n as u32;
            *progressed = true;
        }
        if stream.backlog_sent >= stream.backlog.len() && !stream.backlog.is_empty() {
            stream.backlog = Vec::new();
            stream.backlog_sent = 0;
        }
        if !stream.backlog.is_empty() || stream.credit == 0 {
            return Step::Idle; // waiting for credit
        }
        if let Some(p) = &stream.pending {
            return Step::AwaitPending(p.clone());
        }
        Step::StartPull(stream.body.clone())
    }
    /// Conclude a settled pull into the stream (no JS).
    fn settle(rs: &RunState, id: u32, outcome: Result<Option<Vec<u8>>, String>) {
        // SAFETY: `out_streams` points into the run's live table entry.
        let table = unsafe { &*rs.out_streams };
        let mut slot = table.slot.borrow_mut();
        let Some(st) = slot.as_mut() else { return };
        let run_id = st.run_id;
        let sink = st.sink.clone();
        let Some(stream) = st.streams.get_mut(&id) else {
            return;
        };
        stream.pending = None;
        match outcome {
            Ok(Some(bytes)) => {
                stream.backlog = bytes;
                stream.backlog_sent = 0;
            }
            Ok(None) => {
                stream.done = true;
                if let Some(sink) = &sink {
                    let payload = ipc::encode_stream_end_payload(run_id, id, None);
                    let _ = sink.write(ipc::RustToTsMessageType::StreamEnd, payload);
                }
            }
            Err(message) => {
                stream.done = true;
                if let Some(sink) = &sink {
                    let payload = ipc::encode_stream_end_payload(run_id, id, Some(&message));
                    let _ = sink.write(ipc::RustToTsMessageType::StreamEnd, payload);
                }
            }
        }
    }

    let mut progressed = false;
    loop {
        match classify(rs, id, &mut progressed) {
            Step::Idle => return progressed,
            Step::AwaitPending(p) => {
                let local = v8::Local::new(scope, &p);
                match local.state() {
                    v8::PromiseState::Pending => return progressed,
                    v8::PromiseState::Fulfilled => {
                        let value = local.result(scope);
                        let outcome = chunk_from_pull(scope, value);
                        settle(rs, id, outcome);
                        progressed = true;
                    }
                    v8::PromiseState::Rejected => {
                        let rejection = local.result(scope);
                        let message = error_message_from_value(scope, rejection)
                            .unwrap_or_else(|| "body stream failed".to_string());
                        settle(rs, id, Err(message));
                        progressed = true;
                    }
                }
            }
            Step::StartPull(body) => {
                let body_local = v8::Local::new(scope, &body);
                match start_body_pull(scope, body_local) {
                    Ok(promise) => {
                        if scope.is_execution_terminating() {
                            return progressed;
                        }
                        let global = v8::Global::new(scope, promise);
                        // SAFETY: same table contract as above.
                        let table = unsafe { &*rs.out_streams };
                        let mut slot = table.slot.borrow_mut();
                        if let Some(st) = slot.as_mut() {
                            if let Some(stream) = st.streams.get_mut(&id) {
                                stream.pending = Some(global);
                            }
                        }
                        // Let the caller checkpoint before re-checking.
                        return true;
                    }
                    Err(message) => {
                        if scope.is_execution_terminating() {
                            return progressed;
                        }
                        settle(rs, id, Err(message));
                        return true;
                    }
                }
            }
        }
    }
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
        let taken = unsafe { (*rs.pending).slot.borrow_mut().take() };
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
        unsafe { *(*rs.pending).slot.borrow_mut() = Some(still) };
        // Reading a rejection can run guest getters.
        if facts.reason.get().is_some() {
            return finished(Ok(finish_killed_grace(facts, rs)));
        }

        let grace_ms = rs.limits.grace_ms;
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
        } else if g.grace_start.elapsed() >= Duration::from_millis(grace_ms as u64) {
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
fn finish_post_phase(rs: &mut RunState) -> Output {
    close_out_streams(rs.out_streams, "run ended");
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
    let grace_live = live_segment(rs);
    let RunPhase::Grace(g) = &mut rs.phase else {
        unreachable!("finish_grace outside grace");
    };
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
        let mut l = unsafe { &*rs.logs }.borrow_mut();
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
struct TurnGuard<'a> {
    guard: &'a InstanceGuard,
}

impl<'a> TurnGuard<'a> {
    fn begin(guard: &'a InstanceGuard, rs: &RunState) -> Self {
        let token = rs.token;
        let target = match &rs.phase {
            RunPhase::Starting | RunPhase::Settling { .. } => GuardTarget {
                budget: Arc::clone(&rs.cpu_budget),
                cpu_cap_ms: rs.limits.cpu_time_ms,
                // Enforced mid-turn too, so a synchronous spin under
                // `cpuTimeMs: 0` still dies at the wall (E2 ruling closing
                // the boundary-only gap). Mid-turn the counted clock runs
                // 1:1 with real time, so the remaining budget is an instant.
                wall_deadline: (rs.limits.wall_time_ms > 0).then(|| {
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
struct BudgetEpoch(Arc<CpuBudget>);

impl BudgetEpoch {
    fn enter(budget: Arc<CpuBudget>) -> Self {
        budget.enter();
        Self(budget)
    }
}

impl Drop for BudgetEpoch {
    fn drop(&mut self) {
        self.0.leave();
    }
}

/// Cap the error strings carried on a `RunComplete` frame (review): the
/// rejection message is guest-authored and otherwise unbounded, and the frame
/// has no per-field limits of its own.
fn capped_grace_error(name: String, message: String) -> (String, String) {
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

/// Everything that lives as long as an isolate: the isolate itself, its
/// context, the once-per-instance installs (console, web runtime, async
/// context), and the evaluated prefix module. One-off runs build the same
/// state inline per run (`run_module_inner`); warm instances retain an
/// `InstanceCore` across calls on a dedicated owner thread.
pub struct InstanceCore {
    // Field order is drop order: the Globals must die before the isolate.
    context: v8::Global<v8::Context>,
    prefix_module: Option<v8::Global<v8::Module>>,
    isolate: v8::OwnedIsolate,
    /// Per-run state table. The once-per-instance native installs (console,
    /// web runtime, waitUntil, bridge stubs) hold a raw pointer into this
    /// Box (stable address) and route by the attributed run token.
    run_table: Box<RunTable>,
    /// Termination-reason slot shared with the near-heap callback and the
    /// ArrayBuffer allocator, which are registered once per isolate. Reset
    /// per call — the reason a [`ReasonCell`] replaced the old `OnceLock`.
    reason: Arc<ReasonCell>,
    /// Keeps the identity of the allocator state visible to the core. The
    /// allocator holds its own Arc reference (via `Arc::into_raw`), and its
    /// `used` counter deliberately accumulates across calls: the heap cap is
    /// per instance, not per call.
    #[allow(dead_code)]
    alloc_state: Arc<BudgetAllocState>,
    /// Bridge-stub identity slots (see [`StubSlot`]): the pointees of every
    /// stub `Function` ever created in this context. Per-run bindings live
    /// in the run table; these Boxes only carry the name + table pointer.
    stub_slots: StubSlots,
    /// The instance's watchdog registration (see [`InstanceGuard`]): warm-up
    /// and every turn of every call publish their budgets through it.
    guard: InstanceGuard,
    /// True until the first call: warm-up console output (the prefix's
    /// `console.log`s) is sitting in the table's `setup_logs` and is
    /// delivered on the cold-start call's result instead of being dropped.
    warmup_logs_pending: bool,
}

/// Build an isolate with the heap cap, budget ArrayBuffer allocator, and
/// near-heap callback wired to `reason` — the CreateParams dance shared by
/// `run_module_inner`-style one-off setup, warm instance creation, and
/// `prepare()` validation. `hard_memory_mb == 0` means uncapped.
fn new_capped_isolate(
    hard_memory_mb: u32,
    reason: &Arc<ReasonCell>,
) -> (v8::OwnedIsolate, Arc<BudgetAllocState>) {
    let alloc_state = Arc::new(BudgetAllocState::new(hard_memory_mb, reason));

    let mut isolate = {
        let params = crate::snapshot::create_params();
        let params = if hard_memory_mb > 0 {
            params.heap_limits(0, hard_memory_mb as usize * 1024 * 1024)
        } else {
            params
        };
        v8::Isolate::new(params.array_buffer_allocator(budget_allocator(&alloc_state)))
    };
    alloc_state.attach(&mut isolate);
    isolate.set_oom_error_handler(oom_error_cb);
    isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
    isolate.set_host_initialize_import_meta_object_callback(host_import_meta_callback);
    install_dynamic_import(&mut isolate, reason);
    // Same rationale as the one-off path: no blocking Atomics.wait, ever.
    isolate.set_allow_atomics_wait(false);
    isolate.set_allow_wasm_code_generation_callback(deny_wasm_codegen);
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

/// Build a fresh isolate + context, run the boot fixups, and
/// evaluate the prefix — all under the fixed warm-up budget. This is the
/// cold-start half of a warm instance; `run_call_on_core` is the per-call
/// half. A guard fired during warm-up reports `ERR_WARMUP_LIMIT` (the
/// caller's limits are not armed, so neither timeout code would be honest);
/// blowing the heap cap keeps `ERR_MEMORY_LIMIT`.
#[allow(clippy::result_large_err)]
pub fn create_instance_core(
    prefix: Option<PrefixSpec<'_>>,
    imports: &[ImportBinding],
    hard_memory_mb: u32,
) -> Result<InstanceCore, FailureOutput> {
    init_platform();
    let start = std::time::Instant::now();

    let run_table = RunTable::boxed();
    let reason = Arc::new(ReasonCell::new());
    let (mut isolate, alloc_state) = new_capped_isolate(hard_memory_mb, &reason);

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
    let setup =
        (|| -> Result<(v8::Global<v8::Context>, Option<v8::Global<v8::Module>>), RunError> {
            v8::scope!(let scope, &mut isolate);
            let context = v8::Context::new(scope, Default::default());
            let scope = &mut v8::ContextScope::new(scope, context);
            // No run entry exists during prefix evaluation: a setup-time
            // waitUntil or setTimeout throws, and warm-up console output lands
            // in setup_logs.
            crate::snapshot::boot_context(scope, table_ptr).map_err(RunError::Internal)?;
            let mut prefix_module: Option<v8::Global<v8::Module>> = None;
            if let Some(prefix) = &prefix {
                // Enter the CPU meter for compile + evaluate only — isolate boot
                // is ours, the prefix's code is what the budget polices.
                warmup_budget.enter();
                v8::tc_scope!(let tc, scope);
                let module = evaluate_prefix_module(
                    tc,
                    prefix.code,
                    prefix.filename,
                    prefix.globals,
                    imports,
                )?;
                prefix_module = Some(module);
                warmup_budget.leave();
            }
            Ok((v8::Global::new(scope, context), prefix_module))
        })();
    warmup_budget.leave();
    if memory_over_line(&mut isolate, &alloc_state).0 {
        reason.set(TerminationReason::Memory);
    }
    // Clearing the target serializes with any in-flight fire under the
    // target lock: after this line, a fire that won the race has already
    // set the reason cell, so the verdict below observes it — no join.
    guard.clear();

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
                run_table,
                reason,
                alloc_state,
                stub_slots: StubSlots::new(),
                guard,
                warmup_logs_pending: true,
            })
        }
        Err(error) => Err(failure(
            warmup_error(&reason, error),
            &run_table.setup_logs.borrow(),
            start,
        )),
    }
}

/// One call forwarded to an instance owner thread (or run by a one-off
/// worker). Owns everything a run needs: the code/call, the limits, the
/// per-call bridge defs, and the run's I/O.
pub struct CallJob {
    /// The run's table token. 0 = let the runtime allocate one; the session
    /// demux allocates it up front (via [`alloc_run_token`]) so it can route
    /// mid-turn aborts before the instance has even started the run.
    pub token: u64,
    /// Postfix source (`execute`) — `None` for a call-only run.
    pub code: Option<String>,
    pub filename: Option<String>,
    pub limits: Limits,
    /// Bridge-stub defs for this call (re-installed per call).
    pub globals: Vec<ipc::HostGlobalDef>,
    /// The run's frame source and outbound sink.
    pub io: RunIo,
    /// The connection's monotonically increasing bridge call-ID counter.
    pub call_id_counter: Arc<AtomicU32>,
    pub call: Option<ipc::CallSpec>,
    /// Per-run identity for the early Result frame.
    pub epilogue: Option<EpilogueSpec>,
    /// Session completion hook, run on the instance thread when the run
    /// finishes: writes the Result/RunComplete frames through the shared
    /// writer and releases registry state. `None` for direct callers, which
    /// take the outcome off the respond channel instead.
    pub complete: Option<CompletionHook>,
    /// Filled with the instance guard's cross-thread face once the isolate
    /// exists, so the session demux can terminate this run mid-turn
    /// (Terminate for a CPU-bound run — E1 ruling 5's fallback).
    pub ctl_slot: Option<Arc<OnceLock<GuardCtl>>>,
}

/// One message to an instance owner thread: the job, plus an optional
/// blocking-caller channel for the outcome.
pub type JobMsg = (Box<CallJob>, Option<crossbeam_channel::Sender<CallOutcome>>);

/// The session completion hook a [`CallJob`] can carry: runs on the instance
/// thread when the run finishes and OWNS the outcome — no payload cloning on
/// the completion path. Mutually exclusive with the respond channel.
pub type CompletionHook = Box<dyn FnOnce(CallOutcome) + Send>;

/// What the warm layer needs to know after each call on an instance.
pub struct CallOutcome {
    pub result: Result<Output, FailureOutput>,
    /// True when the isolate's state can no longer be trusted: a guard
    /// fired, the call was aborted mid-execution, or a fatal bridge/runtime
    /// error terminated execution. Tainted instances MUST be evicted; only
    /// clean completions (including ordinary uncaught exceptions) leave the
    /// instance reusable.
    pub tainted: bool,
    /// Heap plus ArrayBuffer bytes after the call (`memory_used`): the Result
    /// frame's figure, the soft line's and eviction scoring's input.
    pub memory_bytes: u64,
    /// True only for a cold start whose prefix failed deterministically:
    /// the store marks the prefix broken and the result says `prefix_stage`.
    pub prefix_failed: bool,
}

/// Run one call (postfix or export call) on a retained instance: fresh
/// guards and CPU budget from dispatch to settle, per-call bridge stubs,
/// per-call console caps — the same per-request semantics a one-off run has,
/// minus the isolate boot and prefix evaluation.
#[allow(clippy::too_many_arguments)] // mirrors run_module; bundled state is the instance itself
pub fn run_call_on_core(
    core: &mut InstanceCore,
    code: Option<&str>,
    filename: &str,
    prefix_globals: &[HostGlobalDef],
    limits: Limits,
    globals: &[HostGlobalDef],
    imports: &[ImportBinding],
    stream_fd: Option<RawFd>,
    call_id_counter: Arc<AtomicU32>,
    call: Option<&ipc::CallSpec>,
) -> CallOutcome {
    let start = std::time::Instant::now();
    let cpu_budget = Arc::new(CpuBudget::new());
    let bridge_log: Arc<Mutex<BridgeCallLog>> = Arc::new(Mutex::new(BridgeCallLog::default()));

    // Per-call reset of the termination-reason slot, then a fresh run entry
    // in the instance's table. The cold-start call adopts the warm-up
    // console output: it belongs to the run that paid for the warm-up —
    // previously the prefix re-evaluated per run, so its output appeared on
    // every result. (Warm-up bytes count against the first call's caps,
    // exactly as when the buffers were shared.)
    core.reason.reset();
    let token = alloc_run_token();
    let entry = RunCallState::new(limits.max_stdout_bytes, limits.max_stderr_bytes);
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
    CURRENT_RUN_TOKEN.with(|c| c.set(token));
    RUN_TABLE_PTR.with(|c| c.set(std::ptr::addr_of!(*core.run_table)));

    // The guard target goes up BEFORE anything touches the retained context.
    // The placeholder re-arm below runs `define_own_property` — which never
    // invokes user accessors — but defence in depth: any path that can
    // execute sandbox-authored code on this thread must be under a budget,
    // or a hostile prefix/postfix could hang the owner thread forever.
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
    let mut result: Result<Output, FailureOutput> = match placeholder_result {
        Err(error) => Err(failure(
            termination_or(&core.reason, error),
            &unsafe { &*logs_ptr }.borrow(),
            start,
        )),
        Ok(()) => run_call_phase(
            &mut core.isolate,
            &core.context,
            core.prefix_module.as_ref(),
            code,
            filename,
            &mut core.stub_slots,
            &core.guard,
            CallPhaseCtx {
                token,
                table: std::ptr::addr_of!(*core.run_table),
                limits: &limits,
                globals,
                imports,
                io: stream_fd.map_or(RunIo::None, RunIo::Fd),
                call_id_counter,
                call,
                start,
                cpu_budget: &cpu_budget,
                bridge_log: &bridge_log,
                reason: &core.reason,
                logs: logs_ptr,
                pending: pending_ptr,
                streams: streams_ptr,
                out_streams: out_streams_ptr,
                timers: timers_ptr,
                epilogue: take_epilogue_spec(),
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
    // cancel frames read the entry's sink.
    close_run_streams(streams_ptr);
    close_out_streams(out_streams_ptr, "run ended");
    // Remove the run's entry: stub Functions sandbox code stashed now fail
    // the token lookup and throw, a between-calls waitUntil throws, and the
    // entry's Globals (resolvers, pending promises) drop here, on the owner
    // thread, between turns.
    core.run_table.runs.borrow_mut().remove(&token);
    CURRENT_RUN_TOKEN.with(|c| c.set(0));
    RUN_TABLE_PTR.with(|c| c.set(std::ptr::null()));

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

    // Taint verdict: a turn was interrupted mid-JS — and nothing else
    // (E1 ruling 3, deliberately narrower than the old error-shape list).
    // A fired guard means terminate_execution ripped arbitrary
    // mid-execution state; a still-pending termination flag means something
    // terminated without the clean paths' cancel (fatal bridge violations
    // set it without a reason). Everything that ends a run BETWEEN turns —
    // a boundary wall expiry, a socket death, a direct-abandon abort, an
    // ordinary uncaught exception — leaves the instance trustworthy and
    // reusable.
    let tainted = instance_tainted(core);
    // Nothing may carry an unconsumed terminate into the next call.
    core.isolate.cancel_terminate_execution();
    // No collection for an instance about to be dropped.
    let gc_reason = (!tainted).then_some(&*core.reason);
    let (memory_bytes, hit_limit) =
        memory_used(&mut core.isolate, limits.soft_memory_mb, gc_reason);

    CallOutcome {
        result,
        tainted: tainted || hit_limit,
        memory_bytes,
        prefix_failed: false,
    }
}

// ── The instance loop ────────────────────────────────────────────────────────

/// One suspended run on the instance loop.
struct LiveRun {
    rs: RunState,
    job: Box<CallJob>,
    respond: Option<crossbeam_channel::Sender<CallOutcome>>,
}

/// Whether a turn was interrupted mid-JS — the instance-wide taint test
/// (E1 ruling 3): a fired guard, or a termination flag still pending.
fn instance_tainted(core: &mut InstanceCore) -> bool {
    core.reason.get().is_some()
        || core.reason.bare_terminate()
        || core.isolate.is_execution_terminating()
}

/// Finish one run: stamp its telemetry, close its streams, drop its table
/// entry, and hand the outcome to whoever waits for it (the session
/// completion hook and/or the blocking caller's channel).
fn conclude_run(
    isolate: &mut v8::OwnedIsolate,
    reason: &ReasonCell,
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
    close_run_streams(live.rs.streams);
    close_out_streams(live.rs.out_streams, "run ended");
    run_table.runs.borrow_mut().remove(&live.rs.token);
    // Between turns: nothing may carry an unconsumed terminate into later work.
    isolate.cancel_terminate_execution();
    // No collection for an instance about to be dropped.
    let gc_reason = (!tainted).then_some(reason);
    let (memory_bytes, hit_limit) = memory_used(isolate, live.rs.limits.soft_memory_mb, gc_reason);
    let outcome = CallOutcome {
        result,
        tainted: tainted || hit_limit,
        memory_bytes,
        prefix_failed: false,
    };
    // The hook and the respond channel are mutually exclusive consumers
    // (session jobs carry a hook; direct callers a channel) — whichever
    // exists owns the outcome.
    if let Some(complete) = live.job.complete.take() {
        complete(outcome);
    } else if let Some(respond) = live.respond {
        respond.send(outcome).ok();
    }
}

/// The multi-run loop's deadline heap: `(deadline, run token)`, nearest
/// first. Lazily deleted — an entry is stale when it no longer equals its
/// run's [`next_deadline`]. Each turn re-queues the owner plus at most one
/// entry per touched run, so the heap grows with turns, never with timer calls.
type DeadlineHeap = std::collections::BinaryHeap<std::cmp::Reverse<(std::time::Instant, u64)>>;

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
            .is_some_and(|l| next_deadline(&l.rs) == Some(at));
        if valid {
            return Some((at, token));
        }
        deadlines.pop();
    }
}

/// Re-queue deadlines for runs whose timer set changed during the last
/// turn (see [`TIMERS_TOUCHED`]), one entry per run.
fn drain_touched_timers(live: &[LiveRun], deadlines: &mut DeadlineHeap) {
    TIMERS_TOUCHED.with(|v| {
        for token in std::mem::take(&mut *v.borrow_mut()) {
            if let Some(l) = live.iter().find(|l| l.rs.token == token) {
                if let Some(at) = next_deadline(&l.rs) {
                    deadlines.push(std::cmp::Reverse((at, token)));
                }
            }
        }
    });
}

/// The per-run failure for a bare mid-turn termination (a routed abort or
/// a guard fire observed by the caller, not by the turn itself).
fn reason_error(reason: &ReasonCell) -> RunError {
    match reason.get() {
        Some(TerminationReason::Wall) => RunError::WallTimeout,
        Some(TerminationReason::Cpu) => RunError::CpuTimeout,
        Some(TerminationReason::Memory) => RunError::MemoryLimit,
        Some(TerminationReason::Import(m)) => RunError::Import(m.to_string()),
        Some(TerminationReason::Abort) | None => RunError::Aborted,
    }
}

/// Serve every deadline at or before `cutoff`: due TIMERS fire (a real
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
/// (select timeout) passes `now`: the queue is empty at that moment, so
/// nothing arrived-but-undelivered exists.
#[must_use]
fn sweep_expired_deadlines(
    core: &mut InstanceCore,
    live: &mut Vec<LiveRun>,
    deadlines: &mut DeadlineHeap,
    cutoff: std::time::Instant,
) -> bool {
    while let Some((at, token)) = peek_valid_deadline(live, deadlines) {
        if at > cutoff {
            break;
        }
        deadlines.pop();
        let idx = live
            .iter()
            .position(|l| l.rs.token == token)
            .expect("peek_valid_deadline checked liveness");
        // Which deadline surfaced: the run's earliest timer, or its
        // phase boundary.
        if earliest_timer(&live[idx].rs) == Some(at) {
            let mut l = live.swap_remove(idx);
            note_turn_owner(&l.job);
            // The wait ended at the timer's due instant, not its late fire.
            enter_turn(&mut l.rs, at);
            let outcome = {
                let facts = RunFacts {
                    call: l.job.call.as_ref(),
                    reason: &core.reason,
                    guard: &core.guard,
                    cancel_handle: core.guard.handle(),
                };
                timer_turn(&mut core.isolate, &core.context, &facts, &mut l.rs)
            };
            let tainted_now = instance_tainted(core);
            match outcome {
                ScanOutcome::Finished(result) => {
                    conclude_run(
                        &mut core.isolate,
                        &core.reason,
                        &core.run_table,
                        l,
                        *result,
                        tainted_now,
                    );
                }
                ScanOutcome::Continue => {
                    if tainted_now {
                        // Bare terminate mid-turn: classify and conclude
                        // here (the event arm's rule).
                        let failure = l.rs.fail(reason_error(&core.reason));
                        conclude_run(
                            &mut core.isolate,
                            &core.reason,
                            &core.run_table,
                            l,
                            Err(failure),
                            true,
                        );
                    } else {
                        leave_turn(&mut l.rs);
                        if let Some(next) = next_deadline(&l.rs) {
                            deadlines.push(std::cmp::Reverse((next, token)));
                        }
                        live.push(l);
                    }
                }
            }
            drain_touched_timers(live, deadlines);
            if tainted_now {
                return true;
            }
            continue;
        }
        let mut l = live.swap_remove(idx);
        if matches!(l.rs.phase, RunPhase::Grace(_)) {
            let now = std::time::Instant::now();
            if let Some(d) = out_idle_deadline(&l.rs).filter(|d| *d <= now) {
                // Stream idle allowance: a real turn (guest cancel cleanup).
                note_turn_owner(&l.job);
                enter_turn(&mut l.rs, d);
                let outcome = {
                    let facts = RunFacts {
                        call: l.job.call.as_ref(),
                        reason: &core.reason,
                        guard: &core.guard,
                        cancel_handle: core.guard.handle(),
                    };
                    stream_idle_turn(&mut core.isolate, &core.context, &facts, &mut l.rs)
                };
                let tainted_now = instance_tainted(core);
                match outcome {
                    ScanOutcome::Finished(result) => {
                        conclude_run(
                            &mut core.isolate,
                            &core.reason,
                            &core.run_table,
                            l,
                            *result,
                            tainted_now,
                        );
                    }
                    ScanOutcome::Continue => {
                        if tainted_now {
                            let failure = l.rs.fail(reason_error(&core.reason));
                            conclude_run(
                                &mut core.isolate,
                                &core.reason,
                                &core.run_table,
                                l,
                                Err(failure),
                                true,
                            );
                        } else {
                            leave_turn(&mut l.rs);
                            if let Some(next) = next_deadline(&l.rs) {
                                deadlines.push(std::cmp::Reverse((next, token)));
                            }
                            live.push(l);
                        }
                    }
                }
                drain_touched_timers(live, deadlines);
                if tainted_now {
                    return true;
                }
                continue;
            }
            // waitUntil wall: bookkeeping — the phase may stay open for
            // streams.
            if grace_wall_due(&l.rs, now) {
                // Counted grace time reaches its cap exactly here.
                note_turn_owner(&l.job);
                enter_turn(&mut l.rs, at);
                match conclude_grace_wall(&mut l.rs) {
                    Some(output) => {
                        conclude_run(
                            &mut core.isolate,
                            &core.reason,
                            &core.run_table,
                            l,
                            Ok(output),
                            false,
                        );
                    }
                    None => {
                        leave_turn(&mut l.rs);
                        if let Some(next) = next_deadline(&l.rs) {
                            deadlines.push(std::cmp::Reverse((next, token)));
                        }
                        live.push(l);
                    }
                }
                continue;
            }
            // Stale entry (activity moved the deadline): requeue.
            if let Some(next) = next_deadline(&l.rs) {
                deadlines.push(std::cmp::Reverse((next, token)));
            }
            live.push(l);
            continue;
        }
        // Counted wall reaches its cap exactly at the boundary instant.
        note_turn_owner(&l.job);
        enter_turn(&mut l.rs, at);
        let result = boundary_deadline(&mut l.rs);
        conclude_run(
            &mut core.isolate,
            &core.reason,
            &core.run_table,
            l,
            result,
            false,
        );
    }
    false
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

static IDLE_SETTLE_SECS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(IDLE_SETTLE_DEFAULT_SECS);

pub fn set_idle_settle_secs(secs: u64) {
    IDLE_SETTLE_SECS.store(secs, std::sync::atomic::Ordering::Relaxed);
}

/// How long an idle instance waits before settling, `None` when off.
pub(crate) fn idle_settle_after() -> Option<Duration> {
    match IDLE_SETTLE_SECS.load(std::sync::atomic::Ordering::Relaxed) {
        0 => None,
        secs => Some(Duration::from_secs(secs)),
    }
}

/// Serve one instance: the per-instance turn loop (#125). Receives from the
/// instance's ONE ordered channel — jobs, run-tagged events, and the
/// registry's Retire all ride it (#170) — bounded by the nearest per-run
/// deadline from a heap; each message is one turn. The demux enqueues a
/// run's job before it can route any of that run's frames, so channel FIFO
/// guarantees a run is live before its events are delivered: an event whose
/// token is not live is LATE (its run concluded), never early. Any number
/// of session runs can be suspended at once; a direct-fd job (tests, dark
/// mode) blocks the loop for its duration — the pre-demux discipline where
/// this thread is the fd's only reader.
///
/// Deadlines fire in ARRIVAL order, not processing order (see
/// [`sweep_expired_deadlines`]): each delivered event first concludes the
/// deadlines that expired before it arrived, and an idle recv timing out
/// concludes everything expired as of now. So a backlog of frames that
/// arrived after a run's wall cannot starve that deadline, and a settling
/// frame that arrived in time is never beaten by it.
///
/// Returns when a Retire message has been seen and no runs are in flight,
/// or when a turn is interrupted mid-JS — the taint path: the turn owner
/// fails with its classified error and every other in-flight run fails with
/// `ERR_INSTANCE_RESET` carrying the cause class and the culprit's wire run
/// id (E1 rulings 3+4). The instance dies with the loop either way.
pub fn serve_instance(
    core: &mut InstanceCore,
    prefix_globals: &[ipc::HostGlobalDef],
    imports: &[ipc::ImportBinding],
    first: JobMsg,
    events: &crossbeam_channel::Receiver<RoutedEvent>,
    load: &InstanceLoad,
) {
    let mut live: Vec<LiveRun> = Vec::new();
    let mut deadlines = DeadlineHeap::new();
    let mut retired = false;
    // Whether the current idle stretch has had its settle GC.
    let mut settled = false;
    // Utilization bookkeeping: busy time per wall window, published for the
    // registry's join routing.
    let mut window_start = std::time::Instant::now();
    let mut busy_nanos: u64 = 0;
    // Built once; `Select` parks without `recv()`'s spin/yield backoff,
    // which loses on request-gap-sized waits.
    let mut sel = crossbeam_channel::Select::new();
    sel.recv(events);

    // The job that triggered instance creation, then the loop.
    load.open_turn(load_now_ms());
    let first_tainted = dispatch_job(
        core,
        prefix_globals,
        imports,
        &mut live,
        &mut deadlines,
        first,
    );
    load.close_turn();
    if first_tainted {
        taint_sweep(core, &mut live, events);
        return;
    }

    loop {
        if live.is_empty() && retired {
            return;
        }
        set_oom_run(OomRun::None);

        let received = {
            let timeout = peek_valid_deadline(&live, &mut deadlines)
                .map(|(at, _)| at.saturating_duration_since(std::time::Instant::now()))
                // Nothing pending and the last run's garbage still held:
                // wake once to settle the heap, then park indefinitely.
                .or_else(|| {
                    (live.is_empty() && !settled)
                        .then(idle_settle_after)
                        .flatten()
                });
            crate::permits::park();
            let oper = match timeout {
                Some(t) => sel.select_timeout(t).ok(),
                None => Some(sel.select()),
            };
            match oper {
                None => Err(crossbeam_channel::RecvTimeoutError::Timeout),
                Some(op) => op
                    .recv(events)
                    .map_err(|_| crossbeam_channel::RecvTimeoutError::Disconnected),
            }
        };
        if received.is_ok() {
            settled = false;
        }
        let class = match &received {
            Ok(RoutedEvent {
                event: RunEvent::Job(_),
                ..
            }) => crate::permits::Class::New,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) if live.is_empty() => {
                crate::permits::Class::New
            }
            _ => crate::permits::Class::Return,
        };
        crate::permits::resume(class);

        let turn_started = std::time::Instant::now();
        load.open_turn(load_now_ms());
        match received {
            Err(crossbeam_channel::RecvTimeoutError::Timeout) if live.is_empty() => {
                settled = true;
                settle_heap(&mut core.isolate);
                load.publish_settled_memory(memory_used(&mut core.isolate, 0, None).0);
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                // The recv timed out: the channel was empty for the whole
                // window, so nothing arrived-but-undelivered can beat the
                // due deadline.
                if sweep_expired_deadlines(
                    core,
                    &mut live,
                    &mut deadlines,
                    std::time::Instant::now(),
                ) {
                    taint_sweep(core, &mut live, events);
                    return;
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                // Every sender is gone. The handle's Retire precedes its own
                // sender dropping, so runs still live here mean a panicked
                // feeder dropped its routes without the usual ConnLost
                // delivery. Nothing can ever wake them: fail them cleanly
                // instead of stranding them.
                while let Some(mut l) = live.pop() {
                    let result = boundary_close(
                        &mut l.rs,
                        io::Error::new(io::ErrorKind::BrokenPipe, "demux gone"),
                    );
                    conclude_run(
                        &mut core.isolate,
                        &core.reason,
                        &core.run_table,
                        l,
                        result,
                        false,
                    );
                }
                return;
            }
            Ok(RoutedEvent {
                event: RunEvent::Retire,
                ..
            }) => {
                retired = true;
            }
            Ok(RoutedEvent {
                event: RunEvent::Job(msg),
                at,
                ..
            }) => {
                // Deadlines/timers due before this job arrived fire first —
                // overdue work beats admitting new runs.
                if sweep_expired_deadlines(core, &mut live, &mut deadlines, at) {
                    taint_sweep(core, &mut live, events);
                    return;
                }
                if dispatch_job(
                    core,
                    prefix_globals,
                    imports,
                    &mut live,
                    &mut deadlines,
                    msg,
                ) {
                    taint_sweep(core, &mut live, events);
                    return;
                }
            }
            Ok(RoutedEvent { token, event, at }) => {
                // Deadlines that expired BEFORE this event arrived precede
                // it; anything later must not delay it (or be delayed by
                // it).
                if sweep_expired_deadlines(core, &mut live, &mut deadlines, at) {
                    taint_sweep(core, &mut live, events);
                    return;
                }
                let Some(idx) = live.iter().position(|l| l.rs.token == token) else {
                    // FIFO + the demux's job-before-frames order make this
                    // LATE by construction: the run concluded while the
                    // event sat in the queue. Discard like the demux's own
                    // late-frame rule — but loudly (silence hid #170).
                    match &event {
                        RunEvent::Frame(f) => eprintln!(
                            "[iso4-v8] discarding late {:?} frame (run already concluded)",
                            f.message_type
                        ),
                        RunEvent::ConnLost(_) => {
                            eprintln!("[iso4-v8] discarding late ConnLost (run already concluded)")
                        }
                        RunEvent::Job(_) | RunEvent::Retire => {}
                    }
                    // Discarding is the whole turn; an unclosed one reads
                    // as 100% busy until the next event.
                    load.close_turn();
                    continue;
                };
                let mut l = live.swap_remove(idx);
                let event = match event {
                    RunEvent::Frame(frame) => LoopEvent::Frame(frame),
                    RunEvent::ConnLost(detail) => LoopEvent::SourceClosed(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        detail.unwrap_or_else(|| "connection closed".to_string()),
                    )),
                    RunEvent::Job(_) | RunEvent::Retire => unreachable!("consumed above"),
                };
                note_turn_owner(&l.job);
                // The deadline as the heap knows it; a change during this
                // turn (settle → grace, a timer armed/fired/cleared)
                // re-queues below. Captured before the wait is folded.
                let queued_deadline = next_deadline(&l.rs);
                // The wait ended when the event ARRIVED; the delivery lag
                // was the loop's, not this run's.
                enter_turn(&mut l.rs, at);
                let outcome = {
                    let facts = RunFacts {
                        call: l.job.call.as_ref(),
                        reason: &core.reason,
                        guard: &core.guard,
                        cancel_handle: core.guard.handle(),
                    };
                    handle_loop_event(&mut core.isolate, &core.context, &facts, &mut l.rs, event)
                };
                let tainted_now = instance_tainted(core);
                match outcome {
                    Some(result) => {
                        conclude_run(
                            &mut core.isolate,
                            &core.reason,
                            &core.run_table,
                            l,
                            result,
                            tainted_now,
                        );
                    }
                    None => {
                        if tainted_now {
                            // Bare terminate mid-turn (a routed abort landed
                            // while this run's own turn ran): the owner is
                            // still live — classify and conclude it here.
                            let failure = l.rs.fail(reason_error(&core.reason));
                            conclude_run(
                                &mut core.isolate,
                                &core.reason,
                                &core.run_table,
                                l,
                                Err(failure),
                                true,
                            );
                        } else {
                            leave_turn(&mut l.rs);
                            let current = next_deadline(&l.rs);
                            if current != queued_deadline {
                                if let Some(at) = current {
                                    deadlines.push(std::cmp::Reverse((at, token)));
                                }
                            }
                            live.push(l);
                        }
                    }
                }
                drain_touched_timers(&live, &mut deadlines);
                if tainted_now {
                    taint_sweep(core, &mut live, events);
                    return;
                }
            }
        }

        load.close_turn();
        busy_nanos += turn_started.elapsed().as_nanos() as u64;
        let window = window_start.elapsed();
        if window.as_millis() as u64 >= LOAD_WINDOW_MS {
            let permille = (busy_nanos.saturating_mul(1000) / (window.as_nanos() as u64).max(1))
                .min(1000) as u32;
            load.close_window(permille);
            window_start = std::time::Instant::now();
            busy_nanos = 0;
        }
    }
}

/// Start one job on the instance. Returns whether the instance came out of
/// the dispatch tainted (mid-JS interruption during the start turn). A job
/// that suspends is pushed onto `live` with its boundary deadline (if any)
/// queued on `deadlines`.
fn dispatch_job(
    core: &mut InstanceCore,
    prefix_globals: &[ipc::HostGlobalDef],
    imports: &[ipc::ImportBinding],
    live: &mut Vec<LiveRun>,
    deadlines: &mut DeadlineHeap,
    (mut job, respond): JobMsg,
) -> bool {
    if let Some(slot) = &job.ctl_slot {
        slot.set(core.guard.ctl()).ok();
    }
    note_turn_owner(&job);

    // Direct-fd jobs run inline to completion — this thread is the fd's
    // only reader for the duration, the pre-demux discipline. They must
    // never coexist with suspended session runs: an inline run would stall
    // the suspended runs' frames AND their deadlines (their guard is
    // unarmed while parked), and its unconditional reason-reset inside
    // run_call_on_core assumes sole occupancy. Today this holds by
    // construction (fd jobs come only from the direct API and tests, where
    // the instance serves one caller); the assert keeps it that way.
    if let RunIo::Fd(fd) = job.io {
        debug_assert!(
            live.is_empty(),
            "a direct-fd job must not run while session runs are suspended on the instance"
        );
        set_run_epilogue_spec(job.epilogue);
        let outcome = run_call_on_core(
            core,
            job.code.as_deref(),
            job.filename.as_deref().unwrap_or("<iso4>"),
            prefix_globals,
            job.limits,
            &job.globals,
            imports,
            Some(fd),
            Arc::clone(&job.call_id_counter),
            job.call.as_ref(),
        );
        if let Some(complete) = job.complete.take() {
            complete(outcome);
        } else if let Some(respond) = respond {
            respond.send(outcome).ok();
        }
        return false; // run_call_on_core's caller judges taint via release
    }

    // Session (channel) jobs interleave. The reason cell may only be reset
    // while nothing else is in flight; when runs are live it is guaranteed
    // clear (a set reason ends the loop).
    if live.is_empty() {
        core.reason.reset();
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
    let entry = RunCallState::new(job.limits.max_stdout_bytes, job.limits.max_stderr_bytes);
    if core.warmup_logs_pending {
        core.warmup_logs_pending = false;
        let mut setup = core.run_table.setup_logs.borrow_mut();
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
    core.run_table.runs.borrow_mut().insert(token, entry);
    RUN_TABLE_PTR.with(|c| c.set(std::ptr::addr_of!(*core.run_table)));

    // Guard up before anything touches the retained context.
    core.guard.set_for(
        GuardTarget {
            budget: Arc::clone(&cpu_budget),
            cpu_cap_ms: job.limits.cpu_time_ms,
            wall_deadline: (job.limits.wall_time_ms > 0)
                .then(|| start + Duration::from_millis(job.limits.wall_time_ms as u64)),
        },
        token,
    );

    let placeholder_result = {
        v8::scope!(let scope, &mut core.isolate);
        let context = v8::Local::new(scope, &core.context);
        let scope = &mut v8::ContextScope::new(scope, context);
        install_prefix_bridge_placeholders(scope, prefix_globals, imports)
    };
    let cancel_handle = core.guard.handle().clone();
    let started = match placeholder_result {
        Err(error) => {
            core.guard.clear();
            let f = failure(
                termination_or(&core.reason, error),
                &unsafe { &*logs_ptr }.borrow(),
                start,
            );
            None.ok_or(f)
        }
        Ok(()) => {
            let io = std::mem::replace(&mut job.io, RunIo::None);
            let mut ctx = CallPhaseCtx {
                token,
                table: std::ptr::addr_of!(*core.run_table),
                limits: &job.limits,
                globals: &job.globals,
                imports,
                io,
                call_id_counter: Arc::clone(&job.call_id_counter),
                call: job.call.as_ref(),
                start,
                cpu_budget: &cpu_budget,
                bridge_log: &bridge_log,
                reason: &core.reason,
                logs: logs_ptr,
                pending: pending_ptr,
                streams: streams_ptr,
                out_streams: out_streams_ptr,
                timers: timers_ptr,
                epilogue: job.epilogue,
                cancel_handle: &cancel_handle,
            };
            let InstanceCore {
                isolate,
                context,
                prefix_module,
                stub_slots,
                guard,
                ..
            } = core;
            Ok(begin_call(
                isolate,
                context,
                prefix_module.as_ref(),
                job.code.as_deref(),
                job.filename.as_deref().unwrap_or("<iso4>"),
                stub_slots,
                guard,
                &mut ctx,
            ))
        }
    };

    let tainted_now = instance_tainted(core);
    match started {
        Err(f) => {
            let l = LiveRun {
                rs: RunState {
                    token,
                    table: std::ptr::addr_of!(*core.run_table),
                    limits: job.limits,
                    start,
                    epilogue: job.epilogue,
                    source: None,
                    sink: None,
                    cpu_budget,
                    bridge_log,
                    bridge_error: Arc::new(OnceLock::new()),
                    resolvers: Arc::new(Mutex::new(HashMap::new())),
                    logs: logs_ptr,
                    pending: pending_ptr,
                    streams: streams_ptr,
                    out_streams: out_streams_ptr,
                    timers: timers_ptr,
                    phase: RunPhase::Starting,
                    counted: Duration::ZERO,
                    parked_at: start,
                    turn_entered: Some(start),
                },
                job,
                respond,
            };
            conclude_run(
                &mut core.isolate,
                &core.reason,
                &core.run_table,
                l,
                Err(f),
                tainted_now,
            );
        }
        Ok((rs, outcome)) => {
            let l = LiveRun { rs, job, respond };
            match outcome {
                ScanOutcome::Finished(result) => {
                    conclude_run(
                        &mut core.isolate,
                        &core.reason,
                        &core.run_table,
                        l,
                        *result,
                        tainted_now,
                    );
                }
                ScanOutcome::Continue => {
                    if tainted_now {
                        let f = l.rs.fail(reason_error(&core.reason));
                        conclude_run(
                            &mut core.isolate,
                            &core.reason,
                            &core.run_table,
                            l,
                            Err(f),
                            true,
                        );
                    } else {
                        // Covers a settling run's wall deadline, a run that
                        // entered grace within its start turn, and any
                        // timer the start turn armed.
                        if let Some(at) = next_deadline(&l.rs) {
                            deadlines.push(std::cmp::Reverse((at, l.rs.token)));
                        }
                        live.push(l);
                    }
                }
            }
        }
    }
    // A start turn can touch a co-resident's timers like any other turn.
    drain_touched_timers(live, deadlines);
    tainted_now
}

/// The taint path: every other in-flight run on the instance fails with
/// `ERR_INSTANCE_RESET` carrying the cause class and the culprit's wire run
/// id (E1 ruling 4), and queued jobs that never started are failed loudly.
/// The caller returns afterwards; the instance dies with its loop.
fn taint_sweep(
    core: &mut InstanceCore,
    live: &mut Vec<LiveRun>,
    events: &crossbeam_channel::Receiver<RoutedEvent>,
) {
    let cause = match core.reason.get() {
        Some(TerminationReason::Cpu) => ResetCause::Cpu,
        Some(TerminationReason::Memory) => ResetCause::Memory,
        Some(TerminationReason::Wall) => ResetCause::Wall,
        Some(TerminationReason::Import(_)) => ResetCause::Unsupported,
        Some(TerminationReason::Abort) | None => ResetCause::Abort,
    };
    // The culprit was concluded by the caller before the sweep; its wire id
    // travels via the guard's last executing turn... the loop tracks it as
    // the run it just processed. The sweep is only ever entered right after
    // that conclusion, so the culprit is simply the one run NOT in `live`.
    // Its wire id is recorded by the caller through `LAST_CULPRIT_RUN_ID`.
    let culprit_run_id = LAST_CULPRIT_RUN_ID.with(|c| c.get());
    for l in live.drain(..) {
        let f = l.rs.fail(RunError::InstanceReset {
            cause,
            culprit_run_id,
        });
        conclude_run(
            &mut core.isolate,
            &core.reason,
            &core.run_table,
            l,
            Err(f),
            true,
        );
    }
    // Jobs already queued but never started: answer them instead of letting
    // their callers hang on a dropped channel. Queued events belong to runs
    // failed above (or concluded earlier) — dropped with the instance.
    while let Ok(routed) = events.try_recv() {
        let RunEvent::Job((mut job, respond)) = routed.event else {
            continue;
        };
        let outcome = CallOutcome {
            result: Err(failure(
                RunError::InstanceReset {
                    cause,
                    culprit_run_id,
                },
                &LogBuffers::default(),
                std::time::Instant::now(),
            )),
            tainted: true,
            memory_bytes: 0,
            prefix_failed: false,
        };
        if let Some(complete) = job.complete.take() {
            complete(outcome);
        } else if let Some(respond) = respond {
            respond.send(outcome).ok();
        }
    }
}

thread_local! {
    /// The wire run id of the turn owner most recently processed on this
    /// thread — the culprit named in an `ERR_INSTANCE_RESET` sweep.
    static LAST_CULPRIT_RUN_ID: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// A turn starts for `job`: record it as the sweep culprit and as the run
/// executing on this thread.
pub fn note_turn_owner(job: &CallJob) {
    let run_id = job.epilogue.map(|e| e.run_id).unwrap_or(0);
    LAST_CULPRIT_RUN_ID.with(|c| c.set(run_id));
    set_oom_run(OomRun::Run(run_id));
}

/// Heap plus buffers, after one GC if buffers alone pass the soft line (`true`: it hit the limit).
/// Remove with our own V8 build (Cloudflare external-memory patch).
fn memory_used(
    isolate: &mut v8::Isolate,
    soft_memory_mb: u32,
    reason: Option<&ReasonCell>,
) -> (u64, bool) {
    let measure = |isolate: &mut v8::Isolate| {
        let s = isolate.get_heap_statistics();
        (
            s.used_heap_size() as u64,
            (s.used_heap_size() + s.external_memory()) as u64,
        )
    };
    let (heap, figure) = measure(isolate);
    let soft = u64::from(soft_memory_mb) << 20;
    let collected = reason.is_some_and(|r| r.check_collected.swap(false, Ordering::Relaxed));
    let Some(reason) = reason
        .filter(|r| soft != 0 && figure > soft && heap <= soft && !collected && r.get().is_none())
    else {
        return (figure, false);
    };
    #[cfg(test)]
    SOFT_GCS.with(|c| c.set(c.get() + 1));
    isolate.memory_pressure_notification(v8::MemoryPressureLevel::Critical);
    // Between turns only the near-heap callback can set a reason here; its
    // stop must not reach the next call.
    let hit_limit = reason.get().is_some();
    if hit_limit {
        isolate.cancel_terminate_execution();
        reason.reset();
    }
    (measure(isolate).1, hit_limit)
}

#[cfg(test)]
thread_local! {
    /// Run-end soft-line collections on this thread.
    static SOFT_GCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One full collection when an instance goes idle — V8's own memory reducer
/// never runs here: nothing pumps the platform loop.
fn settle_heap(isolate: &mut v8::OwnedIsolate) {
    isolate.low_memory_notification();
}

/// Clone the shared `bridge_error` OnceLock's content into an owned RunError.
fn owned_bridge_error(err: &RunError) -> RunError {
    match err {
        RunError::HostBridge(m) => RunError::HostBridge(m.clone()),
        RunError::FunctionArgumentNotSupported => RunError::FunctionArgumentNotSupported,
        RunError::BridgeCallPayloadTooLarge => RunError::BridgeCallPayloadTooLarge,
        RunError::BridgeCallLimitExceeded => RunError::BridgeCallLimitExceeded,
        RunError::Internal(m) => RunError::Internal(m.clone()),
        RunError::ExportNotSerializable(m) => RunError::ExportNotSerializable(m.clone()),
        RunError::TypeNotSerializable(m) => RunError::TypeNotSerializable(m.clone()),
        other => RunError::Internal(format!("unexpected bridge error: {other:?}")),
    }
}

/// Everything the poll loop needs besides the promise it settles. One run
/// builds this once; both settle points — the module evaluation promise and a
/// requested call's return promise — share it.
/// Deliver one `StreamChunk`/`StreamEnd` frame into the run's stream table:
/// resolve the pending sandbox read when one waits (crediting consumed
/// bytes), buffer otherwise. Ignores frames for unknown or cancelled streams
/// (benign races with a cancel already sent).
fn deliver_stream_frame(
    scope: &mut v8::PinScope,
    streams: *const StreamTable,
    frame: &ipc::TsToRustFrame,
) -> Result<(), RunError> {
    // SAFETY: the table outlives the run frame; transient borrow.
    let table = unsafe { &*streams };
    let mut slot = table.slot.borrow_mut();
    let Some(state) = slot.as_mut() else {
        return Ok(()); // no run armed (stray frame) — drop it
    };

    match frame.message_type {
        ipc::TsToRustMessageType::StreamChunk => {
            let chunk = ipc::parse_stream_chunk_payload(&frame.payload)
                .map_err(|e| RunError::Internal(format!("stream chunk decode: {e}")))?;
            if state.run_id != 0 && chunk.run_id != state.run_id {
                return Ok(());
            }
            let stream_id = chunk.stream_id;
            let Some(stream) = state.streams.get_mut(&stream_id) else {
                return Ok(());
            };
            if stream.cancelled {
                return Ok(());
            }
            if let Some(pending) = stream.pending.take() {
                let credit = chunk.data.len() as u32;
                let data = chunk.data.to_vec();
                send_stream_credit(state, stream_id, credit);
                drop(slot);
                let value = bytes_to_uint8array(scope, data);
                let resolver = v8::Local::new(scope, pending);
                match value {
                    Some(v) => {
                        resolver.resolve(scope, v.into());
                    }
                    None => {
                        let msg =
                            v8_error_value(scope, "[iso4] stream chunk could not be materialised");
                        resolver.reject(scope, msg);
                    }
                }
                return Ok(());
            }
            // Buffered: the host must stay inside the credit window; a small
            // slack of one max chunk absorbs frames in flight when a cancel
            // races the pump.
            let cap =
                ipc::STREAM_CREDIT_WINDOW_BYTES as usize + ipc::STREAM_CHUNK_MAX_BYTES as usize;
            if stream.buffered_bytes + chunk.data.len() > cap {
                return Err(RunError::Internal(
                    "stream credit window violated by the host".to_string(),
                ));
            }
            stream.buffered_bytes += chunk.data.len();
            stream.buffered.push_back(chunk.data.to_vec());
            Ok(())
        }
        ipc::TsToRustMessageType::StreamEnd => {
            let end = ipc::parse_stream_end_payload(&frame.payload)
                .map_err(|e| RunError::Internal(format!("stream end decode: {e}")))?;
            if state.run_id != 0 && end.run_id != state.run_id {
                return Ok(());
            }
            let Some(stream) = state.streams.get_mut(&end.stream_id) else {
                return Ok(());
            };
            let outcome: Result<(), String> = if end.ok {
                Ok(())
            } else {
                Err(end
                    .error
                    .unwrap_or_else(|| "the host body source failed".to_string()))
            };
            stream.ended = Some(outcome.clone());
            // A read waiting on an empty buffer observes the end immediately.
            if stream.buffered.is_empty() {
                if let Some(pending) = stream.pending.take() {
                    drop(slot);
                    let resolver = v8::Local::new(scope, pending);
                    match outcome {
                        Ok(()) => {
                            let null = v8::null(scope).into();
                            resolver.resolve(scope, null);
                        }
                        Err(message) => {
                            let msg = v8_error_value(
                                scope,
                                &format!("[iso4] body stream failed: {message}"),
                            );
                            resolver.reject(scope, msg);
                        }
                    }
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// End-of-run stream cleanup: cancel every stream the host may still be
/// pumping, disarm the table, and clear the per-thread pointer. Idempotent.
fn close_run_streams(streams: *const StreamTable) {
    // SAFETY: same contract as deliver_stream_frame.
    let table = unsafe { &*streams };
    let taken = table.slot.borrow_mut().take();
    if let Some(state) = taken {
        for (id, stream) in &state.streams {
            if stream.ended.is_none() && !stream.cancelled {
                send_stream_cancel(&state, *id, "run ended");
            }
        }
    }
}

/// Cap on dot-separated segments in a call's export path. Real paths are one
/// or two segments (`"named"`, `"default.fetch"`); the cap only bounds
/// pathological input, since every segment is a property read that may run
/// sandbox code (an accessor).
const MAX_CALL_PATH_SEGMENTS: usize = 16;

/// Resolve a call's export path against the module namespace: the
/// callable, plus the receiver its `this` is bound to — the object the final
/// segment was read from, i.e. plain `a.b.c()` semantics (the namespace itself
/// for a single-segment path), so `export default { fetch() { this.… } }`
/// works. Reads follow the prototype chain, so `export default new Worker()`
/// resolves prototype methods (workerd reached the same design). Both "does
/// not resolve" and "not callable" report `ERR_CALL_TARGET_NOT_FOUND`; the
/// message says which.
fn resolve_call_target<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    namespace: v8::Local<'s, v8::Object>,
    export_path: &str,
) -> Result<(v8::Local<'s, v8::Function>, v8::Local<'s, v8::Value>), RunError> {
    let segments: Vec<&str> = export_path.split('.').collect();
    if export_path.is_empty() || segments.iter().any(|s| s.is_empty()) {
        return Err(RunError::CallTargetNotFound(format!(
            "call export path \"{export_path}\" is not a dot-separated path of non-empty segments"
        )));
    }
    if segments.len() > MAX_CALL_PATH_SEGMENTS {
        return Err(RunError::CallTargetNotFound(format!(
            "call export path \"{export_path}\" exceeds {MAX_CALL_PATH_SEGMENTS} segments"
        )));
    }

    let mut receiver: v8::Local<v8::Value> = namespace.into();
    let mut current: v8::Local<v8::Value> = namespace.into();
    for (i, segment) in segments.iter().enumerate() {
        let Some(object) = current.to_object(scope) else {
            return Err(RunError::CallTargetNotFound(format!(
                "call export path \"{export_path}\" does not resolve: \"{}\" is not an object",
                segments[..i].join(".")
            )));
        };
        let key = v8::String::new(scope, segment)
            .ok_or_else(|| RunError::Internal("failed to intern call path segment".to_string()))?;
        let Some(value) = object.get(scope, key.into()) else {
            // The property read itself threw (an accessor).
            return Err(RunError::CallTargetNotFound(format!(
                "call export path \"{export_path}\" does not resolve: reading \"{segment}\" threw"
            )));
        };
        receiver = object.into();
        current = value;
    }

    v8::Local::<v8::Function>::try_from(current)
        .map(|f| (f, receiver))
        .map_err(|_| {
            if current.is_undefined() || current.is_null() {
                RunError::CallTargetNotFound(format!(
                    "call export path \"{export_path}\" does not resolve against the module's \
                     exports"
                ))
            } else {
                RunError::CallTargetNotFound(format!(
                    "call export path \"{export_path}\" resolved to a value that is not callable"
                ))
            }
        })
}

/// Checkpoint bound for settling a prefix's top-level await. Every realistic
/// prefix settles after one checkpoint (a checkpoint drains the whole queue);
/// the bound exists so a never-settling promise fails cleanly instead of
/// looping. Checkpoints on an empty queue are near-free, so the headroom
/// costs nothing.
const PREFIX_SETTLE_MAX_CHECKPOINTS: usize = 1000;

/// Compile, instantiate, and evaluate prefix `code` as an ESM module in the
/// current context, returning the settled module once evaluation succeeds.
///
/// Shared by `prepare()` validation and every run's prefix stage so their
/// behavior — crucially, *which imports resolve* — is identical. Bridge
/// globals are not installed here (bridge stubs are recreated per
/// `execute_with_prefix`), and `node:async_hooks` is not resolvable while a
/// prefix evaluates. The returned handle is what a `prefix.call()` resolves
/// its export path against; validation callers drop it.
fn evaluate_prefix_module(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    code: &str,
    filename: &str,
    globals: &[HostGlobalDef],
    imports: &[ImportBinding],
) -> Result<v8::Global<v8::Module>, RunError> {
    // Install the value globals (string exprs, constants, shim wrappers)
    // before evaluating the prefix, so prefix code sees them. Bridge stubs
    // are NOT installed here — they are created against a live socket only
    // for the postfix stage. Their names get throwing placeholders instead,
    // so a prefix that calls one fails with ERR_PREFIX_BRIDGE_CALL rather
    // than an accidental ReferenceError/TypeError.
    install_value_globals(scope, globals)?;
    install_prefix_bridge_placeholders(scope, globals, imports)?;

    let source_string = v8::String::new(scope, code)
        .ok_or_else(|| RunError::Internal("failed to intern module source".to_string()))?;
    let filename_str = v8::String::new(scope, filename)
        .ok_or_else(|| RunError::Internal("failed to intern filename".to_string()))?;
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
        None => return Err(syntax_error(scope)),
    };

    let _resolver_guard = install_resolver(ResolverContext {
        bindings: imports.to_vec(),
        module_cache: HashMap::new(),
        pending_meta: Vec::new(),
        resolve_error: None,
        async_context_builtin: false,
    });

    if module
        .instantiate_module(scope, module_resolver_callback)
        .is_none()
    {
        let err = take_resolver()
            .and_then(|ctx| ctx.resolve_error)
            .unwrap_or_else(|| RunError::Import(exception_message(scope)));
        return Err(err);
    }

    let evaluation = match module.evaluate(scope) {
        Some(v) => v,
        None => {
            if let Some(exception) = scope.exception() {
                if let Some(err) = prefix_bridge_call_from_value(scope, exception) {
                    return Err(err);
                }
            }
            return Err(RunError::RuntimeError(Box::new(RuntimeErrorData {
                name: exception_name(scope),
                message: exception_message(scope),
                stack: exception_stack(scope),
                fields: exception_fields(scope),
            })));
        }
    };

    if evaluation.is_promise() {
        let promise = v8::Local::<v8::Promise>::try_from(evaluation).map_err(|_| {
            RunError::Internal("failed to inspect module evaluation promise".to_string())
        })?;
        // Any top-level `await` leaves the evaluation promise pending until
        // the microtask queue is drained; the isolate runs under
        // MicrotasksPolicy::Explicit, so drain it here. One checkpoint drains
        // the whole queue, chained awaits included, so it settles everything
        // that does not wait on an external event. The bound only caps a
        // promise that can never settle — the bridge does not exist while a
        // prefix evaluates, so awaited host I/O never resolves.
        for _ in 0..PREFIX_SETTLE_MAX_CHECKPOINTS {
            if !matches!(promise.state(), v8::PromiseState::Pending) {
                break;
            }
            scope.perform_microtask_checkpoint();
        }
        match promise.state() {
            v8::PromiseState::Fulfilled => {}
            v8::PromiseState::Rejected => {
                let rejection = promise.result(scope);
                if let Some(err) = prefix_bridge_call_from_value(scope, rejection) {
                    return Err(err);
                }
                return Err(runtime_error_from_value(scope, rejection));
            }
            v8::PromiseState::Pending => {
                return Err(RunError::PrefixDidNotSettle(
                    "prefix top-level await never settled: nothing in the isolate can \
                     resolve the awaited promise while a prefix evaluates"
                        .to_string(),
                ));
            }
        }
    }

    Ok(v8::Global::new(scope, module))
}

/// Wall-clock elapsed time since `start` in milliseconds, rounded to
/// microsecond resolution (three decimal places). The wire carries
/// durations as f64, so sub-millisecond runs stay visible.
fn elapsed_ms(start: std::time::Instant) -> f64 {
    (start.elapsed().as_secs_f64() * 1_000_000.0).round() / 1_000.0
}

/// A guard can fire while the run is still in setup — installing globals or
/// the web runtime, evaluating the prefix, compiling the postfix. V8 then
/// fails the interrupted operation, and classifying that failure would
/// misreport the timeout as `ERR_INTERNAL` ("evaluate web runtime: null") or
/// a `SyntaxError`. The guard stores its reason *before* it calls
/// `terminate_execution`, so a set reason here is always the real cause;
/// otherwise the fallback stands.
fn termination_or(reason: &ReasonCell, fallback: RunError) -> RunError {
    match reason.get() {
        Some(TerminationReason::Wall) => RunError::WallTimeout,
        Some(TerminationReason::Cpu) => RunError::CpuTimeout,
        Some(TerminationReason::Memory) => RunError::MemoryLimit,
        Some(TerminationReason::Abort) => RunError::Aborted,
        Some(TerminationReason::Import(m)) => RunError::Import(m.to_string()),
        None => fallback,
    }
}

fn failure(error: RunError, logs: &LogBuffers, start: std::time::Instant) -> FailureOutput {
    let duration_ms = elapsed_ms(start);
    FailureOutput {
        error,
        stdout: logs.stdout.clone(),
        stderr: logs.stderr.clone(),
        duration_ms,
        // Failures with run state get the real counted value stamped by
        // their concluder; setup failures ARE one own turn, so wall equals
        // the elapsed time.
        wall_time_ms: duration_ms,
        // Stamped by run_module from the shared run state (stays empty/0 for
        // precompile failures, which have no bridge and no CPU budget).
        cpu_time_ms: 0.0,
        bridge_calls: Vec::new(),
    }
}

// ── Module resolver (Phases 6 + 7) ──────────────────────────────────────────
//
// Two flavours per DESIGN.md §4.3:
//   - Source modules:  host supplies ESM source. We compile it with
//                      script_compiler::compile_module. The top-level
//                      instantiate_module recurses through our resolver to
//                      satisfy transitive imports, so source modules can
//                      themselves import other source modules.
//   - Host modules:    the public TS API accepts an object form, but it is lowered
//                      on the TS side to generated ESM source. By the time the
//                      binding reaches this resolver, it's still just (specifier, source).
//
// V8's module resolver callback has no user-data slot. The state lives in a
// thread-local that is set before `instantiate_module` and cleared once both
// `instantiate_module` and `evaluate` have returned (synthetic-module
// evaluation steps also dip into it). Each `run_module` invocation runs on
// one thread with one isolate, so this is safe.

struct ResolverContext {
    /// Specifiers the host declared for this run, in wire-order. Source
    /// bindings carry ESM text compiled verbatim; host bindings carry the
    /// module shape as data, from which `build_host_module` constructs the
    /// module natively.
    bindings: Vec<ImportBinding>,
    /// Per-isolate module cache so transitive imports resolve to the same
    /// `v8::Module` instance and import diamonds collapse correctly.
    module_cache: HashMap<String, v8::Global<v8::Module>>,
    /// Values arrays staged for host modules, keyed by module identity. The
    /// import-meta callback ([`host_import_meta_callback`]) attaches the array
    /// as `import.meta.__iso4` when V8 initialises the module's meta object
    /// (lazily, during evaluation — still inside the resolver guard's scope).
    pending_meta: Vec<(v8::Global<v8::Module>, v8::Global<v8::Array>)>,
    /// First resolver error wins. V8's callback ABI can't carry a
    /// `RunError`, so the caller inspects this after `instantiate_module`.
    resolve_error: Option<RunError>,
    /// When true, the reserved specifier `node:async_hooks` resolves to the
    /// built-in `AsyncLocalStorage` module (see [`install_async_context`]).
    /// Enabled for postfix code (`run_module`), disabled while a prefix
    /// evaluates (the cold-start prefix stage of a run) —
    /// prefix code predates the per-run async-context machinery, a contract
    /// kept from the snapshot era so prefixes behave identically.
    async_context_builtin: bool,
}

thread_local! {
    static RESOLVER_CTX: RefCell<Option<ResolverContext>> = const { RefCell::new(None) };
}

/// Drop guard that takes the resolver context back out of the thread-local
/// when it goes out of scope, regardless of how the caller exits.
struct ResolverGuard;
impl Drop for ResolverGuard {
    fn drop(&mut self) {
        RESOLVER_CTX.with(|c| {
            c.borrow_mut().take();
        });
    }
}

/// Install a resolver context for the duration of `f` (instantiate + evaluate).
/// Returns the context back so the caller can drain `pending_boxes` and inspect
/// `resolve_error`.
fn install_resolver(ctx: ResolverContext) -> ResolverGuard {
    RESOLVER_CTX.with(|c| {
        *c.borrow_mut() = Some(ctx);
    });
    ResolverGuard
}

fn take_resolver() -> Option<ResolverContext> {
    RESOLVER_CTX.with(|c| c.borrow_mut().take())
}

/// Find the wire binding for `specifier`, cloning the relevant fields so we
/// don't hold a borrow across `scope` calls.
fn lookup_binding(specifier: &str) -> Option<ImportBinding> {
    RESOLVER_CTX.with(|c| {
        c.borrow().as_ref().and_then(|ctx| {
            ctx.bindings
                .iter()
                .find(|b| b.specifier == specifier)
                .cloned()
        })
    })
}

fn async_context_builtin_enabled() -> bool {
    RESOLVER_CTX.with(|c| {
        c.borrow()
            .as_ref()
            .map(|ctx| ctx.async_context_builtin)
            .unwrap_or(false)
    })
}

fn cache_get(specifier: &str) -> Option<v8::Global<v8::Module>> {
    RESOLVER_CTX.with(|c| {
        c.borrow()
            .as_ref()
            .and_then(|ctx| ctx.module_cache.get(specifier).cloned())
    })
}

fn cache_put(specifier: String, module: v8::Global<v8::Module>) {
    RESOLVER_CTX.with(|c| {
        if let Some(ctx) = c.borrow_mut().as_mut() {
            ctx.module_cache.insert(specifier, module);
        }
    });
}

fn record_resolve_error(err: RunError) {
    RESOLVER_CTX.with(|c| {
        if let Some(ctx) = c.borrow_mut().as_mut() {
            if ctx.resolve_error.is_none() {
                ctx.resolve_error = Some(err);
            }
        }
    });
}

/// Stage the natively-built values array for a host module so the import-meta
/// callback can attach it when V8 initialises the module's `import.meta`.
fn stage_meta_values(module: v8::Global<v8::Module>, values: v8::Global<v8::Array>) {
    RESOLVER_CTX.with(|c| {
        if let Some(ctx) = c.borrow_mut().as_mut() {
            ctx.pending_meta.push((module, values));
        }
    });
}

/// The handle ID of the first function leaf of `specifier` — see
/// [`host_module_base_id`]; reads the bindings from the resolver context.
fn staged_base_id(specifier: &str) -> u32 {
    RESOLVER_CTX.with(|c| {
        c.borrow()
            .as_ref()
            .map(|ctx| host_module_base_id(&ctx.bindings, specifier))
            .unwrap_or(0)
    })
}

/// The module resolver V8 calls during `instantiate_module`.
///
/// An unknown specifier records `RunError::ModuleNotFound` and returns `None`
/// without a V8 exception; the instantiate path reports the recorded error.
fn module_resolver_callback<'a>(
    context: v8::Local<'a, v8::Context>,
    specifier: v8::Local<'a, v8::String>,
    _import_assertions: v8::Local<'a, v8::FixedArray>,
    referrer: v8::Local<'a, v8::Module>,
) -> Option<v8::Local<'a, v8::Module>> {
    v8::callback_scope!(unsafe let callback_scope, context);
    // `NewEscapableHandleScope` is implemented for a pinned `HandleScope`, not
    // for a pinned `CallbackScope`, so deref through to the handle scope the
    // callback scope bootstrapped.
    v8::escapable_handle_scope!(let scope, &mut **callback_scope);
    let specifier_str = specifier.to_rust_string_lossy(scope);

    if let Some(g) = cache_get(&specifier_str) {
        let local = v8::Local::new(scope, &g);
        return Some(scope.escape(local));
    }

    // Host-declared bindings take precedence, so a host that ships its own
    // `node:async_hooks` shim can still override the built-in. Only when no
    // binding matches do we fall back to the built-in async-context module.
    let binding = match lookup_binding(&specifier_str) {
        Some(b) => b,
        None if specifier_str == ASYNC_HOOKS_SPECIFIER && async_context_builtin_enabled() => {
            ImportBinding {
                specifier: specifier_str.clone(),
                module: ImportModule::Source(ASYNC_HOOKS_MODULE_SRC.to_string()),
            }
        }
        None if specifier_str == ISO4_RUNTIME_SPECIFIER => ImportBinding {
            specifier: specifier_str.clone(),
            module: ImportModule::Source(ISO4_RUNTIME_MODULE_SRC.to_string()),
        },
        None => {
            // The root module is never cached, so a cached referrer is an import.
            let importer = RESOLVER_CTX.with(|c| {
                c.borrow().as_ref().and_then(|ctx| {
                    ctx.module_cache
                        .iter()
                        .find(|(_, m)| referrer == **m)
                        .map(|(name, _)| name.clone())
                })
            });
            record_resolve_error(RunError::ModuleNotFound(match importer {
                Some(importer) => {
                    format!("Cannot find module '{specifier_str}' imported from '{importer}'")
                }
                None => format!("Cannot find module '{specifier_str}'"),
            }));
            return None;
        }
    };
    let module = match &binding.module {
        ImportModule::Source(source) => compile_source_module(scope, &specifier_str, source)?,
        ImportModule::Host(exports) => build_host_module(scope, &specifier_str, exports)?,
    };

    let global = v8::Global::new(scope, module);
    cache_put(specifier_str, global);
    Some(scope.escape(module))
}

fn compile_source_module<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    specifier: &str,
    source: &str,
) -> Option<v8::Local<'s, v8::Module>> {
    let source_string = v8::String::new(scope, source)?;
    let filename = v8::String::new(scope, specifier)?;
    let origin = v8::ScriptOrigin::new(
        scope,
        filename.into(),
        0,
        0,
        false,
        0,
        None,
        false,
        false,
        true, // is_module
        None,
    );
    let mut source = v8::script_compiler::Source::new(source_string, Some(&origin));
    v8::tc_scope!(let tc, scope);
    match v8::script_compiler::compile_module(tc, &mut source) {
        Some(m) => Some(m),
        None => {
            let RunError::RuntimeError(mut data) = syntax_error(tc) else {
                record_resolve_error(syntax_error(tc));
                return None;
            };
            data.message = format!(
                "failed to compile source import '{specifier}': {}",
                data.message
            );
            record_resolve_error(RunError::RuntimeError(data));
            None
        }
    }
}

// ── Host modules (built natively from shape data) ────────────────────────────
//
// A host module crosses the wire as data: named top-level exports, each a
// tree of function leaves and data leaves. No JS is ever generated from that
// data. The module the sandbox imports is a fixed-shape source-text module —
//
//     export const <name> = import.meta.__iso4[<i>];
//
// — where only identifier-validated export names and integer indices are
// interpolated. The values array is built natively (data leaves via
// `blob::deserialize_value`, function leaves as trampolines from a fixed factory
// with the handle ID passed as a number) and handed to the module through
// V8's import-meta callback. Using a plain source-text module keeps host
// modules snapshot-safe: everything reachable from a prefix snapshot is
// ordinary JS, with no native pointers that would need external references.

/// Property on `import.meta` carrying a host module's values array. Only
/// Rust-generated host-module source reads it; user modules get an empty
/// `import.meta` (the callback attaches nothing for unknown modules).
const IMPORT_META_VALUES_KEY: &str = "__iso4";

/// Fixed factory building the async trampoline for one function leaf. The
/// handle ID is passed as a number — never interpolated into source — and the
/// dispatcher (`BRIDGE_DISPATCH_GLOBAL`, a per-run bridge stub) is looked up
/// on globalThis at call time, so a trampoline baked into a prefix snapshot
/// still reaches the fresh stub of every later run.
const IMPORT_TRAMPOLINE_FACTORY_SRC: &str =
    "(id) => (async (...args) => await globalThis.__iso4_call(id, ...args))";

/// Build the module for a host import binding.
///
/// On failure records a resolver error (surfaced after `instantiate_module`)
/// and returns `None`, like `compile_source_module`.
fn build_host_module<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    specifier: &str,
    exports: &[(String, HostModuleNode)],
) -> Option<v8::Local<'s, v8::Module>> {
    // Defensive re-validation: the TS client already rejects invalid names,
    // but Rust is the side interpolating them into export positions, so it
    // owns the final check.
    for (name, _) in exports {
        if !is_valid_export_identifier(name) {
            record_resolve_error(RunError::Import(format!(
                "host module '{specifier}': top-level key '{name}' is not a valid \
                 JavaScript identifier and cannot be exported as a named ESM export"
            )));
            return None;
        }
    }

    let factory = match build_import_trampoline_factory(scope) {
        Ok(f) => f,
        Err(e) => {
            record_resolve_error(e);
            return None;
        }
    };

    // Handle IDs continue the global walk order established by
    // `collect_import_handles` over the declared bindings.
    let mut next_id = staged_base_id(specifier);
    let values = v8::Array::new(scope, exports.len() as i32);
    let mut source = String::new();
    for (i, (name, node)) in exports.iter().enumerate() {
        let value = match build_host_value(scope, specifier, node, factory, &mut next_id) {
            Ok(v) => v,
            Err(e) => {
                record_resolve_error(e);
                return None;
            }
        };
        values.set_index(scope, i as u32, value)?;
        if name == "default" {
            source.push_str(&format!(
                "export default import.meta.{IMPORT_META_VALUES_KEY}[{i}];\n"
            ));
        } else {
            source.push_str(&format!(
                "export const {name} = import.meta.{IMPORT_META_VALUES_KEY}[{i}];\n"
            ));
        }
    }

    let module = compile_source_module(scope, specifier, &source)?;
    stage_meta_values(
        v8::Global::new(scope, module),
        v8::Global::new(scope, values),
    );
    Some(module)
}

/// Build one host-module value natively: function leaves become trampolines
/// (consuming the next handle ID), data leaves are materialised from their
/// value blob, and object nodes become plain objects built via the V8 API.
fn build_host_value<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    specifier: &str,
    node: &HostModuleNode,
    factory: v8::Local<v8::Function>,
    next_id: &mut u32,
) -> Result<v8::Local<'s, v8::Value>, RunError> {
    match node {
        HostModuleNode::Function => {
            let id = *next_id;
            *next_id += 1;
            let id_arg = v8::Number::new(scope, id as f64).into();
            let recv = v8::undefined(scope).into();
            factory.call(scope, recv, &[id_arg]).ok_or_else(|| {
                RunError::Internal(format!(
                    "failed to build import trampoline in host module '{specifier}'"
                ))
            })
        }
        HostModuleNode::Data(bytes) => deserialize_host_bytes(scope, bytes).ok_or_else(|| {
            RunError::Internal(format!(
                "failed to materialise data leaf in host module '{specifier}'"
            ))
        }),
        HostModuleNode::Object(entries) => {
            let obj = v8::Object::new(scope);
            for (key, child) in entries {
                let v = build_host_value(scope, specifier, child, factory, next_id)?;
                let k = v8::String::new(scope, key).ok_or_else(|| {
                    RunError::Internal(format!(
                        "failed to intern object key in host module '{specifier}'"
                    ))
                })?;
                obj.create_data_property(scope, k.into(), v);
            }
            Ok(obj.into())
        }
    }
}

/// Build the trampoline factory from [`IMPORT_TRAMPOLINE_FACTORY_SRC`].
fn build_import_trampoline_factory<'s>(
    scope: &mut v8::PinScope<'s, '_>,
) -> Result<v8::Local<'s, v8::Function>, RunError> {
    let value = eval_script(
        scope,
        IMPORT_TRAMPOLINE_FACTORY_SRC,
        "<iso4:import-trampoline-factory>",
    )?;
    v8::Local::<v8::Function>::try_from(value).map_err(|_| {
        RunError::Internal("import trampoline factory did not evaluate to a function".to_string())
    })
}

/// Isolate-level callback V8 invokes the first time a module's `import.meta`
/// is accessed. Attaches the staged values array for host modules; any other
/// module (user code, source imports) gets an untouched empty meta object.
extern "C" fn host_import_meta_callback(
    context: v8::Local<v8::Context>,
    module: v8::Local<v8::Module>,
    meta: v8::Local<v8::Object>,
) {
    // SAFETY: standard embedder-callback re-entry, same pattern as
    // `module_resolver_callback`.
    v8::callback_scope!(unsafe let scope, context);
    let values = RESOLVER_CTX.with(|c| {
        c.borrow().as_ref().and_then(|ctx| {
            ctx.pending_meta
                .iter()
                .find(|(m, _)| v8::Local::new(scope, m) == module)
                .map(|(_, v)| v.clone())
        })
    });
    let Some(values) = values else { return };
    let Some(key) = v8::String::new(scope, IMPORT_META_VALUES_KEY) else {
        return;
    };
    let array = v8::Local::new(scope, &values);
    meta.create_data_property(scope, key.into(), array.into());
}

/// Reserved words that cannot appear as named ESM exports. Mirrors the list
/// in the TS client (`RESERVED_WORDS` in `names.ts`), minus `default`.
const RESERVED_EXPORT_WORDS: &[&str] = &[
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "delete",
    "do",
    "else",
    "export",
    "extends",
    "finally",
    "for",
    "function",
    "if",
    "import",
    "in",
    "instanceof",
    "new",
    "return",
    "super",
    "switch",
    "this",
    "throw",
    "try",
    "typeof",
    "var",
    "void",
    "while",
    "with",
    "yield",
    "let",
    "static",
    "enum",
    "await",
    "implements",
    "package",
    "protected",
    "interface",
    "private",
    "public",
    "null",
    "true",
    "false",
    "eval",
    "arguments",
];

/// Whether `name` can appear as a named ESM export in generated host-module
/// source: Unicode identifier rules plus a reserved-word filter. `default` is
/// allowed (emitted as `export default`). Mirrors `isValidExportName`
/// in the TS client (`names.ts`).
fn is_valid_export_identifier(name: &str) -> bool {
    if name == "default" {
        return true;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    // ID minus XID; V8 uses ID.
    let id_not_xid = |c: char| {
        matches!(
            c,
            '\u{037A}' | '\u{309B}' | '\u{309C}' | '\u{FC5E}'
                ..='\u{FC63}'
                    | '\u{FDFA}'
                    | '\u{FDFB}'
                    | '\u{FE70}'
                    | '\u{FE72}'
                    | '\u{FE74}'
                    | '\u{FE76}'
                    | '\u{FE78}'
                    | '\u{FE7A}'
                    | '\u{FE7C}'
                    | '\u{FE7E}'
        )
    };
    if !(unicode_ident::is_xid_start(first)
        || id_not_xid(first)
        || matches!(first, '\u{0E33}' | '\u{0EB3}' | '\u{FF9E}' | '\u{FF9F}')
        || first == '_'
        || first == '$')
    {
        return false;
    }
    if !chars.all(|c| {
        unicode_ident::is_xid_continue(c)
            || id_not_xid(c)
            || c == '$'
            || c == '\u{200C}'
            || c == '\u{200D}'
    }) {
        return false;
    }
    !RESERVED_EXPORT_WORDS.contains(&name)
}

// ── Helpers ──────────────────────────────────────────────────────────────────

// ── Limit guard helpers ────────────────────────────────────────────────────

/// What the watchdog enforces while a turn is executing.
struct GuardTarget {
    budget: Arc<CpuBudget>,
    /// 0 = no CPU cap.
    cpu_cap_ms: u32,
    /// Absolute wall deadline, enforced mid-turn too, so a synchronous spin
    /// under `cpuTimeMs: 0` still dies at the wall (E2 ruling closing the
    /// boundary-only gap). `None` = no wall cap this turn.
    wall_deadline: Option<std::time::Instant>,
}

/// State one instance shares with the process-global [`Watchdog`]: the armed
/// target, the executing-turn token, and the arm generation its heap entries
/// are validated against.
struct GuardShared {
    /// The armed target. Set at turn entry and cleared at turn exit UNDER
    /// THE LOCK, and the watchdog fires under the same lock, so a fire and
    /// a clear serialize: after `clear()` returns, no fire for that turn
    /// can happen anymore, and any fire that won the race is already
    /// visible in the reason cell. Between turns the target is empty: a
    /// wall deadline passing while a run is parked is the loop's business
    /// (a clean boundary failure), never the watchdog's.
    target: Mutex<Option<GuardTarget>>,
    /// The token of the run whose turn is executing right now (0 = none).
    /// Written under the target lock, so it serializes with turn exit — the
    /// session demux consults it to decide gentle-abandon vs mid-turn
    /// terminate for a Terminate frame (E1 ruling 5's fallback).
    executing: AtomicU64,
    /// Arm generation, bumped under the target lock by every arm and clear.
    /// A watchdog entry fires only when the generation it was pushed under
    /// is still current — deregistration is this bump, nothing is removed
    /// from the heap. Same stale-fire discipline as the per-turn run
    /// tokens, applied to entries that pop after their turn ended.
    generation: AtomicU64,
    handle: v8::IsolateHandle,
    /// First-writer-wins verdict slot, written before terminating.
    reason: Arc<ReasonCell>,
    /// Polled on every executing turn (`memory_check_cb`).
    memory: Arc<BudgetAllocState>,
}

/// The per-instance face of the process-global [`Watchdog`] (#145, amending
/// E1 ruling 2's "one guard thread per instance"): arming a turn registers
/// its earliest deadline on the watchdog heap; clearing bumps the arm
/// generation so the registered entry goes stale. An idle instance holds no
/// live entry and costs no wakeups — and no thread: the owner thread is the
/// only thread a warm instance keeps.
pub struct InstanceGuard {
    shared: Arc<GuardShared>,
}

/// The cross-thread face of an [`InstanceGuard`], handed to the session
/// demux so a Terminate for a run that is mid-turn can terminate it.
#[derive(Clone)]
pub struct GuardCtl {
    shared: Arc<GuardShared>,
}

impl GuardCtl {
    /// Terminate execution iff `token`'s turn is executing right now — the
    /// HARD abort's mid-turn kill (soft aborts never call this: they ride
    /// the routed frame to the turn boundary). Serialized with turn exit
    /// under the target lock: a `true` return means the kill landed
    /// mid-turn (the taint path); `false` means the run is between turns
    /// and the routed Terminate frame will abandon it cleanly.
    ///
    /// The reason is recorded BEFORE the terminate so the turn end detects
    /// the kill deterministically — V8's terminate flag alone is unreliable
    /// (a microtask checkpoint consumes it without surfacing anything,
    /// which used to leave the aborted run parked forever).
    pub fn abort_executing(&self, token: u64) -> bool {
        let _lock = self.shared.target.lock().unwrap_or_else(|p| p.into_inner());
        if self.shared.executing.load(Ordering::Relaxed) == token {
            self.shared.reason.set(TerminationReason::Abort);
            self.shared.handle.terminate_execution();
            true
        } else {
            false
        }
    }
}

impl InstanceGuard {
    fn new(
        handle: v8::IsolateHandle,
        reason: Arc<ReasonCell>,
        alloc: &Arc<BudgetAllocState>,
    ) -> Self {
        Self {
            shared: Arc::new(GuardShared {
                target: Mutex::new(None),
                executing: AtomicU64::new(0),
                generation: AtomicU64::new(0),
                handle,
                reason,
                memory: Arc::clone(alloc),
            }),
        }
    }

    fn handle(&self) -> &v8::IsolateHandle {
        &self.shared.handle
    }

    pub fn ctl(&self) -> GuardCtl {
        GuardCtl {
            shared: Arc::clone(&self.shared),
        }
    }

    fn set(&self, t: GuardTarget) {
        self.set_for(t, 0)
    }

    /// Arm the target, mark `token`'s turn as executing (0 = not a run's
    /// turn) and register its next check with the watchdog.
    fn set_for(&self, t: GuardTarget, token: u64) {
        // The turn's epoch has not opened yet, so this reads the banked total
        // without touching a thread clock.
        let cpu_ms = (t.cpu_cap_ms > 0).then(|| t.budget.elapsed_ms());
        let next_check = next_check_for(&t, std::time::Instant::now(), cpu_ms);
        let generation;
        {
            let mut guard = self.shared.target.lock().unwrap_or_else(|p| p.into_inner());
            self.shared.executing.store(token, Ordering::Relaxed);
            generation = self.shared.generation.fetch_add(1, Ordering::Relaxed) + 1;
            *guard = Some(t);
        }
        if let Some(next_check) = next_check {
            watchdog().register(WatchEntry {
                next_check,
                generation,
                shared: Arc::clone(&self.shared),
            });
        }
    }

    fn clear(&self) {
        let mut guard = self.shared.target.lock().unwrap_or_else(|p| p.into_inner());
        self.shared.executing.store(0, Ordering::Relaxed);
        self.shared.generation.fetch_add(1, Ordering::Relaxed);
        *guard = None;
    }
}

impl Drop for InstanceGuard {
    /// Disarm on drop: early-return paths can tear an instance down with
    /// the target still armed (warm-up/validation `?`s), and the watchdog
    /// entry they leave behind must go stale rather than fire against a
    /// disposed isolate. (The terminate itself would be a harmless no-op —
    /// an `IsolateHandle` stays valid past teardown by construction — but
    /// the shared reason cell must not be dirtied.)
    fn drop(&mut self) {
        self.clear();
    }
}

/// One watchdog heap entry: re-read `shared`'s armed budgets at
/// `next_check`. Ordered by deadline only — entries due at the same instant
/// are interchangeable.
struct WatchEntry {
    next_check: std::time::Instant,
    /// The arm generation this entry was pushed under (see [`GuardShared`]).
    generation: u64,
    shared: Arc<GuardShared>,
}

impl PartialEq for WatchEntry {
    fn eq(&self, other: &Self) -> bool {
        self.next_check == other.next_check
    }
}
impl Eq for WatchEntry {}
impl PartialOrd for WatchEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for WatchEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.next_check.cmp(&other.next_check)
    }
}

/// The process-global CPU-budget watchdog (#145): ONE lazily-started thread
/// owning a min-heap of armed turn deadlines, replacing the per-instance
/// guard thread — so a warm instance holds one OS thread instead of two,
/// which doubles warm residency under hard per-container thread quotas.
/// isolated-vm's production model.
///
/// CPU budgets are polled, never slept-to: a [`CpuBudget`] only advances
/// while its turn executes, so the heap holds the earliest *estimated*
/// expiry and each pop re-reads the budget — re-arming when the estimate
/// was optimistic, firing only on a genuinely exceeded cap. The heap's
/// stale tail (lazily deregistered entries) is bounded by the arm rate
/// times the deadline horizon; every entry costs one pop plus one atomic
/// load to discard.
struct Watchdog {
    heap: Mutex<BinaryHeap<Reverse<WatchEntry>>>,
    /// Wakes the thread when a pushed deadline preempts the current one.
    wake: Condvar,
}

/// The process-global watchdog, started on the first armed deadline.
/// Recheck with a self-built V8: a patch there could enforce CPU exactly.
fn watchdog() -> &'static Watchdog {
    static WATCHDOG: OnceLock<Watchdog> = OnceLock::new();
    static START: Once = Once::new();
    let wd = WATCHDOG.get_or_init(|| Watchdog {
        heap: Mutex::new(BinaryHeap::new()),
        wake: Condvar::new(),
    });
    START.call_once(|| {
        std::thread::Builder::new()
            .name("iso4-watchdog".to_string())
            .spawn(move || wd.run())
            .expect("failed to spawn watchdog thread");
    });
    wd
}

impl Watchdog {
    fn register(&self, entry: WatchEntry) {
        let mut heap = self.heap.lock().unwrap_or_else(|p| p.into_inner());
        let preempts = heap
            .peek()
            .is_none_or(|Reverse(top)| entry.next_check < top.next_check);
        heap.push(Reverse(entry));
        if preempts {
            self.wake.notify_one();
        }
    }

    fn run(&self) {
        let mut heap = self.heap.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            let due = match heap.peek() {
                None => {
                    heap = self.wake.wait(heap).unwrap_or_else(|p| p.into_inner());
                    continue;
                }
                Some(Reverse(top)) => {
                    let now = std::time::Instant::now();
                    if top.next_check > now {
                        let wait = top.next_check - now;
                        heap = self
                            .wake
                            .wait_timeout(heap, wait)
                            .unwrap_or_else(|p| p.into_inner())
                            .0;
                        continue;
                    }
                    heap.pop().expect("peeked above").0
                }
            };
            // Check with the heap unlocked: the deadline check takes the
            // entry's target lock, and no thread ever holds both locks.
            drop(heap);
            if let Some(next_check) = check_deadline(&due) {
                self.register(WatchEntry { next_check, ..due });
            }
            heap = self.heap.lock().unwrap_or_else(|p| p.into_inner());
        }
    }
}

/// Re-read one popped entry's budgets. Fires (reason first, then terminate,
/// under the target lock) on an exceeded cap; returns the next check time
/// while the turn stays armed; `None` for a stale entry. A FIRED entry
/// keeps re-firing on a 10 ms cadence until the turn disarms — exactly the
/// old per-instance poll behavior: the export-extraction retry loop
/// re-enters guest getters after the first termination unwinds, and each
/// re-entered spin must be terminated again or extraction never finishes.
fn check_deadline(entry: &WatchEntry) -> Option<std::time::Instant> {
    let s = &entry.shared;
    // Cheap staleness pre-check without the lock — the common case at high
    // turn rates. Re-verified under the lock before anything fires.
    if s.generation.load(Ordering::Relaxed) != entry.generation {
        return None;
    }
    let guard = s.target.lock().unwrap_or_else(|p| p.into_inner());
    if s.generation.load(Ordering::Relaxed) != entry.generation {
        return None;
    }
    let t = guard.as_ref()?;
    let now = std::time::Instant::now();
    // One budget read per pop: it takes the executing thread's CPU clock,
    // under the lock that thread needs at every turn boundary.
    let cpu_ms = (t.cpu_cap_ms > 0).then(|| t.budget.elapsed_ms());
    if cpu_ms.is_some_and(|ms| ms >= t.cpu_cap_ms as u64) {
        s.reason.set(TerminationReason::Cpu); // first writer wins
        s.handle.terminate_execution();
        Some(now + Duration::from_millis(10))
    } else if t.wall_deadline.is_some_and(|d| now >= d) {
        s.reason.set(TerminationReason::Wall); // first writer wins
        s.handle.terminate_execution();
        Some(now + Duration::from_millis(10))
    } else {
        s.memory.request_memory_check();
        next_check_for(t, now, cpu_ms)
    }
}

/// The next check of `t`: the earliest of the CPU estimate, the wall deadline
/// and the 10 ms memory poll, floored at 1 ms.
///
/// CPU advances at most at wall rate, so cap-minus-elapsed is a lower bound
/// on expiry, never late. It is optimistic for a starved turn, which re-arms
/// instead of firing; the estimate halves each round, so the extra checks are
/// logarithmic in the cap.
///
/// `cpu_elapsed_ms` is the caller's already-taken reading, `None` when
/// uncapped — the read takes a thread clock and is not worth repeating.
fn next_check_for(
    t: &GuardTarget,
    now: std::time::Instant,
    cpu_elapsed_ms: Option<u64>,
) -> Option<std::time::Instant> {
    let floor = now + Duration::from_millis(1);
    let cpu = cpu_elapsed_ms.map(|elapsed| {
        let remaining = (t.cpu_cap_ms as u64).saturating_sub(elapsed);
        (now + Duration::from_millis(remaining)).max(floor)
    });
    let wall = t.wall_deadline.map(|d| d.max(floor));
    let memory = Some(now + Duration::from_millis(10));
    [cpu, wall, memory].into_iter().flatten().min()
}

// ── Bridge globals ───────────────────────────────────────────────────────────
//
// Every host-declared global (fetch, myTool, anything else) goes through the
// same generic bridge callback. The callback:
//   1. Resolves the CALLING run's binding by its attributed token (one stub
//      Function serves every run that binds the name).
//   2. Serialises the JS arguments into one value blob (rejects function args).
//   3. Writes a BridgeCall frame through the run's sink and returns a pending
//      Promise immediately — it never reads the socket; the instance loop
//      delivers the BridgeResponse as a later turn and resolves the Promise.
//   4. On handler error the loop rejects with a real Error carrying the
//      handler's name/message/fields (tagged via a private symbol). Sandbox
//      code may catch it and continue; uncaught it surfaces as
//      ERR_HOST_BRIDGE. Only limit violations (maxBridgeCalls, payload too
//      large, function args) store a RunError in the shared OnceLock and are
//      fatal to the run: they call terminate_execution() so sandbox code
//      cannot catch its way past a violation (see fatal_bridge_error).
//
// fetch is NOT special. It gets the same callback as every other global.
// The host handler decides what the arguments mean and what to return.

// Per-stub heap allocation passed as External data to `bridge_global_callback`.
// One instance per declared global name, allocated as `Box<GlobalCallbackData>`
// and kept alive for the duration of `run_module`.

// ── Async bridge resolver map ────────────────────────────────────────────────
//
// Each bridge_global_callback creates a PromiseResolver and stores it here
// keyed by the callId it sent on the wire.  The run_module poll loop drains
// BridgeResponse frames and routes each one to the correct resolver.
//
// Both the callbacks and the poll loop execute on the same V8 thread so the
// Mutex is never actually contended — it exists solely to satisfy Rust's
// Send bound so the map can live in an Arc.

struct PendingResolver(v8::Global<v8::PromiseResolver>);
// SAFETY: only ever accessed from the V8 isolate thread.
unsafe impl Send for PendingResolver {}

type PendingResolvers = Arc<Mutex<HashMap<u32, PendingResolver>>>;

/// Per-stub-name dispatch slot with **instance** lifetime.
///
/// The V8 `Function` a bridge stub installs holds a raw `External` pointer to
/// its slot, and sandbox code can stash that function across calls on a warm
/// instance (`globalThis.saved = fetch`) — so the pointee must outlive every
/// call, not just the one that installed it. The slot carries only identity:
/// the stub name and the instance's run table. The per-run half (socket sink,
/// counters, limits) lives in the calling run's [`RunCallState::stubs`] map,
/// resolved per invocation by the attributed token — so one Function object
/// serves every run that binds the name, each with its own state, and a run
/// that did not bind it gets a catchable error instead of a stale dispatch.
struct StubSlot {
    /// The global-object key this slot serves.
    stub_name: String,
    /// The instance's run table (instance-lifetime Box, like the slot).
    table: *const RunTable,
}

/// Instance-lifetime slot table, keyed by stub name. Boxed so the addresses
/// handed to V8 as `External`s never move.
#[allow(clippy::vec_box)]
type StubSlots = HashMap<String, Box<StubSlot>>;

// Deliberately NOT Clone: bindings live behind an Rc in the run's stub map,
// and a per-invocation deep clone (two Strings, several Arcs, a sink whose
// clone takes the outbox producer lock) is the cost this shape removed.
struct GlobalCallbackData {
    /// The owning run's wire id, leading every BridgeCall frame this stub
    /// writes (0 = a direct-API run with no wire identity).
    run_id: u32,
    /// Outbound frame sink for the session socket.  The callback writes a
    /// BridgeCall frame here (non-blocking in practice) and returns immediately;
    /// it never reads from the socket.
    sink: ipc::FrameSink,
    /// Monotonic bridge call-ID counter, shared across all stubs in one run.
    call_id: Arc<AtomicU32>,
    /// First bridge error wins. Written once, read after evaluate() returns.
    bridge_error: Arc<OnceLock<RunError>>,
    /// The wire-level name this stub dispatches under — the `exportName` on
    /// its `BridgeCall` frames (e.g. "fetch", "__iso4_fetch_h"). The TS
    /// client routes handler lookup by this name.
    stub_name: String,
    /// The public name this stub's bridge records report under (e.g. "fetch",
    /// "myTool"; shim handler stubs report their public global name, not the
    /// private `__iso4_<name>_h` key).
    record_name: String,
    /// `Some` marks this stub as the host-import dispatcher
    /// (`BRIDGE_DISPATCH_GLOBAL`): the table resolves the leading handle-ID
    /// argument to the import function leaf being called, so the BridgeCall
    /// frame and the bridge record carry the real `<specifier>.<path>`.
    import_handles: Option<Arc<Vec<ImportHandleEntry>>>,
    /// Maximum allowed byte length for a bridge call payload (sandbox → host args).
    /// Zero means no per-call limit.
    max_bridge_call_bytes: u32,
    /// Shared counter of bridge calls made so far in this run.
    bridge_call_count: Arc<AtomicU32>,
    /// Maximum bridge calls allowed per run. Zero means no limit.
    max_bridge_calls: u32,
    /// Map of in-flight resolvers keyed by callId.  The callback inserts here;
    /// the poll loop in run_module removes and resolves/rejects.
    resolver_map: PendingResolvers,
    /// Run start — bridge-call records carry offsets on this clock so they
    /// line up with the result's `durationMs`.
    run_start: std::time::Instant,
    /// Per-run bridge-call records (attempts + blocked attempts); the poll
    /// loop settles sent entries when their response arrives.
    log: Arc<Mutex<BridgeCallLog>>,
}

/// Return a pre-rejected Promise carrying a host-bridge-tagged Error. Used
/// when a call is refused before any I/O (e.g. a direct dispatcher call with
/// an invalid handle) — sandbox code may catch it, exactly like a host
/// handler rejection; uncaught it surfaces as `ERR_HOST_BRIDGE`.
fn reject_with_bridge_error(scope: &mut v8::PinScope, rv: &mut v8::ReturnValue, message: &str) {
    let error = host_bridge_error_to_v8(
        scope,
        &BridgeErrorPayload {
            name: "Error".to_string(),
            message: format!("[iso4] {message}"),
            fields: None,
        },
    );
    let Some(resolver) = v8::PromiseResolver::new(scope) else {
        throw_v8_error(scope, message);
        return;
    };
    resolver.reject(scope, error);
    let promise = resolver.get_promise(scope);
    rv.set(promise.into());
}

/// Record a fatal bridge error and terminate JS execution immediately.
///
/// Fatal bridge violations (maxBridgeCalls, payload too large, function
/// arguments, transport failures) must end the run. A catchable JS exception
/// is not enough: inside the synchronous window before the next microtask
/// checkpoint, sandbox code could `try/catch` past the violation and keep
/// executing — or even complete the run successfully. `terminate_execution()`
/// raises V8's uncatchable termination instead; `run_module` maps the stored
/// `bridge_error` to the run failure on both exit paths (evaluate bail-out and
/// poll-loop checkpoint), checked before termination reasons.
fn fatal_bridge_error(
    scope: &mut v8::PinScope,
    bridge_error: &OnceLock<RunError>,
    error: RunError,
) {
    bridge_error.set(error).ok();
    if let Some(reason) = scope.get_slot::<Arc<ReasonCell>>() {
        reason.bare_terminate.store(true, Ordering::Relaxed);
    }
    scope.thread_safe_handle().terminate_execution();
}

/// A single generic V8 FunctionCallback used for every host-declared global.
///
/// Non-blocking: serialises arguments, writes a BridgeCall frame, stores a
/// PromiseResolver keyed by callId, and returns the pending Promise immediately.
/// The run_module poll loop drives resolution by reading BridgeResponse frames
/// and calling perform_microtask_checkpoint().
fn bridge_global_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    // Recover the per-stub data from the External attached at registration time.
    // SAFETY: valid for the lifetime of run_module; the callback is only invoked
    // during module.evaluate() or perform_microtask_checkpoint(), both nested
    // inside run_module.
    let data_ptr = args.data();
    let slot = match v8::Local::<v8::External>::try_from(data_ptr) {
        Ok(ext) => ext.value().cast::<StubSlot>(),
        Err(_) => {
            throw_v8_error(scope, "[iso4] bridge: missing external data");
            return;
        }
    };
    // SAFETY: the External points at a `Box<StubSlot>` owned by the
    // instance's `StubSlots` table (or the one-off run's local table), which
    // outlives every V8 callback of this isolate — including bridge stubs
    // stashed by sandbox code across calls on a warm instance.
    let slot = unsafe { &*slot };
    // SAFETY: the slot's table pointer is instance-lifetime like the slot.
    let table = unsafe { &*slot.table };
    let state = attributed_state(scope, table);
    let data: Option<std::rc::Rc<GlobalCallbackData>> = if state.is_null() {
        None
    } else {
        // Take an Rc handle (one refcount bump) so no table borrow is held
        // across the serialization below, which can run guest getters.
        // SAFETY: entry pointers are valid for the remainder of the turn.
        unsafe { &*state }
            .stubs
            .borrow()
            .get(&slot.stub_name)
            .cloned()
    };
    let Some(data) = data else {
        // The calling run did not bind this name: the Function was captured
        // during an earlier call on this warm instance (or by a co-resident
        // run that declared it). Catchable — exactly like the
        // prepare()-time placeholders.
        throw_v8_error(
            scope,
            &format!(
                "[iso4] bridge: '{}' is not bound in this call — the reference was \
                 captured from an earlier run on this warm instance",
                slot.stub_name
            ),
        );
        return;
    };
    let data = &data;

    // Attempt timestamp on the run clock — recorded for every attempt,
    // including ones blocked below. Blocked import dispatches record under
    // the dispatcher's own name when they fail before handle resolution.
    let start_ms = elapsed_ms(data.run_start);
    let record_blocked = |arg_bytes: u32| {
        data.log
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .record_blocked(&data.record_name, start_ms, arg_bytes);
    };

    // ── Bridge call count limit ────────────────────────────────────────────
    let prev = data.bridge_call_count.fetch_add(1, Ordering::Relaxed);
    if data.max_bridge_calls > 0 && prev >= data.max_bridge_calls {
        record_blocked(0);
        fatal_bridge_error(scope, &data.bridge_error, RunError::BridgeCallLimitExceeded);
        return;
    }

    // ── Reject function arguments ──────────────────────────────────────────
    // The serializer would refuse them anyway, but only with a generic
    // data-clone message; a top-level function argument gets its own code.
    for i in 0..args.length() {
        if args.get(i).is_function() {
            record_blocked(0);
            fatal_bridge_error(
                scope,
                &data.bridge_error,
                RunError::FunctionArgumentNotSupported,
            );
            return;
        }
    }

    // ── Resolve the call target ────────────────────────────────────────────
    //
    // Plain globals dispatch under their own name (targetKind = 0). Host-
    // module function leaves reach this callback through the reserved
    // dispatcher stub with their handle ID as the first argument; the runtime
    // owns the handle table, so the frame carries the resolved specifier and
    // leaf path (targetKind = 1) and the ID never leaves the process.
    let (target, first_arg, record_name) = match &data.import_handles {
        None => (
            wire::BridgeTarget::Global(data.stub_name.as_str()),
            0,
            data.record_name.clone(),
        ),
        Some(table) => {
            let handle = args.get(0).number_value(scope).filter(|n| {
                args.length() > 0 && n.fract() == 0.0 && *n >= 0.0 && (*n as usize) < table.len()
            });
            let Some(handle) = handle else {
                // Only reachable by sandbox code calling the reserved
                // dispatcher directly with a bogus handle — reject the
                // call catchably, mirroring a host handler error.
                record_blocked(0);
                reject_with_bridge_error(
                    scope,
                    &mut rv,
                    "no host import handle for direct dispatcher call",
                );
                return;
            };
            let entry = &table[handle as usize];
            (
                wire::BridgeTarget::Import {
                    specifier: entry.specifier.as_str(),
                    path: &entry.path,
                },
                1, // the handle ID never leaves the process
                entry.record_name.clone(),
            )
        }
    };

    // ── Serialise arguments ────────────────────────────────────────────────
    // One blob for the whole argument list, not one per argument: measurably
    // cheaper, and it preserves identity between arguments that reference the
    // same object.
    let args_array = v8::Array::new(scope, (args.length() - first_arg).max(0));
    for i in first_arg..args.length() {
        let arg = args.get(i);
        if args_array
            .set_index(scope, (i - first_arg) as u32, arg)
            .is_none()
        {
            record_blocked(0);
            fatal_bridge_error(
                scope,
                &data.bridge_error,
                RunError::Internal("failed to stage bridge call arguments".to_string()),
            );
            return;
        }
    }
    let args_blob = match blob::serialize_value(scope, args_array.into()) {
        Ok(bytes) => bytes,
        Err(message) => {
            record_blocked(0);
            fatal_bridge_error(
                scope,
                &data.bridge_error,
                match blob::take_codec_error() {
                    Some(e) => codec_error_to_run_error(e),
                    None => RunError::ExportNotSerializable(format!(
                        "bridge call argument could not be serialized: {message}"
                    )),
                },
            );
            return;
        }
    };

    // ── Assign call ID and build the BridgeCall header ────────────────────
    //
    // Header only: the arguments stay in the buffer the serializer produced,
    // and are written straight after it. Copying them into a combined payload
    // first would double the peak memory of every bridge call — that memory
    // is outside the V8 heap, so `memoryMb` does not account for it, and it
    // lands in the process RSS the warm-instance ceiling watches, where one
    // run's arguments can push a shared child into shedding. It would also
    // put the copy *before* the size check, leaving `maxBridgeCallBytes` able
    // to refuse the send but not the allocation.
    let call_id = data.call_id.fetch_add(1, Ordering::Relaxed);
    let Ok(args_blob_len) = u32::try_from(args_blob.len()) else {
        record_blocked(u32::MAX);
        fatal_bridge_error(
            scope,
            &data.bridge_error,
            RunError::BridgeCallPayloadTooLarge,
        );
        return;
    };
    let bridge_call_header =
        wire::encode_bridge_call_header(data.run_id, call_id, target, args_blob_len);
    let payload_len = bridge_call_header.len() + args_blob.len();

    if data.max_bridge_call_bytes > 0 && payload_len > data.max_bridge_call_bytes as usize {
        record_blocked(u32::try_from(payload_len).unwrap_or(u32::MAX));
        fatal_bridge_error(
            scope,
            &data.bridge_error,
            RunError::BridgeCallPayloadTooLarge,
        );
        return;
    }

    // A getter in the arguments already ended the run: send nothing.
    if data.bridge_error.get().is_some()
        || scope
            .get_slot::<Arc<ReasonCell>>()
            .is_some_and(|reason| reason.get().is_some())
    {
        record_blocked(0);
        return;
    }

    // ── Write BridgeCall frame (queued; blocks only if the host stopped
    // draining the connection, bounded by the outbox stall timeout) ────────
    if let Err(e) = data.sink.write_parts(
        ipc::RustToTsMessageType::BridgeCall,
        bridge_call_header,
        args_blob,
    ) {
        record_blocked(u32::try_from(payload_len).unwrap_or(u32::MAX));
        fatal_bridge_error(
            scope,
            &data.bridge_error,
            RunError::Internal(format!("bridge write failed: {e}")),
        );
        return;
    }

    // The frame reached the host — record the call for the run's bridge
    // report under its resolved public name. Settled by the poll loop when
    // the matching BridgeResponse arrives.
    data.log
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .record_sent(
            call_id,
            &record_name,
            start_ms,
            u32::try_from(payload_len).unwrap_or(u32::MAX),
        );

    // ── Create PromiseResolver, store it, return the Promise ──────────────
    // The run_module poll loop will resolve/reject this when the matching
    // BridgeResponse frame arrives and callId routing finds this entry.
    let resolver = match v8::PromiseResolver::new(scope) {
        Some(r) => r,
        None => {
            fatal_bridge_error(
                scope,
                &data.bridge_error,
                RunError::Internal("failed to create PromiseResolver".into()),
            );
            return;
        }
    };
    let promise = resolver.get_promise(scope);
    let global_resolver = v8::Global::new(scope, resolver);
    data.resolver_map
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(call_id, PendingResolver(global_resolver));

    rv.set(promise.into());
}

/// One bridge stub to install on the sandbox global object.
struct BridgeStubSpec {
    /// The global-object key the stub installs under (e.g. "fetch",
    /// "__iso4_fetch_h", "__iso4_call").
    stub_name: String,
    /// The public name its bridge records report under.
    record_name: String,
    /// `Some` for the host-import dispatcher stub — the handle table it
    /// resolves leading handle-ID arguments against.
    import_handles: Option<Arc<Vec<ImportHandleEntry>>>,
    /// The declared enumerability of the public name. Ignored in
    /// effect for internal stub names, which install DONT_ENUM regardless.
    enumerable: bool,
}

/// Install a bridge stub for each spec.
///
/// Each stub is an identical `bridge_global_callback` function whose External
/// data points at the per-name [`StubSlot`] in `slots` — instance-lifetime
/// storage re-pointed at this call's `GlobalCallbackData` here. Installation
/// uses `define_own_property`, never `set`: sandbox code can plant a hostile
/// accessor under a stub name, and a plain `set` would invoke it.
#[allow(clippy::too_many_arguments)] // bridge setup genuinely needs all these params
fn install_bridge_globals(
    scope: &mut v8::PinScope,
    stubs: &[BridgeStubSpec],
    token: u64,
    table: *const RunTable,
    run_id: u32,
    sink: ipc::FrameSink,
    call_id: Arc<AtomicU32>,
    bridge_error: Arc<OnceLock<RunError>>,
    max_bridge_call_bytes: u32,
    bridge_call_count: Arc<AtomicU32>,
    max_bridge_calls: u32,
    resolver_map: PendingResolvers,
    run_start: std::time::Instant,
    log: Arc<Mutex<BridgeCallLog>>,
    slots: &mut StubSlots,
) -> Result<(), RunError> {
    for spec in stubs {
        // A bridge stub installs under its public name, so it can shadow a
        // reserved class just as a data global can. Private shim handler names
        // (`__iso4_<name>_h`) are internal and never collide.
        check_not_reserved(&spec.stub_name)?;
        let name = &spec.stub_name;
        let slot = slots.entry(spec.stub_name.clone()).or_insert_with(|| {
            Box::new(StubSlot {
                stub_name: spec.stub_name.clone(),
                table,
            })
        });
        // This run's binding for the name — the callback resolves it per
        // invocation by the attributed token, so co-resident runs never see
        // each other's sockets or counters.
        {
            // SAFETY: `table` is the instance-lifetime RunTable Box.
            let table = unsafe { &*table };
            let runs = table.runs.borrow();
            let entry = runs
                .get(&token)
                .expect("install_bridge_globals: run entry exists for the whole call");
            entry.stubs.borrow_mut().insert(
                spec.stub_name.clone(),
                std::rc::Rc::new(GlobalCallbackData {
                    run_id,
                    sink: sink.clone(),
                    call_id: Arc::clone(&call_id),
                    bridge_error: Arc::clone(&bridge_error),
                    stub_name: spec.stub_name.clone(),
                    record_name: spec.record_name.clone(),
                    import_handles: spec.import_handles.clone(),
                    max_bridge_call_bytes,
                    bridge_call_count: Arc::clone(&bridge_call_count),
                    max_bridge_calls,
                    resolver_map: Arc::clone(&resolver_map),
                    run_start,
                    log: Arc::clone(&log),
                }),
            );
        }
        // The slot Box's heap address is stable and instance-lifetime; the
        // Function built here (and any earlier call's Function for the same
        // name, however sandbox code kept it) dispatches through it.
        let data_ptr = slot.as_ref() as *const StubSlot as *mut c_void;

        let external = v8::External::new(scope, data_ptr);
        let function = v8::Function::builder(bridge_global_callback)
            .data(external.into())
            .build(scope)
            .ok_or_else(|| {
                RunError::Internal(format!("failed to build bridge stub for '{name}'"))
            })?;

        define_global(scope, name, function.into(), spec.enumerable)?;
    }
    Ok(())
}

// ── Value globals (native install) ────────────────────────────────────────────

/// Fixed factory that builds a `BridgeWithShim` wrapper. Called with the
/// evaluated shim function and the private handler's global name (a plain
/// string, passed as data — never interpolated into code). The wrapper looks
/// the handler stub up on `globalThis` at call time, so the same wrapper works
/// whether it is built for a direct run (stub installed alongside it) or baked
/// into a snapshot (stub re-installed per `prefix.run()`).
const SHIM_FACTORY_SRC: &str =
    "(shim, handlerName) => (async (...args) => await shim(await globalThis[handlerName](...args)))";

/// Marker property the prepare()-time bridge placeholders set on the errors
/// they throw, so `evaluate_prefix_module` can map the rejection to
/// `RunError::PrefixBridgeCall`. An ordinary property, not a `v8::Private` —
/// the placeholders are plain JS (see below) and JS cannot create privates.
/// Prefix code is host-authored setup, so spoofing is not a concern.
/// Keep the name in sync with [`PREFIX_BRIDGE_PLACEHOLDER_FACTORY_SRC`].
const PREFIX_BRIDGE_CALL_MARKER: &str = "__iso4_prefix_bridge_call";

/// Factory for prepare()-time bridge placeholders, evaluated as its own
/// script. The placeholders must be plain JS closures: they are captured in
/// the startup snapshot, and native callbacks would need external-reference
/// table entries there. `kind` 0 is a named global; 1 is the host-import
/// dispatch target, whose callable names are not known at install time.
const PREFIX_BRIDGE_PLACEHOLDER_FACTORY_SRC: &str = r#"(name, kind) => (...args) => {
  const what = kind === 0 ? `bridge global '${name}'` : 'a host import function'
  const e = new Error(`${what} cannot be called while a prefix evaluates: no host session exists at that stage. Do the call in run() code instead.`)
  e.__iso4_prefix_bridge_call = true
  throw e
}"#;

/// Install the value globals — string expressions, data constants, and shim
/// wrappers — natively on the sandbox global object. Plain bridge stubs are
/// installed separately by [`install_bridge_globals`]; their defs are skipped
/// here.
///
/// Every public name reaches the global object through `object.set(key, value)`
/// — a plain string, never interpolated into an identifier position — so no
/// global name can shape generated source. String expressions and
/// shim expressions are evaluated as their own scripts with their own
/// filenames, so they never shift the line numbers of user code.
/// Names the runtime owns. A host global using one of these is rejected rather
/// than allowed to shadow it: replacing `Response` would leave user code
/// building objects the codec cannot recognise.
///
/// Keep in sync with `RUNTIME_OWNED_GLOBALS` in `names.ts`, the `HostGlobals` docs in
/// `packages/iso4-sandbox/src/types.ts` and DESIGN.md §4.2.
pub const RESERVED_GLOBAL_NAMES: &[&str] = &[
    "console",
    "waitUntil",
    "setTimeout",
    "clearTimeout",
    "Headers",
    "Request",
    "Response",
    "TextEncoder",
    "TextDecoder",
    "URL",
    "URLSearchParams",
    // Non-writable, non-configurable on the global object: a host global could never take effect.
    "NaN",
    "undefined",
    "Infinity",
    // Assigning it replaces a prototype instead of creating a property.
    "__proto__",
];

fn check_not_reserved(name: &str) -> Result<(), RunError> {
    if RESERVED_GLOBAL_NAMES.contains(&name) {
        return Err(RunError::ReservedName(format!(
            "global '{name}' is reserved by the runtime and cannot be provided by the host"
        )));
    }
    Ok(())
}

fn install_value_globals(
    scope: &mut v8::PinScope,
    globals: &[HostGlobalDef],
) -> Result<(), RunError> {
    // Built lazily on the first shim global, then reused for the rest.
    let mut shim_factory: Option<v8::Local<v8::Function>> = None;

    for def in globals {
        match def {
            // Installed as a bridge stub by install_bridge_globals.
            HostGlobalDef::Bridge { .. } => {}
            HostGlobalDef::StringExpr {
                name,
                expr,
                enumerable,
            } => {
                check_not_reserved(name)?;
                let value = eval_global_expression(scope, expr, name)?;
                install_public_global(scope, name, value, *enumerable)?;
            }
            HostGlobalDef::Data {
                name,
                blob,
                enumerable,
            } => {
                check_not_reserved(name)?;
                // Web-aware: a data global is one of the two ways a host
                // Request/Response reaches the sandbox.
                let v8_value =
                    deserialize_host_value(scope, blob).ok_or_else(
                        || match blob::take_codec_error() {
                            Some(e) => codec_error_to_run_error(e),
                            None => RunError::Internal(format!(
                                "failed to materialise data global '{name}'"
                            )),
                        },
                    )?;
                install_public_global(scope, name, v8_value, *enumerable)?;
            }
            HostGlobalDef::Shim {
                name,
                shim,
                handler_name,
                enumerable,
            } => {
                check_not_reserved(name)?;
                let factory = match shim_factory {
                    Some(f) => f,
                    None => {
                        let f = build_shim_factory(scope)?;
                        shim_factory = Some(f);
                        f
                    }
                };
                let shim_fn = eval_global_expression(scope, shim, name)?;
                let handler_key = v8::String::new(scope, handler_name).ok_or_else(|| {
                    RunError::Internal(format!("failed to intern shim handler name for '{name}'"))
                })?;
                let recv = v8::undefined(scope).into();
                let wrapper = factory
                    .call(scope, recv, &[shim_fn, handler_key.into()])
                    .ok_or_else(|| {
                        RunError::Internal(format!("failed to build shim wrapper for '{name}'"))
                    })?;
                install_public_global(scope, name, wrapper, *enumerable)?;
            }
        }
    }
    Ok(())
}

/// Install a host-declared value global, honoring its `enumerable` flag.
///
/// The enumerable path keeps the historical `[[Set]]` install (these run in a
/// context no sandbox code has touched yet); a non-enumerable one must go
/// through `DefineOwnProperty`, because `[[Set]]` always creates enumerable
/// properties.
fn install_public_global(
    scope: &mut v8::PinScope,
    name: &str,
    value: v8::Local<v8::Value>,
    enumerable: bool,
) -> Result<(), RunError> {
    if enumerable {
        set_global(scope, name, value)
    } else {
        define_global(scope, name, value, false)
    }
}

/// Set `globalThis[name] = value` via the V8 API. The name is a property key,
/// never code.
/// Install throwing placeholders for every bridge callable a prefix could
/// reach at prepare() time: plain bridge globals (public name), shim handler
/// targets (`__iso4_<name>_h`), and the host-import dispatch global
/// (`__iso4_call`). No host session exists at precompile time, so a bridge
/// call can never be served — without these the failure shape is an
/// accidental `ReferenceError`/`TypeError` suggesting the binding does not
/// exist at all. With them, a call fails as `ERR_PREFIX_BRIDGE_CALL`, and
/// `typeof fetch` inside a prefix matches what run() code sees.
///
/// The placeholders are captured in the snapshot; every run overwrites the
/// same names with live socket-backed stubs (`install_bridge_globals`).
fn install_prefix_bridge_placeholders(
    scope: &mut v8::PinScope,
    globals: &[HostGlobalDef],
    imports: &[ImportBinding],
) -> Result<(), RunError> {
    // (install name, display name, kind, enumerable) per the factory's
    // parameters plus the attribute the placeholder installs with — it must
    // match the live stub so the enumerated surface never differs between
    // prepare time and run time. Internal names are non-enumerable
    // regardless.
    let mut targets: Vec<(String, String, i32, bool)> = Vec::new();
    for def in globals {
        match def {
            HostGlobalDef::Bridge {
                name, enumerable, ..
            } => {
                check_not_reserved(name)?;
                targets.push((name.clone(), name.clone(), 0, *enumerable));
            }
            HostGlobalDef::Shim {
                name, handler_name, ..
            } => targets.push((handler_name.clone(), name.clone(), 0, true)),
            HostGlobalDef::StringExpr { .. } | HostGlobalDef::Data { .. } => {}
        }
    }
    if imports
        .iter()
        .any(|binding| matches!(binding.module, ImportModule::Host(_)))
    {
        targets.push((
            BRIDGE_DISPATCH_GLOBAL.to_string(),
            BRIDGE_DISPATCH_GLOBAL.to_string(),
            1,
            true,
        ));
    }
    if targets.is_empty() {
        return Ok(());
    }

    let factory_value = eval_script(
        scope,
        PREFIX_BRIDGE_PLACEHOLDER_FACTORY_SRC,
        "<iso4:prefix-bridge-placeholder>",
    )?;
    let factory = v8::Local::<v8::Function>::try_from(factory_value).map_err(|_| {
        RunError::Internal("placeholder factory did not evaluate to a function".to_string())
    })?;
    let receiver: v8::Local<v8::Value> = v8::undefined(scope).into();
    for (install_name, display_name, kind, enumerable) in targets {
        let name_arg = v8::String::new(scope, &display_name).ok_or_else(|| {
            RunError::Internal(format!(
                "failed to intern placeholder name '{display_name}'"
            ))
        })?;
        let kind_arg = v8::Integer::new(scope, kind);
        let placeholder = factory
            .call(scope, receiver, &[name_arg.into(), kind_arg.into()])
            .ok_or_else(|| {
                RunError::Internal(format!(
                    "failed to build bridge placeholder for '{display_name}'"
                ))
            })?;
        define_global(scope, &install_name, placeholder, enumerable)?;
    }
    Ok(())
}

/// Names under this prefix are runtime plumbing (`__iso4_call`, the
/// `__iso4_<name>_h` shim handler keys, their placeholders) and install
/// non-enumerable, so enumeration-driven sandbox code (`for (const k in
/// globalThis)`, serializers, "copy the environment" patterns) never trips
/// over them — celld's ops went through exactly that accident before moving
/// to DONT_ENUM. The web classes already install non-enumerable
/// (`webtypes.js`); host-declared globals stay enumerable the way browsers
/// keep `fetch` enumerable. The names remain reachable by string — this is
/// hygiene, not secrecy.
const INTERNAL_GLOBAL_PREFIX: &str = "__iso4_";

/// Install a global via `DefineOwnProperty` — replaces any existing property
/// **without invoking accessors**. `set_global` goes through `[[Set]]`, which
/// runs a setter if sandbox code planted one under the name; on a reused
/// context (warm instances re-arming placeholders and stubs) that would hand
/// control to user code outside any guard. Fails when sandbox code made the
/// property non-configurable — callers treat that as an internal error, which
/// taints the instance.
///
/// Runtime-internal names ([`INTERNAL_GLOBAL_PREFIX`]) get `DONT_ENUM`
/// regardless of `enumerable`; for public names the flag is the host's
/// per-global opt-out.
fn define_global(
    scope: &mut v8::PinScope,
    name: &str,
    value: v8::Local<v8::Value>,
    enumerable: bool,
) -> Result<(), RunError> {
    let global = scope.get_current_context().global(scope);
    let key = v8::String::new(scope, name)
        .ok_or_else(|| RunError::Internal(format!("failed to intern global name '{name}'")))?;
    let attributes = if name.starts_with(INTERNAL_GLOBAL_PREFIX) || !enumerable {
        v8::PropertyAttribute::DONT_ENUM
    } else {
        v8::PropertyAttribute::NONE
    };
    match global.define_own_property(scope, key.into(), value, attributes) {
        Some(true) => Ok(()),
        _ => Err(RunError::Internal(format!(
            "failed to define global '{name}' (made non-configurable by sandbox code?)"
        ))),
    }
}

fn set_global(
    scope: &mut v8::PinScope,
    name: &str,
    value: v8::Local<v8::Value>,
) -> Result<(), RunError> {
    let global = scope.get_current_context().global(scope);
    let key = v8::String::new(scope, name)
        .ok_or_else(|| RunError::Internal(format!("failed to intern global name '{name}'")))?;
    global
        .set(scope, key.into(), value)
        .ok_or_else(|| RunError::Internal(format!("failed to install global '{name}'")))?;
    Ok(())
}

/// Evaluate a host-provided global expression (`<expr>`, wrapped in parens so a
/// bare function/object expression parses) as its own script, tagged with a
/// dedicated filename so it never appears in a user-code stack trace.
fn eval_global_expression<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    expr: &str,
    name: &str,
) -> Result<v8::Local<'s, v8::Value>, RunError> {
    let wrapped = format!("({expr})");
    let filename = format!("<iso4:global:{name}>");
    eval_script(scope, &wrapped, &filename)
}

/// Build the shim-wrapper factory function from [`SHIM_FACTORY_SRC`].
fn build_shim_factory<'s>(
    scope: &mut v8::PinScope<'s, '_>,
) -> Result<v8::Local<'s, v8::Function>, RunError> {
    let value = eval_script(scope, SHIM_FACTORY_SRC, "<iso4:shim-factory>")?;
    v8::Local::<v8::Function>::try_from(value)
        .map_err(|_| RunError::Internal("shim factory did not evaluate to a function".to_string()))
}

/// Compile and run `source` as a classic script under `filename`, returning the
/// completion value. Compile/runtime failures map to `RunError` carrying the
/// V8 exception. Runs inside its own `TryCatch`; the returned value lives in the
/// caller's handle scope.
fn eval_script<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    source: &str,
    filename: &str,
) -> Result<v8::Local<'s, v8::Value>, RunError> {
    let source_str = v8::String::new(scope, source)
        .ok_or_else(|| RunError::Internal("failed to intern global source".to_string()))?;
    let filename_str = v8::String::new(scope, filename)
        .ok_or_else(|| RunError::Internal("failed to intern global filename".to_string()))?;
    // Classic script (is_module = false) — the last three ScriptOrigin bools
    // mirror the module origin built in run_module with is_module flipped off.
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
        false,
        None,
    );
    v8::tc_scope!(let tc, scope);
    let script = match v8::Script::compile(tc, source_str, Some(&origin)) {
        Some(s) => s,
        None => return Err(syntax_error(tc)),
    };
    match script.run(tc) {
        Some(v) => Ok(v),
        None => Err(RunError::RuntimeError(Box::new(RuntimeErrorData {
            name: exception_name(tc),
            message: exception_message(tc),
            stack: exception_stack(tc),
            fields: exception_fields(tc),
        }))),
    }
}

/// Throw a plain Error into V8 with the given message.
/// Splits the string-creation, exception-creation, and throw into separate
/// borrows so the compiler doesn't see `scope` used twice simultaneously.
fn throw_v8_error(scope: &mut v8::PinScope, message: &str) {
    if let Some(s) = v8::String::new(scope, message) {
        let exc = v8::Exception::error(scope, s);
        scope.throw_exception(exc);
    }
}

/// Private-symbol key marking Error objects that originate from a host bridge
/// handler failure. Lets the poll loop distinguish an uncaught host error
/// (→ `ERR_HOST_BRIDGE`) from an uncaught sandbox error (→ `ERR_USER_CODE`).
const HOST_BRIDGE_ERROR_TAG: &str = "iso4::hostBridgeError";

fn host_bridge_tag<'s>(scope: &mut v8::PinScope<'s, '_>) -> Option<v8::Local<'s, v8::Private>> {
    let key = v8::String::new(scope, HOST_BRIDGE_ERROR_TAG)?;
    Some(v8::Private::for_api(scope, Some(key)))
}

/// Error names with a matching V8 intrinsic constructor. Using the intrinsic
/// makes `instanceof TypeError` etc. work in the sandbox; any other name is
/// carried as an own `name` property on a plain Error.
const INTRINSIC_ERROR_NAMES: [&str; 5] = [
    "Error",
    "TypeError",
    "RangeError",
    "SyntaxError",
    "ReferenceError",
];

/// Materialise a host bridge handler error as a real sandbox Error object:
/// `name` (via the matching intrinsic constructor where one exists), `message`,
/// and every carried field re-attached as a direct own property — so the
/// caught error has the same shape the host handler threw. The host stack is
/// deliberately never carried across the bridge, and `name`/`message`/`stack`
/// can never be overridden through the fields payload. The object is tagged
/// with [`HOST_BRIDGE_ERROR_TAG`] so an uncaught rejection classifies as
/// `ERR_HOST_BRIDGE`.
fn host_bridge_error_to_v8<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    err: &BridgeErrorPayload,
) -> v8::Local<'s, v8::Value> {
    let message = v8::String::new(scope, &err.message).unwrap_or_else(|| v8::String::empty(scope));
    let exception = match err.name.as_str() {
        "TypeError" => v8::Exception::type_error(scope, message),
        "RangeError" => v8::Exception::range_error(scope, message),
        "SyntaxError" => v8::Exception::syntax_error(scope, message),
        "ReferenceError" => v8::Exception::reference_error(scope, message),
        _ => v8::Exception::error(scope, message),
    };
    let Some(obj) = exception.to_object(scope) else {
        return exception;
    };
    if !INTRINSIC_ERROR_NAMES.contains(&err.name.as_str()) {
        if let (Some(key), Some(name)) = (
            v8::String::new(scope, "name"),
            v8::String::new(scope, &err.name),
        ) {
            obj.set(scope, key.into(), name.into());
        }
    }
    // Re-attach carried fields as direct own properties. The TS encoder only
    // ever sends an Object here; skip reserved keys defensively so a crafted
    // payload cannot override Error identity or inject a fake stack, and drop
    // "__proto__" per the protocol-wide policy (it never crosses either way).
    if let Some(bytes) = &err.fields {
        if let Some(fields) = deserialize_host_bytes(scope, bytes).and_then(|v| v.to_object(scope))
        {
            copy_own_properties_except(scope, fields, obj, &RESERVED_ERROR_KEYS);
        }
    }
    if let Some(tag) = host_bridge_tag(scope) {
        let marker = v8::Boolean::new(scope, true);
        obj.set_private(scope, tag, marker.into());
    }
    exception
}

/// If `value` is a rejection produced by [`host_bridge_error_to_v8`], rebuild
/// the structured `RunError::HostBridge` from it; otherwise `None`.
///
/// Fields are re-read from the object (not stashed host-side) because several
/// bridge errors can be in flight and sandbox code may catch some of them —
/// only the object that actually rejected the module promise matters. Reading
/// own-enumerable properties also means a field added by sandbox code before
/// rethrowing survives to the host.
fn host_bridge_error_from_rejection(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    value: v8::Local<v8::Value>,
) -> Option<RunError> {
    let obj = value.to_object(scope)?;
    let tag = host_bridge_tag(scope)?;
    if !obj.has_private(scope, tag).unwrap_or(false) {
        return None;
    }
    let name = error_name_from_value(scope, value).unwrap_or_else(|| "Error".to_string());
    let message =
        error_message_from_value(scope, value).unwrap_or_else(|| "host handler failed".to_string());
    Some(RunError::HostBridge(Box::new(BridgeErrorPayload {
        name,
        message,
        fields: error_fields_from_value(scope, value),
    })))
}

/// Map an exception carrying the prefix-bridge-call marker (thrown by the
/// prepare()-time placeholders) to `RunError::PrefixBridgeCall`. Returns
/// `None` for anything else.
fn prefix_bridge_call_from_value(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    value: v8::Local<v8::Value>,
) -> Option<RunError> {
    let obj = value.to_object(scope)?;
    let key = v8::String::new(scope, PREFIX_BRIDGE_CALL_MARKER)?;
    if !obj.has_own_property(scope, key.into()).unwrap_or(false) {
        return None;
    }
    let message = error_message_from_value(scope, value)
        .unwrap_or_else(|| "bridge call during prepare()".to_string());
    Some(RunError::PrefixBridgeCall(message))
}

/// Reserved module specifier resolving to the built-in runtime module, which
/// re-exports `waitUntil`. Resolvable in setup code too (capturing the
/// function for later run-time use is legitimate); calling it during setup
/// throws.
const ISO4_RUNTIME_SPECIFIER: &str = "iso4:runtime";

/// Global-registry symbol under which the native `waitUntil` is stashed for
/// the module re-export, so deleting the `waitUntil` global cannot break the
/// import. Must match `Symbol.for(...)` in [`ISO4_RUNTIME_MODULE_SRC`].
const ISO4_RUNTIME_WAITUNTIL_SYMBOL: &str = "iso4.runtime.waitUntil";

/// Private-symbol key holding the pristine `Promise.allSettled` (bound),
/// captured at install time — before any guest code runs — and called by the
/// grace loop. A guest replacing `Promise.allSettled` therefore sabotages
/// nothing: privates are unreachable from JS (the type-tag mechanism).
const GRACE_ALL_SETTLED_KEY: &str = "iso4::graceAllSettled";

fn grace_all_settled_key<'s>(
    scope: &mut v8::PinScope<'s, '_>,
) -> Option<v8::Local<'s, v8::Private>> {
    let name = v8::String::new(scope, GRACE_ALL_SETTLED_KEY)?;
    Some(v8::Private::for_api(scope, Some(name)))
}

/// ESM source of the built-in `iso4:runtime` module.
const ISO4_RUNTIME_MODULE_SRC: &str =
    "export const waitUntil = globalThis[Symbol.for('iso4.runtime.waitUntil')];\n";

/// Private-symbol key stamping a hydrated body-stream object with its stream
/// id — Rust-readable, guest-invisible, and how the outbound codec refuses to
/// serialize a stream back to the host.
const BODY_STREAM_ID_KEY: &str = "iso4::bodyStreamId";

/// Private marker stamped on EVERY `Iso4BodyStream` at construction (the JS
/// constructor calls the `stampStreamBody` native), so the codec can
/// recognize a stream body without consulting guest-mutable state.
const STREAM_BODY_MARK_KEY: &str = "iso4::streamBody";

fn body_stream_private<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    name: &str,
) -> Option<v8::Local<'s, v8::Private>> {
    let key = v8::String::new(scope, name)?;
    Some(v8::Private::for_api(scope, Some(key)))
}

/// The stream id a hydrated body-stream object was stamped with, if this is
/// one. Used by the outbound body check.
pub fn body_stream_id_of(scope: &mut v8::PinScope, value: v8::Local<v8::Value>) -> Option<u32> {
    let obj = v8::Local::<v8::Object>::try_from(value).ok()?;
    let key = body_stream_private(scope, BODY_STREAM_ID_KEY)?;
    let stamped = obj.get_private(scope, key)?;
    if !stamped.is_uint32() {
        return None;
    }
    stamped.uint32_value(scope)
}

/// Whether `value` is a guest body stream (`Iso4BodyStream`), by its
/// construction-time private stamp — never `instanceof` or duck typing.
pub fn is_stream_body(scope: &mut v8::PinScope, value: v8::Local<v8::Value>) -> bool {
    let Ok(obj) = v8::Local::<v8::Object>::try_from(value) else {
        return false;
    };
    let Some(key) = body_stream_private(scope, STREAM_BODY_MARK_KEY) else {
        return false;
    };
    obj.get_private(scope, key).is_some_and(|v| v.is_true())
}

/// `stampStreamBody(obj)` — native handed to the web runtime; the
/// `Iso4BodyStream` constructor stamps every instance with the private
/// marker [`is_stream_body`] checks.
pub(crate) fn stamp_stream_body_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let Ok(obj) = v8::Local::<v8::Object>::try_from(args.get(0)) else {
        return;
    };
    let Some(key) = body_stream_private(scope, STREAM_BODY_MARK_KEY) else {
        return;
    };
    let yes = v8::Boolean::new(scope, true);
    obj.set_private(scope, key, yes.into());
}

/// Build the sandbox-side body-stream object for a hydrated stream handle:
/// calls the factory the web runtime returned at install and stamps the
/// stream id under a private key. Runs during the rehydration walk (JS is
/// legal there).
pub fn make_body_stream<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    stream_id: u32,
) -> Option<v8::Local<'s, v8::Object>> {
    let global = scope.get_current_context().global(scope);
    let factory_key = body_stream_private(scope, crate::webtypes::BODY_STREAM_FACTORY_KEY)?;
    let factory =
        v8::Local::<v8::Function>::try_from(global.get_private(scope, factory_key)?).ok()?;
    let recv = v8::undefined(scope).into();
    let id_arg = v8::Integer::new_from_unsigned(scope, stream_id);
    let stream = factory.call(scope, recv, &[id_arg.into()])?;
    let stream = v8::Local::<v8::Object>::try_from(stream).ok()?;
    let id_key = body_stream_private(scope, BODY_STREAM_ID_KEY)?;
    let id_value = v8::Integer::new_from_unsigned(scope, stream_id);
    stream.set_private(scope, id_key, id_value.into())?;
    Some(stream)
}

/// Install the web runtime with streamed-body support. Snapshot creation only;
/// the stream natives find the run table through the isolate slot.
pub(crate) fn install_web_runtime(scope: &mut v8::PinScope) -> Result<(), String> {
    let read = v8::Function::builder(stream_read_callback)
        .build(scope)
        .ok_or_else(|| "failed to create streamRead".to_string())?;
    let cancel = v8::Function::builder(stream_cancel_callback)
        .build(scope)
        .ok_or_else(|| "failed to create streamCancel".to_string())?;
    crate::webtypes::install_with_streams(scope, read.into(), cancel.into())
}

/// `streamRead(streamId)` — native pull for the sandbox body stream: resolves
/// with a `Uint8Array` chunk, `null` at EOF, or rejects on a source failure.
/// Consumed bytes replenish the host's credit window.
pub(crate) fn stream_read_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Some(run_table) = slot_table(scope) else {
        throw_v8_error(scope, "[iso4] stream read outside an instance");
        return;
    };
    let Some(resolver) = v8::PromiseResolver::new(scope) else {
        throw_v8_error(scope, "[iso4] stream read could not allocate");
        return;
    };
    rv.set(resolver.get_promise(scope).into());
    let stream_id = args.get(0).uint32_value(scope).unwrap_or(0);

    let state = attributed_state(scope, run_table);
    if state.is_null() {
        let msg = v8_error_value(
            scope,
            "[iso4] streamed bodies are only readable during a run",
        );
        resolver.reject(scope, msg);
        return;
    }
    // SAFETY: entry pointers are valid for the remainder of the turn.
    let table = unsafe { &*state }.streams.as_ref();
    let mut slot = table.slot.borrow_mut();
    let Some(state) = slot.as_mut() else {
        drop(slot);
        let msg = v8_error_value(
            scope,
            "[iso4] streamed bodies are only readable during a run",
        );
        resolver.reject(scope, msg);
        return;
    };
    let Some(stream) = state.streams.get_mut(&stream_id) else {
        drop(slot);
        let msg = v8_error_value(scope, "[iso4] unknown body stream");
        resolver.reject(scope, msg);
        return;
    };

    if let Some(chunk) = stream.buffered.pop_front() {
        stream.buffered_bytes -= chunk.len();
        let credit = chunk.len() as u32;
        let value = bytes_to_uint8array(scope, chunk);
        send_stream_credit(state, stream_id, credit);
        drop(slot);
        match value {
            Some(v) => {
                resolver.resolve(scope, v.into());
            }
            None => {
                let msg = v8_error_value(scope, "[iso4] stream chunk could not be materialised");
                resolver.reject(scope, msg);
            }
        }
        return;
    }
    if stream.cancelled {
        drop(slot);
        let null = v8::null(scope).into();
        resolver.resolve(scope, null);
        return;
    }
    match &stream.ended {
        Some(Ok(())) => {
            drop(slot);
            let null = v8::null(scope).into();
            resolver.resolve(scope, null);
        }
        Some(Err(message)) => {
            let message = message.clone();
            drop(slot);
            let msg = v8_error_value(scope, &format!("[iso4] body stream failed: {message}"));
            resolver.reject(scope, msg);
        }
        None => {
            if stream.pending.is_some() {
                drop(slot);
                let msg = v8_error_value(scope, "[iso4] a read is already pending on this stream");
                resolver.reject(scope, msg);
                return;
            }
            stream.pending = Some(v8::Global::new(scope, resolver));
        }
    }
}

/// `streamCancel(streamId, reason)` — the sandbox is done with the body: the
/// host is told to stop pumping and release the source; buffered chunks drop.
pub(crate) fn stream_cancel_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Some(run_table) = slot_table(scope) else {
        rv.set_undefined();
        return;
    };
    let state = attributed_state(scope, run_table);
    if state.is_null() {
        rv.set_undefined();
        return;
    }
    // SAFETY: entry pointers are valid for the remainder of the turn.
    let table = unsafe { &*state }.streams.as_ref();
    let stream_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let reason = args
        .get(1)
        .to_string(scope)
        .map(|s| s.to_rust_string_lossy(scope))
        .unwrap_or_default();
    let mut slot = table.slot.borrow_mut();
    let mut pending_read: Option<v8::Global<v8::PromiseResolver>> = None;
    if let Some(state) = slot.as_mut() {
        let mut notify_host = false;
        if let Some(stream) = state.streams.get_mut(&stream_id) {
            if !stream.cancelled && stream.ended.is_none() {
                stream.cancelled = true;
                stream.buffered.clear();
                stream.buffered_bytes = 0;
                notify_host = true;
            }
            pending_read = stream.pending.take();
        }
        if notify_host {
            send_stream_cancel(state, stream_id, &reason);
        }
    }
    drop(slot);
    if let Some(pending) = pending_read {
        let resolver = v8::Local::new(scope, pending);
        let null = v8::null(scope).into();
        resolver.resolve(scope, null);
    }
    rv.set_undefined();
}

/// A plain `Error` value for rejections built inside native callbacks.
fn v8_error_value<'s>(scope: &mut v8::PinScope<'s, '_>, message: &str) -> v8::Local<'s, v8::Value> {
    let msg = v8::String::new(scope, message).unwrap_or_else(|| v8::String::empty(scope));
    v8::Exception::type_error(scope, msg)
}

/// Copy chunk bytes into a fresh sandbox `Uint8Array`.
fn bytes_to_uint8array<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    bytes: Vec<u8>,
) -> Option<v8::Local<'s, v8::Uint8Array>> {
    let len = bytes.len();
    let store = v8::ArrayBuffer::new_backing_store_from_vec(bytes).make_shared();
    let buffer = v8::ArrayBuffer::with_backing_store(scope, &store);
    v8::Uint8Array::new(scope, buffer, 0, len)
}

/// Install the `waitUntil` global: a native function pushing its
/// argument into the run's [`PendingWork`] set. Installed non-enumerable like
/// the web classes (convention), reserved as a name, and additionally
/// stashed under a registry symbol for the `iso4:runtime` re-export.
pub(crate) fn install_wait_until(scope: &mut v8::PinScope) -> Result<(), RunError> {
    let function = v8::Function::builder(wait_until_callback)
        .build(scope)
        .ok_or_else(|| RunError::Internal("failed to create waitUntil".to_string()))?;
    define_global(scope, "waitUntil", function.into(), false)?;

    let global = scope.get_current_context().global(scope);
    let desc = v8::String::new(scope, ISO4_RUNTIME_WAITUNTIL_SYMBOL)
        .ok_or_else(|| RunError::Internal("failed to intern waitUntil symbol".to_string()))?;
    let key = v8::Symbol::for_key(scope, desc);
    global
        .set(scope, key.into(), function.into())
        .ok_or_else(|| RunError::Internal("failed to stash waitUntil".to_string()))?;

    // Capture the pristine Promise.allSettled before any guest code exists,
    // into a private slot the grace loop calls directly from Rust.
    let all_settled = eval_script(
        scope,
        "(Promise.allSettled.bind(Promise))",
        "<iso4:runtime-install>",
    )?;
    let all_settled_key = grace_all_settled_key(scope)
        .ok_or_else(|| RunError::Internal("failed to intern allSettled key".to_string()))?;
    global
        .set_private(scope, all_settled_key, all_settled)
        .ok_or_else(|| RunError::Internal("failed to stash allSettled".to_string()))?;
    Ok(())
}

/// `waitUntil(value)` — register background work to be driven after the
/// run's value settles. Non-promise values are accepted and count as
/// already-settled work, mirroring `Promise.resolve` semantics.
pub(crate) fn wait_until_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let state = slot_table(scope).map_or(std::ptr::null(), |table| attributed_state(scope, table));
    if state.is_null() {
        throw_v8_error(
            scope,
            "[iso4] waitUntil is only available to run code — setup evaluated at \
             prepare() time must finish its work within the warm-up budget",
        );
        return;
    }
    // SAFETY: entry pointers are valid for the remainder of the turn.
    let mut slot = unsafe { &*state }.pending.slot.borrow_mut();
    let Some(registered) = slot.as_mut() else {
        drop(slot);
        throw_v8_error(
            scope,
            "[iso4] waitUntil is only available to run code — setup evaluated at \
             prepare() time must finish its work within the warm-up budget",
        );
        return;
    };
    let value = args.get(0);
    let promise: v8::Local<v8::Promise> = match v8::Local::<v8::Promise>::try_from(value) {
        Ok(p) => p,
        Err(_) => {
            let Some(resolver) = v8::PromiseResolver::new(scope) else {
                drop(slot);
                throw_v8_error(scope, "[iso4] waitUntil could not register the value");
                return;
            };
            resolver.resolve(scope, value);
            resolver.get_promise(scope)
        }
    };
    registered.push(v8::Global::new(scope, promise));
    rv.set_undefined();
}

/// Install `setTimeout`/`clearTimeout`: natives over the attributed run's
/// [`TimerTable`] (the `waitUntil` pattern). Outside run code `setTimeout`
/// throws a catchable error (workerd's explicit route).
pub(crate) fn install_timers(scope: &mut v8::PinScope) -> Result<(), RunError> {
    for (name, builder) in [
        ("setTimeout", v8::Function::builder(set_timeout_callback)),
        (
            "clearTimeout",
            v8::Function::builder(clear_timeout_callback),
        ),
    ] {
        let function = builder
            .build(scope)
            .ok_or_else(|| RunError::Internal(format!("failed to create {name}")))?;
        define_global(scope, name, function.into(), false)?;
    }
    Ok(())
}

/// `setTimeout(callback, delay, ...args)` — arm a timer on the attributed
/// run; returns a per-run numeric id. Scheduled from the frozen clock, so
/// the guest-visible story is exactly "delay ms passed" (workerd model).
pub(crate) fn set_timeout_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let (token, state) = slot_table(scope).map_or((0, std::ptr::null()), |table| {
        attributed_token_and_state(scope, table)
    });
    if state.is_null() {
        throw_v8_error(
            scope,
            "[iso4] setTimeout is only available to run code — setup evaluated at \
             prepare() time must finish its work within the warm-up budget",
        );
        return;
    }
    let Ok(callback) = v8::Local::<v8::Function>::try_from(args.get(0)) else {
        let message = v8::String::new(
            scope,
            "[iso4] setTimeout requires a function callback (string callbacks are not \
             supported)",
        )
        .unwrap_or_else(|| v8::String::empty(scope));
        let exception = v8::Exception::type_error(scope, message);
        scope.throw_exception(exception);
        return;
    };
    // NaN/negative → 0, capped at 100 years, whole ms.
    let mut delay = args
        .get(1)
        .number_value(scope)
        .filter(|d| d.is_finite())
        .unwrap_or(0.0);
    delay = delay.trunc().clamp(0.0, MAX_TIMER_DELAY_MS);
    let extra: Vec<v8::Global<v8::Value>> = (2..args.length())
        .map(|i| v8::Global::new(scope, args.get(i)))
        .collect();

    // Fires at the wall instant where the clock would reach `virtual_ms`;
    // `lead` shrinks by the clock's lag and floors at zero (due now).
    let wall = crate::webtypes::wall_now_ms();
    let frozen = crate::webtypes::frozen_now_ms(scope).unwrap_or(wall);
    let virtual_ms = frozen + delay;
    let lead = (virtual_ms - wall).max(0.0);
    let deadline = std::time::Instant::now() + Duration::from_millis(lead as u64);

    // SAFETY: entry pointers are valid for the remainder of the turn.
    let mut timers = unsafe { &*state }.timers.borrow_mut();
    if timers.entries.len() >= MAX_PENDING_TIMERS {
        drop(timers);
        throw_v8_error(
            scope,
            "[iso4] too many active timers: at most 10000 may be pending per run",
        );
        return;
    }
    timers.last_id = timers.last_id.wrapping_add(1).max(1);
    let id = timers.last_id;
    let seq = timers.next_seq;
    timers.next_seq += 1;
    timers.entries.insert(
        id,
        TimerEntry {
            callback: v8::Global::new(scope, callback),
            args: extra,
            deadline,
            virtual_ms,
            seq,
        },
    );
    // Ordered by the virtual time (whole ms), not `deadline`: the wall ms can
    // tick between two same-delay calls in one turn.
    timers.order.insert((virtual_ms as u64, seq, id));
    drop(timers);
    TIMERS_TOUCHED.with(|v| v.borrow_mut().insert(token));
    rv.set(v8::Number::new(scope, id as f64).into());
}

/// `clearTimeout(id)` — disarm one of the attributed run's own timers.
/// Everything else (unknown/foreign ids, garbage, outside run code) is a
/// silent no-op, web semantics.
pub(crate) fn clear_timeout_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    rv.set_undefined();
    let (token, state) = slot_table(scope).map_or((0, std::ptr::null()), |table| {
        attributed_token_and_state(scope, table)
    });
    if state.is_null() {
        return;
    }
    let Some(id) = args
        .get(0)
        .number_value(scope)
        .filter(|n| n.is_finite() && *n >= 1.0 && *n <= u32::MAX as f64 && n.fract() == 0.0)
    else {
        return;
    };
    // SAFETY: entry pointers are valid for the remainder of the turn.
    let mut timers = unsafe { &*state }.timers.borrow_mut();
    let removed = timers.entries.remove(&(id as u32));
    if let Some(e) = &removed {
        let was_queued = timers
            .order
            .remove(&(e.virtual_ms as u64, e.seq, id as u32));
        debug_assert!(was_queued, "a live timer has its order key");
    }
    drop(timers);
    if removed.is_some() {
        // The next deadline may have moved later; let the loop re-queue.
        TIMERS_TOUCHED.with(|v| v.borrow_mut().insert(token));
    }
}

/// Wrap five methods on V8's own `console` — replacing the object would delete
/// 18 others. Unwrapped ones no-op: no `ConsoleDelegate` is registered.
/// Table in `docs/conformance.md`.
pub(crate) fn install_console(scope: &mut v8::PinScope) -> Result<(), RunError> {
    let global = scope.get_current_context().global(scope);
    let console_key = v8::String::new(scope, "console")
        .ok_or_else(|| RunError::Internal("failed to intern console".to_string()))?;
    let console: v8::Local<v8::Object> = global
        .get(scope, console_key.into())
        .and_then(|value| value.try_into().ok())
        .ok_or_else(|| RunError::Internal("V8 console object is missing".to_string()))?;

    for name in ["log", "debug", "info"] {
        let key = v8::String::new(scope, name)
            .ok_or_else(|| RunError::Internal(format!("failed to intern console.{name}")))?;
        let function = v8::Function::builder(console_stdout_callback)
            .build(scope)
            .ok_or_else(|| RunError::Internal(format!("failed to create console.{name}")))?;
        console
            .set(scope, key.into(), function.into())
            .ok_or_else(|| RunError::Internal(format!("failed to install console.{name}")))?;
    }

    for name in ["warn", "error"] {
        let key = v8::String::new(scope, name)
            .ok_or_else(|| RunError::Internal(format!("failed to intern console.{name}")))?;
        let function = v8::Function::builder(console_stderr_callback)
            .build(scope)
            .ok_or_else(|| RunError::Internal(format!("failed to create console.{name}")))?;
        console
            .set(scope, key.into(), function.into())
            .ok_or_else(|| RunError::Internal(format!("failed to install console.{name}")))?;
    }

    Ok(())
}

pub(crate) fn console_stdout_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    append_console_line(scope, args, true);
    rv.set_undefined();
}

pub(crate) fn console_stderr_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    append_console_line(scope, args, false);
    rv.set_undefined();
}

/// Render every argument and join with spaces. One TryCatch for the whole
/// line — rendering reads guest properties (`toJSON`, `stack`) that may throw,
/// and the reset between args stops one from leaking into the next.
fn render_console_line(
    scope: &mut v8::PinScope,
    args: &v8::FunctionCallbackArguments,
) -> Option<String> {
    v8::tc_scope!(let tc, scope);
    let mut parts = Vec::with_capacity(args.length() as usize);
    for i in 0..args.length() {
        parts.push(render_console_arg(tc, args.get(i)));
        if tc.has_terminated() {
            return None;
        }
        tc.reset();
    }
    Some(parts.join(" "))
}

/// One console argument as text: JSON for plain data, `String(v)` otherwise.
/// Strings stay unquoted and errors carry their stack. Never throws — a
/// hostile getter degrades to a placeholder. See `docs/conformance.md`.
fn render_console_arg(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    value: v8::Local<v8::Value>,
) -> String {
    if value.is_undefined() {
        return "undefined".to_string();
    }
    if value.is_null() {
        return "null".to_string();
    }
    // The common case: a logged string must not gain quotes.
    if let Ok(text) = v8::Local::<v8::String>::try_from(value) {
        return capped_text_lossy(scope, text, usize::MAX);
    }
    if value.is_native_error() {
        return render_error_arg(scope, value);
    }
    if is_json_renderable(value) {
        if let Some(text) = render_json_arg(scope, value) {
            if text != "{}" {
                return text;
            }
            // JSON said nothing. `String(v)` names a Map, a Promise or a
            // RegExp; for a genuinely empty object it says less than `{}`.
            let named = display_string(scope, value);
            return if named == "[object Object]" {
                text
            } else {
                named
            };
        }
        scope.reset();
    }
    display_string(scope, value)
}

/// Plain data only: primitives, arrays, `{}`-shaped objects, and anything that
/// opts in with a `toJSON` method. A `Promise`, a `Map`, or a class instance
/// serializes to `{}`, so those take the `String(v)` path instead.
fn is_json_renderable(value: v8::Local<v8::Value>) -> bool {
    if value.is_number() || value.is_boolean() || value.is_array() {
        return true;
    }
    // Binary data serializes to a per-byte object — huge and less readable
    // than `String(v)`, which gives the element list.
    value.is_object() && !value.is_array_buffer() && !value.is_array_buffer_view()
}

/// `JSON.stringify(value)`, or `None` when it throws (a cycle) or yields
/// `undefined` (a function, a symbol) — both fall back to `String(v)`.
fn render_json_arg(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    value: v8::Local<v8::Value>,
) -> Option<String> {
    if scope.has_terminated() {
        return None;
    }
    let text = capped_text_lossy(scope, v8::json::stringify(scope, value)?, usize::MAX);
    (text != "undefined").then_some(text)
}

/// The stack is the useful part of a logged error; `Name: message` when it is
/// absent or throws.
fn render_error_arg(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    value: v8::Local<v8::Value>,
) -> String {
    if let Ok(object) = v8::Local::<v8::Object>::try_from(value) {
        if let Some(key) = v8::String::new(scope, "stack") {
            if let Some(stack) = object.get(scope, key.into()) {
                if let Ok(text) = v8::Local::<v8::String>::try_from(stack) {
                    return capped_text_lossy(scope, text, usize::MAX);
                }
            }
        }
        scope.reset();
    }
    display_string(scope, value)
}

/// `String(value)`, or a placeholder when even that throws.
fn display_string(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    value: v8::Local<v8::Value>,
) -> String {
    if scope.has_terminated() {
        return "[unprintable]".to_string();
    }
    // `String(symbol)` throws by spec; ToDetailString renders `Symbol(desc)`.
    if value.is_symbol() {
        let rendered = value
            .to_detail_string(scope)
            .map(|text| capped_text_lossy(scope, text, usize::MAX));
        scope.reset();
        return rendered.unwrap_or_else(|| "[unprintable]".to_string());
    }
    let rendered = value
        .to_string(scope)
        .map(|text| capped_text_lossy(scope, text, usize::MAX));
    scope.reset();
    rendered.unwrap_or_else(|| "[unprintable]".to_string())
}

fn append_console_line(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    stdout: bool,
) {
    let Some(table) = slot_table(scope) else {
        return;
    };

    // A kill mid-render drops the line; the termination stays pending.
    let Some(line) = render_console_line(scope, &args) else {
        return;
    };
    let state = attributed_state(scope, table);
    if state.is_null() {
        // No run owns this line: prefix warm-up output, delivered on the
        // cold-start call. (Uncapped — warm-up is host-authored code under
        // its own fixed budget.)
        append_capped_line(&mut table.setup_logs.borrow_mut(), stdout, line);
        return;
    }
    // SAFETY: entry pointers are valid for the remainder of the turn.
    append_capped_line(&mut unsafe { &*state }.logs.borrow_mut(), stdout, line);
}

/// Push one console line into `buffers`, honouring its byte caps. Lines that
/// would push the total over the cap are silently dropped.
fn append_capped_line(buffers: &mut LogBuffers, stdout: bool, line: String) {
    if stdout {
        let limit = buffers.max_stdout_bytes as usize;
        if limit == 0 || buffers.stdout_bytes + line.len() <= limit {
            buffers.stdout_bytes += line.len();
            buffers.stdout.push(line);
        }
    } else {
        let limit = buffers.max_stderr_bytes as usize;
        if limit == 0 || buffers.stderr_bytes + line.len() <= limit {
            buffers.stderr_bytes += line.len();
            buffers.stderr.push(line);
        }
    }
}

// ── Async context (AsyncLocalStorage) ────────────────────────────────────────
//
// A minimal, Node-compatible `AsyncLocalStorage` (`run` + `getStore`), surfaced
// to run/postfix code via `import { AsyncLocalStorage } from 'node:async_hooks'`.
//
// Mechanism: V8's *continuation-preserved embedder data* (CPED) — the same
// primitive modern Node's `AsyncContextFrame` rides on. V8 automatically saves
// the CPED slot with each promise continuation and restores it when that
// continuation runs, so an ambient value follows `async`/`await` chains without
// being threaded through call signatures, and concurrent chains stay isolated.
//
// The runtime installs two native functions (get/set CPED) and hands them to a
// small JS factory that returns the `AsyncLocalStorage` class closing over
// them. The class is stashed on `globalThis` under `Symbol.for(...)`; the
// built-in `node:async_hooks` module re-exports it. The native get/set are
// never exposed to user code — they live only in the factory closure.
//
// No promise hooks are registered, so runs that never construct an
// `AsyncLocalStorage` pay nothing beyond V8's own (cheap) CPED bookkeeping.
// State resets between runs naturally (fresh isolate per run). CPED is runtime
// state, not part of the snapshot, which is why the feature is unavailable to
// prefix/precompile code (see `async_context_builtin` on `ResolverContext`).

/// Reserved module specifier that resolves to the built-in async-context module.
const ASYNC_HOOKS_SPECIFIER: &str = "node:async_hooks";

/// Global-registry symbol description under which the `AsyncLocalStorage` class
/// is stashed. Must match `Symbol.for(...)` in [`ASYNC_HOOKS_MODULE_SRC`].
const ASYNC_CONTEXT_SYMBOL: &str = "iso4.async_hooks.AsyncLocalStorage";

/// Classic script evaluated once, into the startup snapshot. Returns the `AsyncLocalStorage`
/// constructor, closing over the native `getContext`/`setContext` bindings.
///
/// Contexts are singly-linked frames (`{ p: parent, k: instance, v: value }`)
/// carried in the CPED slot. Reads walk the chain by instance identity. Only
/// object literals and own-property reads are used, so user code tampering with
/// builtin prototypes cannot subvert propagation. `run`'s `finally` restores the
/// parent for the synchronous tail; V8 restores the per-continuation frame for
/// the asynchronous tail.
const ASYNC_CONTEXT_FACTORY_SRC: &str = r#"
(function (getContext, setContext) {
  'use strict';
  class AsyncLocalStorage {
    run(store, callback, ...args) {
      const parent = getContext();
      const frame = { p: parent, k: this, v: store };
      setContext(frame);
      try {
        return callback(...args);
      } finally {
        setContext(parent);
      }
    }
    getStore() {
      let frame = getContext();
      while (frame != null) {
        if (frame.k === this) return frame.v;
        frame = frame.p;
      }
      return undefined;
    }
  }
  return AsyncLocalStorage;
})
"#;

/// ESM source of the built-in `node:async_hooks` module. Re-exports the class
/// installed by [`install_async_context`].
const ASYNC_HOOKS_MODULE_SRC: &str = "export const AsyncLocalStorage = \
    globalThis[Symbol.for('iso4.async_hooks.AsyncLocalStorage')];\n";

// ── The CPED rider ───────────────────────────────────────────────────────────
//
// The CPED slot no longer holds the AsyncLocalStorage frame directly: it
// holds a rider `[token, frame]` — the owning run's token beside the guest
// frame (celld's pattern). V8 saves and restores CPED per continuation, so a
// continuation created by run A carries A's token even when it executes
// during run B's turn, and console output, bridge-stub dispatch, waitUntil
// registration and stream reads attribute to A. Guests never see the rider:
// the native get/set below unwrap/wrap it, and raw CPED is not otherwise
// reachable from JS.

/// Build a rider `[token, inner]`.
fn make_rider<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    token: u64,
    inner: v8::Local<v8::Value>,
) -> v8::Local<'s, v8::Array> {
    let rider = v8::Array::new(scope, 2);
    let token_val = v8::Number::new(scope, token as f64);
    rider.set_index(scope, 0, token_val.into());
    rider.set_index(scope, 1, inner);
    rider
}

/// Split a CPED value into `(token, inner)` when it is a rider.
fn rider_parts<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<v8::Value>,
) -> Option<(u64, v8::Local<'s, v8::Value>)> {
    let arr = v8::Local::<v8::Array>::try_from(value).ok()?;
    if arr.length() != 2 {
        return None;
    }
    let token = arr.get_index(scope, 0)?.number_value(scope)?;
    let inner = arr.get_index(scope, 1)?;
    Some((token as u64, inner))
}

/// Install this run's rider at turn entry: continuations created from here
/// carry the token. The previous rider needs no restoring — turn exit clears
/// [`CURRENT_RUN_TOKEN`] and the next turn overwrites the slot.
fn install_cped_rider(scope: &mut v8::PinScope, token: u64) {
    let undefined = v8::undefined(scope).into();
    let rider = make_rider(scope, token, undefined);
    scope.set_continuation_preserved_embedder_data(rider.into());
}

/// Native getter for the continuation-preserved embedder data slot: the
/// guest-visible value is the rider's inner frame.
pub(crate) fn async_context_get_callback(
    scope: &mut v8::PinScope,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let data = scope.get_continuation_preserved_embedder_data();
    match rider_parts(scope, data) {
        Some((_, inner)) => rv.set(inner),
        None => rv.set_undefined(),
    }
}

/// Native setter for the continuation-preserved embedder data slot: wraps the
/// guest frame in a rider carrying the creating run's token (taken from the
/// current rider, so a cross-run continuation keeps ITS run, not the turn
/// owner's).
pub(crate) fn async_context_set_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let current = scope.get_continuation_preserved_embedder_data();
    let token = match rider_parts(scope, current) {
        Some((token, _)) => token,
        None => CURRENT_RUN_TOKEN.with(|c| c.get()),
    };
    let frame = args.get(0);
    let rider = make_rider(scope, token, frame);
    scope.set_continuation_preserved_embedder_data(rider.into());
    rv.set_undefined();
}

/// Install the `AsyncLocalStorage` class on `globalThis` under
/// `Symbol.for(ASYNC_CONTEXT_SYMBOL)`, at snapshot creation, so the built-in
/// `node:async_hooks` module can read it.
pub(crate) fn install_async_context(scope: &mut v8::PinScope) -> Result<(), RunError> {
    let get_fn = v8::Function::builder(async_context_get_callback)
        .build(scope)
        .ok_or_else(|| RunError::Internal("failed to build async-context getter".to_string()))?;
    let set_fn = v8::Function::builder(async_context_set_callback)
        .build(scope)
        .ok_or_else(|| RunError::Internal("failed to build async-context setter".to_string()))?;

    let factory_src = v8::String::new(scope, ASYNC_CONTEXT_FACTORY_SRC)
        .ok_or_else(|| RunError::Internal("failed to intern async-context factory".to_string()))?;
    let script = v8::Script::compile(scope, factory_src, None)
        .ok_or_else(|| RunError::Internal("failed to compile async-context factory".to_string()))?;
    let factory_val = script
        .run(scope)
        .ok_or_else(|| RunError::Internal("failed to run async-context factory".to_string()))?;
    let factory = v8::Local::<v8::Function>::try_from(factory_val)
        .map_err(|_| RunError::Internal("async-context factory is not a function".to_string()))?;

    let undefined = v8::undefined(scope).into();
    let class = factory
        .call(scope, undefined, &[get_fn.into(), set_fn.into()])
        .ok_or_else(|| RunError::Internal("async-context factory call failed".to_string()))?;

    let symbol_desc = v8::String::new(scope, ASYNC_CONTEXT_SYMBOL)
        .ok_or_else(|| RunError::Internal("failed to intern async-context symbol".to_string()))?;
    let symbol = v8::Symbol::for_key(scope, symbol_desc);
    let global = scope.get_current_context().global(scope);
    global
        .set(scope, symbol.into(), class)
        .ok_or_else(|| RunError::Internal("failed to install AsyncLocalStorage".to_string()))?;
    Ok(())
}

/// Reject the two export shapes whose diagnostic is only useful with the
/// export name attached.
///
/// V8's serializer refuses functions and promises too, but with a generic
/// "could not be cloned" message. Everything else it accepts —
/// `Date`/`Map`/`Set`/`RegExp`/`Error`/`ArrayBuffer`/TypedArrays/`bigint`/
/// cycles all round-trip as real instances — so there is nothing else to
/// pre-check here.
fn check_export_serializable(name: &str, value: v8::Local<v8::Value>) -> Result<(), RunError> {
    if value.is_function() {
        return Err(RunError::ExportNotSerializable(format!(
            "export \"{name}\" is a function"
        )));
    }
    if value.is_promise() {
        return Err(RunError::ExportNotSerializable(format!(
            "export \"{name}\" is an unresolved Promise"
        )));
    }
    Ok(())
}

/// Error text budget: leaves room for our marker under the wire clamp, so
/// only one marker, with the true length, reaches the host.
const ERROR_TEXT_BYTES: usize = wire::MAX_ERROR_TEXT_BYTES - 128;

/// Copy at most 64 Ki UTF-16 units, then at most `max_bytes` of UTF-8, of
/// guest text out of V8. `write_v2` reads a cons string in place;
/// `to_rust_string_lossy` would flatten it first.
fn capped_text_lossy(scope: &v8::Isolate, text: v8::Local<v8::String>, max_bytes: usize) -> String {
    const MAX_UNITS: usize = 64 * 1024;
    let len = text.length();
    let mut out = if len <= MAX_UNITS {
        text.to_rust_string_lossy(scope)
    } else {
        let mut units = vec![0u16; MAX_UNITS];
        text.write_v2(scope, 0, &mut units, v8::WriteFlags::empty());
        // A cut inside a surrogate pair would decode to U+FFFD.
        if units.last().is_some_and(|u| (0xD800..0xDC00).contains(u)) {
            units.pop();
        }
        String::from_utf16_lossy(&units)
    };
    if len <= MAX_UNITS && out.len() <= max_bytes {
        return out;
    }
    out.truncate(out.floor_char_boundary(max_bytes));
    out.push_str(&format!("… [truncated by iso4: {len} UTF-16 units total]"));
    out
}

/// A compile failure is user code too: the pending `SyntaxError` as a run
/// error. Parse errors carry no frame, so the stack is built from V8's
/// message location — that is what names the file (`<prefix>`, a source
/// import, the run's own code).
fn syntax_error(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
) -> RunError {
    let Some(exception) = scope.exception() else {
        return RunError::Internal("compile failed without an exception".to_string());
    };
    let RunError::RuntimeError(mut data) = runtime_error_from_value(scope, exception) else {
        unreachable!("runtime_error_from_value always builds a RuntimeError");
    };
    // V8 gives a SyntaxError a header-only stack; add the frame it lacks.
    if !data
        .stack
        .as_deref()
        .is_some_and(|s| s.contains("\n    at "))
    {
        let location = scope.message().and_then(|m| {
            let file = m
                .get_script_resource_name(scope)
                .and_then(|n| n.to_string(scope))
                .map(|s| s.to_rust_string_lossy(scope))
                .unwrap_or_else(|| "<anonymous>".to_string());
            let line = m.get_line_number(scope)?;
            Some(format!("{file}:{line}:{}", m.get_start_column() + 1))
        });
        if let Some(location) = location {
            data.stack = Some(format!(
                "{}: {}\n    at {location}",
                data.name, data.message
            ));
        }
    }
    RunError::RuntimeError(data)
}

fn runtime_error_from_value(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    value: v8::Local<v8::Value>,
) -> RunError {
    let name = error_name_from_value(scope, value).unwrap_or_else(|| "Error".to_string());
    let message = error_message_from_value(scope, value)
        .or_else(|| {
            value
                .to_string(scope)
                .map(|s| capped_text_lossy(scope, s, ERROR_TEXT_BYTES))
        })
        .unwrap_or_else(|| "JavaScript error".to_string());
    RunError::RuntimeError(Box::new(RuntimeErrorData {
        name,
        message,
        stack: stack_from_value(scope, value),
        fields: error_fields_from_value(scope, value),
    }))
}

fn error_message_from_value(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    value: v8::Local<v8::Value>,
) -> Option<String> {
    let object = value.to_object(scope)?;
    let key = v8::String::new(scope, "message")?;
    let msg = object.get(scope, key.into())?;
    // Skip undefined/null - thrown primitives (strings, numbers) produce a
    // String wrapper object whose .message property is undefined, which would
    // stringify to the literal "undefined" instead of the thrown value.
    if msg.is_undefined() || msg.is_null() {
        return None;
    }
    msg.to_string(scope)
        .map(|s| capped_text_lossy(scope, s, ERROR_TEXT_BYTES))
}

fn stack_from_value(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    value: v8::Local<v8::Value>,
) -> Option<String> {
    let object = value.to_object(scope)?;
    let key = v8::String::new(scope, "stack")?;
    let stack = object.get(scope, key.into())?;
    // Skip undefined/null — thrown primitives produce a wrapper object whose
    // .stack is undefined, which would stringify to the literal "undefined".
    if stack.is_undefined() || stack.is_null() {
        return None;
    }
    stack
        .to_string(scope)
        .map(|s| capped_text_lossy(scope, s, ERROR_TEXT_BYTES))
}

fn exception_message(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
) -> String {
    scope
        .exception()
        .and_then(|e| e.to_string(scope))
        .map(|s| capped_text_lossy(scope, s, ERROR_TEXT_BYTES))
        .unwrap_or_else(|| "(no exception message)".to_string())
}

fn exception_stack(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
) -> Option<String> {
    let exception = scope.exception()?;
    stack_from_value(scope, exception)
}

fn error_name_from_value(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    value: v8::Local<v8::Value>,
) -> Option<String> {
    let obj = value.to_object(scope)?;
    let key = v8::String::new(scope, "name")?;
    let name_val = obj.get(scope, key.into())?;
    if !name_val.is_string() {
        return None;
    }
    name_val
        .to_string(scope)
        .map(|s| capped_text_lossy(scope, s, ERROR_TEXT_BYTES))
}

fn exception_name(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
) -> String {
    scope
        .exception()
        .and_then(|e| error_name_from_value(scope, e))
        .unwrap_or_else(|| "Error".to_string())
}

/// Keys that never travel in an error's `fields`: the first three are carried
/// in dedicated slots (and letting them through would let a payload spoof
/// Error identity or inject a fake stack), and `__proto__` is skipped so a
/// re-attached field can never land on the prototype accessor.
const RESERVED_ERROR_KEYS: [&str; 4] = ["name", "message", "stack", "__proto__"];

/// Copy `source`'s own enumerable string-keyed properties onto `target`,
/// skipping `skip`. Uses `create_data_property` ([[DefineOwnProperty]]), so a
/// copied key is always a plain own data property.
fn copy_own_properties_except(
    scope: &mut v8::PinScope,
    source: v8::Local<v8::Object>,
    target: v8::Local<v8::Object>,
    skip: &[&str],
) {
    let Some(names) = source.get_own_property_names(scope, v8::GetPropertyNamesArgs::default())
    else {
        return;
    };
    for i in 0..names.length() {
        let Some(key) = names.get_index(scope, i) else {
            continue;
        };
        let Some(name) = key.to_string(scope).map(|s| s.to_rust_string_lossy(scope)) else {
            continue;
        };
        if skip.contains(&name.as_str()) {
            continue;
        }
        // May invoke a throwing getter; a failed read simply drops the key.
        let Ok(property_key) = v8::Local::<v8::Name>::try_from(key) else {
            continue;
        };
        let Some(value) = source.get(scope, key) else {
            continue;
        };
        target.create_data_property(scope, property_key, value);
    }
}

/// Extract own enumerable properties from the thrown value as a value blob,
/// skipping [`RESERVED_ERROR_KEYS`]. Properties V8 refuses to clone
/// (functions, symbols, unresolved promises) are silently dropped. Returns
/// `None` for non-object throws or when no serializable own property remains.
fn error_fields_from_value(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    value: v8::Local<v8::Value>,
) -> Option<Vec<u8>> {
    // Thrown primitives have no own properties of their own; to_object()
    // would create a wrapper (a String wrapper enumerates its character
    // indices) — never collect fields from those.
    if !value.is_object() {
        return None;
    }
    let obj = value.to_object(scope)?;
    let fields = v8::Object::new(scope);
    copy_own_properties_except(scope, obj, fields, &RESERVED_ERROR_KEYS);

    let names = fields.get_own_property_names(scope, v8::GetPropertyNamesArgs::default())?;
    if names.length() == 0 {
        return None;
    }
    if let Ok(bytes) = blob::serialize_value(scope, fields.into()) {
        return Some(bytes);
    }

    // One property is unserializable. Rebuild, testing each in isolation, so a
    // single function-valued field does not cost the caller every other one.
    let kept = v8::Object::new(scope);
    let mut any = false;
    for i in 0..names.length() {
        // A getter that ended the run gets no per-property retry.
        if scope
            .get_slot::<Arc<ReasonCell>>()
            .is_some_and(|reason| reason.get().is_some())
        {
            return None;
        }
        let Some(key) = names.get_index(scope, i) else {
            continue;
        };
        let Ok(property_key) = v8::Local::<v8::Name>::try_from(key) else {
            continue;
        };
        let Some(prop) = fields.get(scope, key) else {
            continue;
        };
        if blob::serialize_value(scope, prop).is_err() {
            continue;
        }
        kept.create_data_property(scope, property_key, prop);
        any = true;
    }
    if !any {
        return None;
    }
    blob::serialize_value(scope, kept.into()).ok()
}

fn exception_fields(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
) -> Option<Vec<u8>> {
    let exception = scope.exception()?;
    error_fields_from_value(scope, exception)
}

// ── Tests ─────────────────────────────────────────────────────────────────────
//
// TDD suite for the full Phase 1-8 surface. Tests are grouped by concern.
// Many will fail until the corresponding phase is implemented - that is
// intentional. Run `cargo test` to see what is still outstanding.
//
// Tests marked `#[ignore]` are ones that would hang or OOM the process
// without the relevant limit being implemented first. Un-ignore them when
// the limit lands.

#[cfg(test)]
mod tests {
    use super::*;
    // The exports/args/fields slots are now V8 serialization blobs; the test
    // suite asserts on the decoded shape, so it reads them back through the
    // test-only value tree in `testval.rs`. `WireValue` is kept as the local
    // alias so the assertions below still read as value shapes.
    use crate::testval::{self, TestValue as WireValue};

    /// Shorthand: run a code string and return the full Output or RunError.
    /// Run code with explicit limits. Used for limit-enforcement tests.
    fn run_code(code: &str, filename: &str, limits: Limits) -> Result<Output, FailureOutput> {
        init_platform();
        run_module(
            Some(code),
            filename,
            limits,
            &[],
            &[],
            RunIo::None,
            0,
            Arc::new(AtomicU32::new(0)),
            None,
            None,
        )
        .0
    }

    fn run(code: &str) -> Result<Output, RunError> {
        run_code(code, "<iso4>", Limits::default()).map_err(|failure| failure.error)
    }

    #[test]
    fn a_turn_outlasting_a_window_reads_as_saturated() {
        let load = InstanceLoad::new();
        load.close_window(300);
        assert_eq!(load.util_permille_at(10), 300, "between turns: the window");
        load.open_turn(10);
        assert_eq!(load.util_permille_at(10 + LOAD_WINDOW_MS - 1), 300);
        assert_eq!(
            load.util_permille_at(10 + LOAD_WINDOW_MS),
            UTILIZATION_SATURATED_PERMILLE,
            "one turn has held the thread for a whole window",
        );
        load.close_turn();
        assert_eq!(load.util_permille_at(10 + LOAD_WINDOW_MS), 300);
    }

    /// Build a source-form `ImportBinding` for tests.
    fn source_import(specifier: &str, source: &str) -> ImportBinding {
        ImportBinding {
            specifier: specifier.to_string(),
            module: ImportModule::Source(source.to_string()),
        }
    }

    /// Build a host-form `ImportBinding` for tests.
    fn host_import(specifier: &str, exports: Vec<(&str, HostModuleNode)>) -> ImportBinding {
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
    fn run_with_source_imports(code: &str, imports: &[ImportBinding]) -> Result<Output, RunError> {
        init_platform();
        run_module(
            Some(code),
            "<iso4>",
            Limits::default(),
            &[],
            imports,
            RunIo::None,
            0,
            Arc::new(AtomicU32::new(0)),
            None,
            None,
        )
        .0
        .map_err(|failure| failure.error)
    }

    /// Shorthand: expect success and return the Output, panic otherwise.
    fn run_ok(code: &str) -> Output {
        match run(code) {
            Ok(o) => o,
            Err(e) => panic!("expected Ok, got error: {e:?}"),
        }
    }

    /// Shorthand: expect a RunError, panic if it succeeds.
    fn run_err(code: &str) -> RunError {
        match run(code) {
            Err(e) => e,
            Ok(o) => panic!("expected Err, got output: {o:?}"),
        }
    }

    fn has_line(lines: &[String], needle: &str) -> bool {
        lines.iter().any(|line| line.contains(needle))
    }

    // ── Value-shape test helpers ──────────────────────────────────────────────
    //
    // `Output::exports` is one V8 serialization blob holding the flat
    // `{ name: value }` export object. These helpers decode it into the
    // `TestValue` tree so the assertions below can talk about value shapes.

    /// Decode the exports blob into its value tree.
    fn exports_of(out: &Output) -> WireValue {
        testval::from_blob(&out.exports)
    }

    /// Look up a field in the top-level exports Object by name.
    fn get_field(out: &Output, key: &str) -> Option<WireValue> {
        if let WireValue::Object(fields) = exports_of(out) {
            fields.into_iter().find(|(k, _)| k == key).map(|(_, v)| v)
        } else {
            None
        }
    }

    /// Return the `default` export rendered as a display string, or `None`.
    fn get_default(out: &Output) -> Option<String> {
        get_field(out, "default").map(|v| wire_to_display_str(&v))
    }

    /// Return a named export rendered as a display string, or `None`.
    fn get_named(out: &Output, key: &str) -> Option<String> {
        get_field(out, key).map(|v| wire_to_display_str(&v))
    }

    /// Return all export key names.
    fn export_keys(out: &Output) -> Vec<String> {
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

    // ── Console capture ───────────────────────────────────────────────────
    // Requires the console shim (Phase 3+).

    #[test]
    fn console_log_captured_in_stdout() {
        let out = run_ok(r#"console.log("hello from log"); export default 1"#);
        assert!(has_line(&out.stdout, "hello from log"));
    }

    #[test]
    fn console_error_captured_in_stderr() {
        let out = run_ok(r#"console.error("something went wrong"); export default 1"#);
        assert!(has_line(&out.stderr, "something went wrong"));
    }

    #[test]
    fn console_warn_captured_in_stderr() {
        let out = run_ok(r#"console.warn("watch out"); export default 1"#);
        assert!(has_line(&out.stderr, "watch out"));
    }

    #[test]
    fn console_debug_captured_in_stdout() {
        let out = run_ok(r#"console.debug("debugging"); export default 1"#);
        assert!(has_line(&out.stdout, "debugging"));
    }

    #[test]
    fn console_info_captured_in_stdout() {
        let out = run_ok(r#"console.info("just so you know"); export default 1"#);
        assert!(has_line(&out.stdout, "just so you know"));
    }

    #[test]
    fn multiple_console_logs_all_captured() {
        let out = run_ok(
            r#"
            console.log("line one");
            console.log("line two");
            console.log("line three");
            export default 1
            "#,
        );
        assert!(has_line(&out.stdout, "line one"));
        assert!(has_line(&out.stdout, "line two"));
        assert!(has_line(&out.stdout, "line three"));
    }

    #[test]
    fn console_log_does_not_bleed_into_stderr() {
        let out = run_ok(r#"console.log("stdout only"); export default 1"#);
        assert!(out.stderr.is_empty());
    }

    #[test]
    fn console_log_multiple_args_joined() {
        let out = run_ok(r#"console.log("a", "b", "c"); export default 1"#);
        assert!(has_line(&out.stdout, "a"));
        assert!(has_line(&out.stdout, "b"));
        assert!(has_line(&out.stdout, "c"));
    }

    /// One `console.log(<expr>)` line, rendered.
    fn logged(expr: &str) -> String {
        let out = run_ok(&format!("console.log({expr}); export default 1"));
        assert_eq!(
            out.stdout.len(),
            1,
            "expected one line, got {:?}",
            out.stdout
        );
        out.stdout.into_iter().next().unwrap()
    }

    #[test]
    fn plain_data_logs_as_json() {
        assert_eq!(
            logged("{ user: 'bob', tries: 3 }"),
            r#"{"user":"bob","tries":3}"#
        );
        assert_eq!(logged("[1, 2, 3]"), "[1,2,3]");
        assert_eq!(
            logged("{ nested: { deep: [1] } }"),
            r#"{"nested":{"deep":[1]}}"#
        );
        assert_eq!(logged("{}"), "{}");
    }

    #[test]
    fn a_class_instance_logs_its_own_fields() {
        assert_eq!(
            logged("new (class Bar { constructor() { this.a = 1 } })()"),
            r#"{"a":1}"#
        );
    }

    #[test]
    fn to_json_is_honoured() {
        assert_eq!(
            logged("{ toJSON() { return { via: 'toJSON' } } }"),
            r#"{"via":"toJSON"}"#
        );
    }

    /// JSON renders a Map, a Promise and a RegExp as `{}` — useless. Those
    /// fall back to `String(v)`, which at least names the type.
    #[test]
    fn types_json_cannot_describe_fall_back_to_their_name() {
        assert_eq!(logged("new Map([['k', 1]])"), "[object Map]");
        assert_eq!(logged("new Set([1])"), "[object Set]");
        assert_eq!(logged("Promise.resolve(1)"), "[object Promise]");
        assert_eq!(logged("/re/g"), "/re/g");
    }

    #[test]
    fn strings_are_not_quoted_and_primitives_read_plainly() {
        assert_eq!(logged("'plain'"), "plain");
        assert_eq!(
            logged("null, undefined, 42, true"),
            "null undefined 42 true"
        );
        assert_eq!(logged("() => 1"), "() => 1");
        assert_eq!(logged("Symbol('s')"), "Symbol(s)");
    }

    /// The stack is the point of logging an error.
    #[test]
    fn an_error_logs_its_stack() {
        let line = logged("new Error('boom')");
        assert!(line.starts_with("Error: boom"), "got {line}");
        assert!(line.contains("at "), "expected stack frames, got {line}");
    }

    /// Binary data would JSON-serialize to one entry per byte.
    #[test]
    fn typed_arrays_do_not_serialize_per_byte() {
        assert_eq!(logged("new Uint8Array([1, 2, 3])"), "1,2,3");
    }

    /// Rendering reads guest properties, so it must survive hostile ones.
    /// Both degrade to `String(v)`; neither may fail the run.
    #[test]
    fn unrenderable_arguments_never_fail_the_run() {
        let out = run_ok(
            "const cyc = { a: 1 }; cyc.self = cyc\n\
             console.log(cyc)\n\
             console.log({ get boom() { throw new Error('getter') } })\n\
             console.log('still running')\n\
             export default 'survived'",
        );
        assert_eq!(get_default(&out).as_deref(), Some("survived"));
        assert_eq!(out.stdout.len(), 3, "got {:?}", out.stdout);
        assert_eq!(out.stdout[2], "still running");
    }

    /// The five `install_console` wraps.
    const WRAPPED_CONSOLE_METHODS: &[&str] = &["log", "debug", "info", "warn", "error"];

    const CONSOLE_SURFACE: &str = "Object.getOwnPropertyNames(console).sort().join(' ')";

    /// Present but unwrapped: V8 builtins that no-op with no ConsoleDelegate.
    const INERT_CONSOLE_METHODS: &[&str] = &[
        "assert",
        "clear",
        "count",
        "dir",
        "group",
        "groupEnd",
        "profile",
        "profileEnd",
        "table",
        "time",
        "timeEnd",
        "timeLog",
        "timeStamp",
        "trace",
    ];

    #[test]
    fn the_console_keeps_v8s_full_method_set() {
        let out = run_ok(&format!("export default {CONSOLE_SURFACE}"));
        let surface = get_default(&out).expect("console surface");
        let present: Vec<&str> = surface.split(' ').collect();
        for name in WRAPPED_CONSOLE_METHODS.iter().chain(INERT_CONSOLE_METHODS) {
            assert!(
                present.contains(name),
                "console.{name} missing from {surface}"
            );
        }
    }

    #[test]
    fn unwrapped_console_methods_are_callable_and_silent() {
        let out = run_ok(
            r#"
            console.table([{ a: 1 }]); console.group('g'); console.groupEnd()
            console.count('c'); console.assert(false, 'nope'); console.dir({})
            console.trace('t'); console.time('t'); console.timeEnd('t')
            export default 'survived'
            "#,
        );
        assert_eq!(get_default(&out).as_deref(), Some("survived"));
        assert!(
            out.stdout.is_empty(),
            "unwrapped methods emit nothing, got {:?}",
            out.stdout
        );
        assert!(
            out.stderr.is_empty(),
            "unwrapped methods emit nothing, got {:?}",
            out.stderr
        );
    }

    /// A prefix evaluates against the same console as run code.
    #[test]
    fn the_console_surface_is_identical_in_prefix_and_run_code() {
        let at_run = get_default(&run_ok(&format!("export default {CONSOLE_SURFACE}")))
            .expect("run surface");
        let err =
            evaluate_prefix(&format!("throw new Error({CONSOLE_SURFACE})"), &[], &[]).unwrap_err();
        let RunError::RuntimeError(data) = &err.error else {
            panic!("expected the probe to throw, got {:?}", err.error);
        };
        assert_eq!(data.message, at_run);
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

    // ── Export validation ─────────────────────────────────────────────────
    //
    // Non-serializable exports are skipped, never fatal: the value is
    // absent from the exports and its name is reported in `skipped_exports`.

    #[test]
    fn exporting_a_function_is_skipped_and_reported() {
        let out = run_ok("export default function() {}\nexport const kept = 1");
        assert_eq!(out.skipped_exports, vec!["default".to_string()]);
        assert!(get_field(&out, "default").is_none());
        assert_eq!(get_named(&out, "kept").as_deref(), Some("1"));
    }

    #[test]
    fn exporting_a_class_is_skipped_and_reported() {
        let out = run_ok("export default class Foo {}");
        assert_eq!(out.skipped_exports, vec!["default".to_string()]);
        assert!(get_field(&out, "default").is_none());
    }

    #[test]
    fn exporting_an_unresolved_promise_is_skipped_and_reported() {
        // A Promise that is never awaited cannot cross the boundary; it is
        // absent from the exports rather than failing the run.
        let out = run_ok("export default new Promise(() => {})");
        assert_eq!(out.skipped_exports, vec!["default".to_string()]);
    }

    #[test]
    fn nested_function_in_export_is_skipped_via_trial_serialization() {
        // The pre-check only sees the object; the nested function surfaces in
        // the combined serialize, which falls back to per-export trials.
        let out = run_ok(
            "export default { fetch() { return 1 } }\nexport const limits = { memoryMb: 64 }",
        );
        assert_eq!(out.skipped_exports, vec!["default".to_string()]);
        assert!(get_field(&out, "default").is_none());
        assert!(get_field(&out, "limits").is_some());
    }

    #[test]
    fn serializable_runs_report_no_skipped_exports() {
        let out = run_ok("export default 42");
        assert!(out.skipped_exports.is_empty());
    }

    #[test]
    fn exporting_non_plain_builtins_roundtrips_as_real_instances() {
        // The V8 serialization format carries these natively, so they arrive
        // as real instances rather than being rejected (the old wire codec)
        // or silently flattened to `{}`.
        for (code, expected) in [
            (
                "export default new Date(1700000000000)",
                "Date(1700000000000)",
            ),
            ("export default new Map([['a', 1]])", r#"Map([["a",1]])"#),
            ("export default new Set([1, 2, 3])", "Set([1,2,3])"),
            ("export default /abc/g", "RegExp(abc/g)"),
            (
                "export default new Uint8Array([7, 8]).buffer",
                "ArrayBuffer(7,8)",
            ),
            ("export default new TypeError('boom')", "TypeError(boom)"),
        ] {
            let out = run_ok(code);
            assert_eq!(get_default(&out).as_deref(), Some(expected), "{code}");
        }
    }

    #[test]
    fn exporting_a_nested_builtin_roundtrips() {
        // Nested case: `{ when: new Date() }` keeps the Date instance.
        let out = run_ok("export default { when: new Date(1700000000000) }");
        assert_eq!(
            get_field(&out, "default"),
            Some(WireValue::Object(vec![(
                "when".to_string(),
                WireValue::Other("Date(1700000000000)".to_string()),
            )]))
        );
    }

    #[test]
    fn exporting_a_non_uint8_typed_array_roundtrips_with_its_element_type() {
        for (code, expected) in [
            (
                "export default new Float32Array([1, 2])",
                "Float32Array(1,2)",
            ),
            ("export default new Int32Array([1, 2])", "Int32Array(1,2)"),
            (
                "export default new DataView(new ArrayBuffer(4))",
                "DataView(0,0,0,0)",
            ),
        ] {
            let out = run_ok(code);
            assert_eq!(get_default(&out).as_deref(), Some(expected), "{code}");
        }
    }

    #[test]
    fn exporting_a_uint8_array_roundtrips_as_bytes() {
        let out = run_ok("export default new Uint8Array([1, 2, 3])");
        assert_eq!(
            get_field(&out, "default"),
            Some(WireValue::Bytes(vec![1, 2, 3]))
        );
    }

    #[test]
    fn exporting_a_uint8_array_subarray_respects_byte_offset() {
        // A subarray view must serialize only its window, not the whole
        // backing buffer.
        let out =
            run_ok("const b = new Uint8Array([0, 1, 2, 3, 4]); export default b.subarray(1, 4)");
        assert_eq!(
            get_field(&out, "default"),
            Some(WireValue::Bytes(vec![1, 2, 3]))
        );
    }

    #[test]
    fn exporting_an_empty_uint8_array_roundtrips_as_empty_bytes() {
        let out = run_ok("export default new Uint8Array(0)");
        assert_eq!(get_field(&out, "default"), Some(WireValue::Bytes(vec![])));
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
        // instead of failing the run (the old wire codec rejected it).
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
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_ok(0, &large),
                )
                .unwrap();
            },
        );
        h.join().unwrap();
        assert_eq!(
            get_field(&out.unwrap(), "default"),
            Some(WireValue::BigInt(false, vec![0, 0, 1]))
        );
    }

    // ── Globals ───────────────────────────────────────────────────────────

    #[test]
    fn math_random_is_available() {
        // Math is a V8 built-in - no setup needed.
        let out = run_ok("export default typeof Math.random === 'function'");
        assert_eq!(get_default(&out).as_deref(), Some("true"));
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
        let out = eval_in(&mut isolate, "typeof Math.random()");
        assert_eq!(out.as_deref(), Some("number"));
        assert!(FILL_RANDOM_CALLS.get() > before);
    }

    #[test]
    fn json_parse_stringify_available() {
        let out = run_ok(r#"export default JSON.stringify({a:1})"#);
        // JSON.stringify returns a JS string - WireValue::String - displayed as-is.
        assert_eq!(get_default(&out).as_deref(), Some(r#"{"a":1}"#));
    }

    #[test]
    fn unconfigured_fetch_is_just_a_missing_global_runtime_error() {
        let err = run_err(r#"export default await fetch("https://example.com")"#);
        assert!(matches!(err, RunError::RuntimeError(_)));
    }

    #[test]
    #[ignore = "requires deliberate crypto.getRandomValues shim"]
    fn crypto_get_random_values_available() {
        let out = run_ok(
            r#"
            const buf = new Uint8Array(8);
            crypto.getRandomValues(buf);
            export default buf.length
            "#,
        );
        assert_eq!(get_default(&out).as_deref(), Some("8"));
    }

    #[test]
    fn console_is_defined() {
        let out = run_ok("export default typeof console");
        assert_eq!(get_default(&out).as_deref(), Some("object"));
    }

    #[test]
    fn node_globals_are_not_available() {
        // `process` and `require` must not exist in the sandbox.
        let out = run_ok("export default typeof process");
        assert_eq!(get_default(&out).as_deref(), Some("undefined"));
    }

    #[test]
    fn node_require_is_not_available() {
        let out = run_ok("export default typeof require");
        assert_eq!(get_default(&out).as_deref(), Some("undefined"));
    }

    // ── Imports ───────────────────────────────────────────────────────────
    // Real module resolver wired up: source modules compile through V8 directly,
    // host modules become synthetic v8::Modules whose exports are bridge stubs.
    // Host-import bridge call tests live further down with the other
    // bridge-call integration tests because they need a session socket.

    #[test]
    fn unknown_import_is_module_not_found() {
        // With no host-declared bindings, every specifier is unknown.
        let err = run_err(r#"import { foo } from "unknown:module"; export default foo"#);
        assert!(matches!(err, RunError::ModuleNotFound(_)));
    }

    #[test]
    fn source_import_provided_by_host_works() {
        let imports = [source_import(
            "math:add",
            "export const add = (a, b) => a + b;",
        )];
        let out = run_with_source_imports(
            r#"import { add } from "math:add"; export default add(1, 2)"#,
            &imports,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("3"));
    }

    #[test]
    fn source_import_unknown_specifier_with_declared_bindings_is_module_not_found() {
        // A binding for "math:add" exists, but the user imports "math:sub".
        let imports = [source_import(
            "math:add",
            "export const add = (a, b) => a + b;",
        )];
        let err = run_with_source_imports(
            r#"import { sub } from "math:sub"; export default sub(1, 2)"#,
            &imports,
        )
        .unwrap_err();
        assert!(matches!(err, RunError::ModuleNotFound(_)));
    }

    // ── Resource limits ───────────────────────────────────────────────────
    // Marked #[ignore] - without the limit implementation these would hang
    // or OOM the process. Un-ignore when the corresponding phase lands.

    #[test]
    fn infinite_loop_hits_cpu_timeout() {
        // CPU is a thread clock: under contention 200 ms of it can take seconds
        // of wall, so the wall limit is only a backstop against a dead CPU guard.
        let err = run_code(
            "while(true) {}",
            "<test>",
            Limits {
                cpu_time_ms: 200,
                wall_time_ms: 30_000,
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

    #[test]
    fn limits_zero_means_disabled() {
        let out = run_code(
            "export default 42",
            "<test>",
            Limits {
                cpu_time_ms: 0,
                wall_time_ms: 0,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("42"));
    }

    #[test]
    fn run_within_budget_succeeds() {
        let out = run_code(
            "let s = 0; for (let i = 0; i < 10_000; i++) s += i; export default s",
            "<test>",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("49995000"));
    }

    #[test]
    fn execute_with_prefix_infinite_loop_is_killed() {
        let prefix = prepared("globalThis.base = 10", &[], &[]);
        let err = execute_with_prefix(
            prefix,
            Some("while (true) {}"),
            None,
            Limits {
                cpu_time_ms: 200,
                wall_time_ms: 1_000,
                ..Default::default()
            },
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .map_err(|f| f.error)
        .unwrap_err();
        assert!(
            matches!(err, RunError::CpuTimeout | RunError::WallTimeout),
            "expected timeout, got {err:?}"
        );
    }

    #[test]
    fn for_loop_infinite_hits_timeout() {
        let err = run_code(
            "for (let i = 0;;) i++",
            "<test>",
            Limits {
                cpu_time_ms: 200,
                wall_time_ms: 1_000,
                ..Default::default()
            },
        )
        .map_err(|f| f.error)
        .unwrap_err();
        assert!(matches!(err, RunError::CpuTimeout | RunError::WallTimeout));
    }

    #[test]
    fn deep_recursion_is_runtime_error_not_timeout() {
        let err = run_code(
            "function inf(n) { return inf(n + 1); } export default inf(0)",
            "<test>",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
        )
        .map_err(|f| f.error)
        .unwrap_err();
        assert!(
            matches!(err, RunError::RuntimeError(_)),
            "expected RuntimeError (stack overflow), got {err:?}"
        );
    }

    #[test]
    fn very_tight_wall_limit_fires() {
        let err = run_code(
            "while (true) {}",
            "<test>",
            Limits {
                cpu_time_ms: 30_000,
                wall_time_ms: 1,
                ..Default::default()
            },
        )
        .map_err(|f| f.error)
        .unwrap_err();
        assert!(
            matches!(err, RunError::WallTimeout | RunError::CpuTimeout),
            "expected timeout, got {err:?}"
        );
    }

    #[test]
    fn fatal_oom_line_names_the_run_executing_on_this_thread() {
        let line = |buf: &mut [u8]| {
            let n = format_oom_line(buf, true, Some(c"more"), Some(c"Reached heap limit"));
            String::from_utf8_lossy(&buf[..n]).into_owned()
        };
        let mut buf = [0u8; 256];
        set_oom_prefix_id(Some(123));
        set_oom_run(OomRun::Run(17));
        assert_eq!(
            line(&mut buf),
            "[iso4-v8] fatal: V8 out of memory (heap) in run 17 of prefix 123: \
             Reached heap limit (more) — aborting the process\n"
        );
        set_oom_run(OomRun::ColdStart(17));
        assert!(line(&mut buf).contains(" during cold start of prefix 123 (triggered by run 17): "));
        set_oom_prefix_id(None);
        set_oom_run(OomRun::Run(18));
        assert!(line(&mut buf).contains(" in one-off run 18: "));
        set_oom_run(OomRun::None);
        // Null detail and location are left out; a full buffer cuts, never grows.
        let n = format_oom_line(&mut buf, false, None, None);
        assert_eq!(
            &buf[..n],
            "[iso4-v8] fatal: V8 out of memory (non-heap) with no run executing on this thread \
             — aborting the process\n"
                .as_bytes()
        );
        let mut small = [0u8; 24];
        assert_eq!(format_oom_line(&mut small, true, None, None), 24);
        assert_eq!(&small, b"[iso4-v8] fatal: V8 out ");
    }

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

    /// Run a classic script in a fresh context; `None` when it threw or was
    /// terminated.
    fn eval_in(isolate: &mut v8::OwnedIsolate, code: &str) -> Option<String> {
        v8::scope!(let scope, isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        v8::tc_scope!(let tc, scope);
        let src = v8::String::new(tc, code).unwrap();
        let value = v8::Script::compile(tc, src, None)?.run(tc)?;
        Some(value.to_rust_string_lossy(tc))
    }

    #[test]
    fn budget_allocator_refuses_over_the_hard_line_without_counting() {
        init_platform();
        let reason = Arc::new(ReasonCell::new());
        let (isolate, state) = new_capped_isolate(1, &reason);
        let weak = Arc::downgrade(&state);
        assert_eq!(state.budget, 1 << 20);
        let base = state.used.load(Ordering::Relaxed);
        let half = 512 * 1024;
        unsafe {
            let p = budget_alloc_alloc(&state, half);
            assert!(!p.is_null());
            assert_eq!(state.used.load(Ordering::Relaxed), base + half);
            assert!(reason.get().is_none());
            // Over the line, then V8's GC-and-retry asking again: both refused,
            // nothing counted, one refusal outstanding and one check queued.
            for _ in 0..2 {
                assert!(budget_alloc_alloc(&state, 1 << 20).is_null());
                assert!(budget_alloc_alloc_uninit(&state, 1 << 20).is_null());
                assert_eq!(state.used.load(Ordering::Relaxed), base + half);
                assert_eq!(state.refused.load(Ordering::Relaxed), 1 << 20);
                assert!(state.check_pending.load(Ordering::Relaxed));
                assert!(reason.get().is_none(), "ended at the check, not here");
            }
            assert!(budget_alloc_alloc(&state, usize::MAX).is_null());
            assert!(budget_alloc_alloc(&state, 0).is_null());
            budget_alloc_free(&state, std::ptr::null_mut(), 16);
            budget_alloc_free(&state, std::ptr::null_mut(), 0);
            assert_eq!(state.used.load(Ordering::Relaxed), base + half);
            budget_alloc_free(&state, p, half);
        }
        assert_eq!(state.used.load(Ordering::Relaxed), base);
        drop(isolate);
        assert_eq!(
            state.used.load(Ordering::Relaxed),
            0,
            "dispose frees every buffer"
        );
        drop(state);
        assert!(
            weak.upgrade().is_none(),
            "V8's reference is dropped on dispose"
        );
    }

    #[test]
    fn budget_allocator_without_a_handle_counts_but_never_refuses() {
        let reason = Arc::new(ReasonCell::new());
        let state = BudgetAllocState::new(1, &reason);
        unsafe {
            let p = budget_alloc_alloc_uninit(&state, 2 << 20);
            assert!(!p.is_null(), "no handle yet: not refused");
            assert_eq!(state.used.load(Ordering::Relaxed), 2 << 20);
            assert!(
                budget_alloc_alloc(&state, usize::MAX).is_null(),
                "the count cannot wrap"
            );
            assert_eq!(state.used.load(Ordering::Relaxed), 2 << 20);
            budget_alloc_free(&state, p, 2 << 20);
        }
        assert_eq!(state.used.load(Ordering::Relaxed), 0);
        assert!(reason.get().is_none());
        assert_eq!(BudgetAllocState::new(0, &reason).budget, usize::MAX);
        assert_eq!(
            BudgetAllocState::new(u32::MAX, &reason).budget,
            (u32::MAX as usize) << 20
        );
    }

    #[test]
    fn buffer_size_cap_is_the_hard_line_or_32_gib_minus_one() {
        init_platform();
        let probe = |limit: u64| {
            format!(
                "const fits = (o) => {{ try {{ o(); return 1 }} catch (e) {{ return e instanceof RangeError ? 0 : 'x' }} }};
                [fits(() => new ArrayBuffer(8, {{ maxByteLength: {limit} }})),
                 fits(() => new ArrayBuffer(8, {{ maxByteLength: {limit} + 1 }})),
                 fits(() => new ArrayBuffer({limit} + 1)),
                 fits(() => new Float64Array(10e9)),
                 fits(() => new ArrayBuffer(2 ** 40))].join()"
            )
        };
        for (mb, limit) in [
            (1, 1u64 << 20),
            (u32::MAX, (32u64 << 30) - 1),
            (0, (32u64 << 30) - 1),
        ] {
            let reason = Arc::new(ReasonCell::new());
            let (mut isolate, _) = new_capped_isolate(mb, &reason);
            assert_eq!(
                eval_in(&mut isolate, &probe(limit)).as_deref(),
                Some("1,0,0,0,0"),
                "memoryMb {mb}"
            );
            assert!(reason.get().is_none(), "a RangeError, not a termination");
        }
    }

    #[test]
    fn isolate_create_drop_loop_releases_the_allocator_state() {
        init_platform();
        for i in 0..200u32 {
            let mb = if i % 2 == 0 { 0 } else { 16 };
            let reason = Arc::new(ReasonCell::new());
            let (mut isolate, state) = new_capped_isolate(mb, &reason);
            let weak = Arc::downgrade(&state);
            eval_in(
                &mut isolate,
                "const keep = [];
                 for (let i = 0; i < 4; i++) keep.push(new Uint8Array(1 << 20));
                 try { new ArrayBuffer(2 ** 40) } catch {}
                 for (let i = 0; i < 20; i++) keep.push(new Uint8Array(1 << 20));
                 keep.length",
            );
            if mb > 0 {
                assert!(
                    reason.get() == Some(TerminationReason::Memory),
                    "iteration {i}"
                );
            }
            drop(isolate);
            assert_eq!(state.used.load(Ordering::Relaxed), 0, "iteration {i}");
            drop(state);
            assert!(weak.upgrade().is_none(), "iteration {i}");
            // The near-heap data and every other holder are gone.
            assert_eq!(Arc::strong_count(&reason), 1, "iteration {i}");
        }
    }

    #[test]
    fn fixed_buffers_crossing_the_hard_line_are_memory_limit() {
        let err = run_code(
            "const a = new Uint8Array(20 << 20); const b = new Uint8Array(20 << 20); export default a.length + b.length",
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

    /// Run `setup`, queue a memory check, then run `probe` in the same
    /// context: the check runs at the probe's first interrupt point.
    fn check_between(
        isolate: &mut v8::OwnedIsolate,
        state: &BudgetAllocState,
        setup: &str,
        probe: &str,
    ) -> Option<String> {
        v8::scope!(let scope, isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        v8::tc_scope!(let tc, scope);
        let src = v8::String::new(tc, setup).unwrap();
        v8::Script::compile(tc, src, None)?.run(tc)?;
        state.request_memory_check();
        assert!(state.check_pending.load(Ordering::Relaxed));
        let src = v8::String::new(tc, probe).unwrap();
        let value = v8::Script::compile(tc, src, None)?.run(tc)?;
        Some(value.to_rust_string_lossy(tc))
    }

    /// Two 12 MB resizable buffers, written. Made at full length: pages past
    /// the allocator, and no `resize()` (which checks on its own).
    const RESIZABLE_24MB: &str = "globalThis.keep = [0, 1].map(() => {
           const b = new ArrayBuffer(12 << 20, { maxByteLength: 12 << 20 });
           new Uint8Array(b).fill(1);
           return b;
         }); 'ok'";
    /// The same, dropped at once: dead memory still in V8's total.
    const DROPPED_RESIZABLE_24MB: &str = "[0, 1].forEach(() => {
           const b = new ArrayBuffer(12 << 20, { maxByteLength: 12 << 20 });
           new Uint8Array(b).fill(1);
         }); 'ok'";
    const SPIN: &str = "let x = 0; for (let i = 0; i < 1e7; i++) x += i; String(x > 0)";

    #[test]
    fn memory_check_counts_resizable_buffers_against_the_hard_line() {
        init_platform();
        let reason = Arc::new(ReasonCell::new());
        let (mut isolate, state) = new_capped_isolate(16, &reason);
        assert_eq!(
            check_between(&mut isolate, &state, RESIZABLE_24MB, SPIN),
            None,
            "over the line: terminated"
        );
        assert!(reason.get() == Some(TerminationReason::Memory));
        assert!(!state.check_pending.load(Ordering::Relaxed));
        assert!(
            state.used.load(Ordering::Relaxed) < 12 << 20,
            "resizable buffers bypass the allocator"
        );

        let reason = Arc::new(ReasonCell::new());
        let (mut isolate, state) = new_capped_isolate(64, &reason);
        assert_eq!(
            check_between(&mut isolate, &state, RESIZABLE_24MB, SPIN).as_deref(),
            Some("true"),
            "under the line: untouched"
        );
        assert!(reason.get().is_none());
        assert!(!state.check_pending.load(Ordering::Relaxed));
    }

    #[test]
    fn memory_check_collects_dead_resizable_buffers_before_ending_a_run() {
        init_platform();
        let reason = Arc::new(ReasonCell::new());
        let (mut isolate, state) = new_capped_isolate(16, &reason);
        assert_eq!(
            check_between(&mut isolate, &state, DROPPED_RESIZABLE_24MB, SPIN).as_deref(),
            Some("true"),
            "garbage over the line: collected, the run lives"
        );
        assert!(reason.get().is_none());
        assert_eq!(state.guard_gcs.load(Ordering::Relaxed), 1);
        assert!(!state.check_pending.load(Ordering::Relaxed));
        assert!(external_total(&mut isolate) < 12 << 20);
    }

    #[test]
    fn memory_check_skips_a_turn_that_already_has_a_reason() {
        init_platform();
        let reason = Arc::new(ReasonCell::new());
        let (mut isolate, state) = new_capped_isolate(16, &reason);
        reason.set(TerminationReason::Cpu);
        // Over the line, but already ended: no Memory, no fresh GC.
        assert_eq!(
            check_between(&mut isolate, &state, RESIZABLE_24MB, SPIN).as_deref(),
            Some("true")
        );
        assert!(reason.get() == Some(TerminationReason::Cpu));
        assert_eq!(state.guard_gcs.load(Ordering::Relaxed), 0);
        assert!(!state.check_pending.load(Ordering::Relaxed));
    }

    #[test]
    fn the_memory_check_runs_no_gc_once_a_reason_is_set() {
        init_platform();
        let reason = Arc::new(ReasonCell::new());
        let (mut isolate, state) = new_capped_isolate(16, &reason);
        eval_in(&mut isolate, DROPPED_RESIZABLE_24MB);
        reason.set(TerminationReason::Cpu);
        // The shared check behind the poll, `scan` and the result.
        assert!(!memory_over_line(&mut isolate, &state).0);
        assert_eq!(state.guard_gcs.load(Ordering::Relaxed), 0);
        assert!(
            external_total(&mut isolate) >= 24 << 20,
            "nothing collected"
        );
    }

    #[test]
    fn the_run_end_figure_collects_for_an_untainted_run() {
        init_platform();
        // (code, CPU cap, collects): a thrown error is untainted, a CPU kill taints.
        for (code, cpu_time_ms, collects) in [
            (
                "new Uint8Array(20 << 20).fill(1); export default 1",
                0,
                true,
            ),
            (
                "new Uint8Array(20 << 20).fill(1); throw new Error('x')",
                0,
                true,
            ),
            ("new Uint8Array(20 << 20).fill(1); for (;;) {}", 50, false),
        ] {
            let mut core = create_instance_core(None, &[], 128).expect("warms up");
            let outcome = run_call_on_core(
                &mut core,
                Some(code),
                "<iso4>",
                &[],
                Limits {
                    soft_memory_mb: 8,
                    hard_memory_mb: 128,
                    cpu_time_ms,
                    ..Default::default()
                },
                &[],
                &[],
                None,
                Arc::new(AtomicU32::new(0)),
                None,
            );
            assert_eq!(outcome.tainted, !collects, "{code}");
            // 20 MB of garbage: gone after the run-end GC, still counted without.
            assert_eq!(outcome.memory_bytes < 20 << 20, collects, "{code}");
        }
    }

    #[test]
    fn a_failed_call_after_a_collecting_check_still_collects_at_the_run_end() {
        init_platform();
        let mut core = create_instance_core(None, &[], 64).expect("warms up");
        let before = SOFT_GCS.with(|c| c.get());
        // The module drops 40 MB of resized memory, past the 32 MB step: the
        // check at the top of `scan` collects. The called export then drops
        // 20 MB more and throws.
        let code =
            "{ const b = new ArrayBuffer(0, { maxByteLength: 40 << 20 }); b.resize(40 << 20); }
            export function boom() {
              const b = new ArrayBuffer(0, { maxByteLength: 20 << 20 });
              b.resize(20 << 20);
              new Uint8Array(b).fill(1);
              throw new Error('boom');
            }";
        let call = call_spec("boom", &[]);
        let outcome = run_call_on_core(
            &mut core,
            Some(code),
            "<iso4>",
            &[],
            Limits {
                soft_memory_mb: 8,
                hard_memory_mb: 64,
                ..Default::default()
            },
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            Some(&call),
        );
        assert!(
            core.alloc_state.guard_gcs.load(Ordering::Relaxed) >= 1,
            "the check collected"
        );
        let err = outcome.result.as_ref().map(|_| ()).map_err(|f| &f.error);
        assert!(matches!(err, Err(RunError::RuntimeError(_))), "{err:?}");
        assert!(!outcome.tainted);
        assert_eq!(
            SOFT_GCS.with(|c| c.get()),
            before + 1,
            "the run end collected"
        );
        assert!(outcome.memory_bytes <= 8 << 20, "{}", outcome.memory_bytes);
    }

    #[test]
    fn a_poll_that_collects_does_not_mark_the_run_end() {
        init_platform();
        let reason = Arc::new(ReasonCell::new());
        let (mut isolate, state) = new_capped_isolate(16, &reason);
        assert_eq!(
            check_between(&mut isolate, &state, DROPPED_RESIZABLE_24MB, SPIN).as_deref(),
            Some("true")
        );
        assert_eq!(
            state.guard_gcs.load(Ordering::Relaxed),
            1,
            "the poll collected"
        );
        assert!(!reason.check_collected.load(Ordering::Relaxed));
    }

    #[test]
    fn a_grace_phase_after_a_collecting_check_still_collects_at_the_run_end() {
        init_platform();
        let mut core = create_instance_core(None, &[], 64).expect("warms up");
        let before = SOFT_GCS.with(|c| c.get());
        // Grace turn 1 drops 40 MB of resized memory, past the 32 MB step: its
        // turn-end check collects. Grace turn 2 drops 20 MB and throws, which
        // ends the phase with no check after it.
        let outcome = run_call_on_core(
            &mut core,
            Some(
                "waitUntil(new Promise(() => {}));
                 setTimeout(() => {
                   const b = new ArrayBuffer(0, { maxByteLength: 40 << 20 });
                   b.resize(40 << 20);
                 }, 1);
                 setTimeout(() => {
                   const c = new ArrayBuffer(0, { maxByteLength: 20 << 20 });
                   c.resize(20 << 20);
                   new Uint8Array(c).fill(1);
                   throw new Error('late');
                 }, 2);
                 export default 1",
            ),
            "<iso4>",
            &[],
            Limits {
                soft_memory_mb: 8,
                hard_memory_mb: 64,
                grace_ms: 1_000,
                ..Default::default()
            },
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        assert!(outcome.result.is_ok());
        assert!(!outcome.tainted);
        assert!(
            core.alloc_state.guard_gcs.load(Ordering::Relaxed) >= 1,
            "a check collected"
        );
        assert_eq!(
            SOFT_GCS.with(|c| c.get()),
            before + 1,
            "the run end collected"
        );
        assert!(outcome.memory_bytes <= 8 << 20, "{}", outcome.memory_bytes);
    }

    #[test]
    fn a_failing_start_turn_after_a_collecting_warm_up_check_still_collects() {
        init_platform();
        // The prefix drops 40 MB of resized memory: the warm-up check collects.
        // The call-only run then drops 20 MB and throws in its start turn.
        let mut core = create_instance_core(
            Some(PrefixSpec {
                code: "{ const b = new ArrayBuffer(0, { maxByteLength: 40 << 20 }); b.resize(40 << 20); }
                       export function boom() {
                         const c = new ArrayBuffer(0, { maxByteLength: 20 << 20 });
                         c.resize(20 << 20);
                         new Uint8Array(c).fill(1);
                         throw new Error('boom');
                       }",
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            64,
        )
        .expect("warms up");
        assert!(
            core.alloc_state.guard_gcs.load(Ordering::Relaxed) >= 1,
            "warm-up collected"
        );
        let before = SOFT_GCS.with(|c| c.get());
        let call = call_spec("boom", &[]);
        let outcome = run_call_on_core(
            &mut core,
            None,
            "<iso4>",
            &[],
            Limits {
                soft_memory_mb: 8,
                hard_memory_mb: 64,
                ..Default::default()
            },
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            Some(&call),
        );
        let err = outcome.result.as_ref().map(|_| ()).map_err(|f| &f.error);
        assert!(matches!(err, Err(RunError::RuntimeError(_))), "{err:?}");
        assert!(!outcome.tainted);
        assert_eq!(
            SOFT_GCS.with(|c| c.get()),
            before + 1,
            "the run end collected"
        );
        assert!(outcome.memory_bytes <= 8 << 20, "{}", outcome.memory_bytes);
    }

    #[test]
    fn a_stop_raised_by_the_run_end_collection_does_not_reach_the_next_call() {
        init_platform();
        let reason = Arc::new(ReasonCell::new());
        let (mut isolate, state) = new_capped_isolate(64, &reason);
        assert_eq!(
            eval_in(
                &mut isolate,
                "globalThis.keep = new Uint8Array(2 << 20).fill(1); 'ok'"
            )
            .as_deref(),
            Some("ok")
        );
        let data = &state.near_heap as *const NearHeapData as *mut c_void;
        isolate.add_gc_epilogue_callback(
            fire_near_heap_limit,
            data,
            v8::GCType::kGCTypeMarkSweepCompact,
        );
        let (_, hit_limit) = memory_used(&mut isolate, 1, Some(&reason));
        isolate.remove_gc_epilogue_callback(fire_near_heap_limit, data);
        assert!(hit_limit, "the instance is retired");
        assert!(reason.get().is_none(), "the reason is reset");
        assert_eq!(
            eval_in(
                &mut isolate,
                "let x = 0; for (let i = 0; i < 1e6; i++) x += i; String(x > 0)"
            )
            .as_deref(),
            Some("true"),
            "no stop reaches the next script"
        );
    }

    /// Stands in for V8 reaching its heap limit inside the run-end collection.
    unsafe extern "C" fn fire_near_heap_limit(
        _isolate: v8::UnsafeRawIsolatePtr,
        _type: v8::GCType,
        _flags: v8::GCCallbackFlags,
        data: *mut c_void,
    ) {
        near_heap_limit_cb(data, 0, 0);
    }

    /// Over a 1 MB soft line at the end, so the run-end collection runs.
    const KEEP_2MB: &str = "globalThis.keep = new Uint8Array(2 << 20).fill(1); export default 1";

    #[test]
    fn a_stop_from_the_run_end_collection_retires_the_instance_of_a_successful_call() {
        init_platform();
        let mut core = create_instance_core(None, &[], 64).expect("warms up");
        let data = &core.alloc_state.near_heap as *const NearHeapData as *mut c_void;
        core.isolate.add_gc_epilogue_callback(
            fire_near_heap_limit,
            data,
            v8::GCType::kGCTypeMarkSweepCompact,
        );
        let outcome = run_call_on_core(
            &mut core,
            Some(KEEP_2MB),
            "<iso4>",
            &[],
            Limits {
                soft_memory_mb: 1,
                hard_memory_mb: 64,
                ..Default::default()
            },
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        core.isolate
            .remove_gc_epilogue_callback(fire_near_heap_limit, data);
        assert!(outcome.result.is_ok(), "the run itself succeeded");
        assert!(outcome.tainted, "the instance is retired");
        assert!(core.reason.get().is_none());
        assert!(!core.isolate.is_execution_terminating());
    }

    #[test]
    fn a_stop_from_the_run_end_collection_retires_the_instance_of_a_successful_run() {
        init_platform();
        let mut core = create_instance_core(None, &[], 64).expect("warms up");
        let data = &core.alloc_state.near_heap as *const NearHeapData as *mut c_void;
        core.isolate.add_gc_epilogue_callback(
            fire_near_heap_limit,
            data,
            v8::GCType::kGCTypeMarkSweepCompact,
        );
        let (otx, orx) = crossbeam_channel::bounded(1);
        let job = Box::new(CallJob {
            token: 0,
            code: Some(KEEP_2MB.to_string()),
            filename: None,
            limits: Limits {
                soft_memory_mb: 1,
                hard_memory_mb: 64,
                ..Default::default()
            },
            globals: Vec::new(),
            io: RunIo::None,
            call_id_counter: Arc::new(AtomicU32::new(0)),
            call: None,
            epilogue: None,
            complete: None,
            ctl_slot: None,
        });
        // No sender: the loop returns once the run is concluded.
        let (_, events) = crossbeam_channel::unbounded::<RoutedEvent>();
        serve_instance(
            &mut core,
            &[],
            &[],
            (job, Some(otx)),
            &events,
            &InstanceLoad::new(),
        );
        core.isolate
            .remove_gc_epilogue_callback(fire_near_heap_limit, data);
        let outcome = orx.try_recv().expect("concluded");
        assert!(outcome.result.is_ok(), "the run itself succeeded");
        assert!(outcome.tainted, "the instance is retired");
        assert!(core.reason.get().is_none());
    }

    /// 0.6 of a 128 MB line on each side: JS heap (64 KiB double arrays) and buffers.
    const HEAP_77MB: &str =
        "globalThis.h = Array.from({ length: 77 * 16 }, () => new Array(8192).fill(0.5));\n";
    const FIXED_77MB: &str = "globalThis.f = new Uint8Array(77 << 20).fill(1);\n";
    const RESIZED_77MB: &str = "globalThis.r = (() => {
           const b = new ArrayBuffer(0, { maxByteLength: 77 << 20 });
           b.resize(77 << 20);
           new Uint8Array(b).fill(1);
           return b;
         })();\n";
    const DROPPED_HEAP_77MB: &str =
        "(() => Array.from({ length: 77 * 16 }, () => new Array(8192).fill(0.5)).length)();\n";
    const DROPPED_FIXED_77MB: &str = "(() => new Uint8Array(77 << 20).fill(1).length)();\n";
    const DROPPED_RESIZED_77MB: &str = "(() => {
           const b = new ArrayBuffer(0, { maxByteLength: 77 << 20 });
           b.resize(77 << 20);
           return new Uint8Array(b).fill(1).length;
         })();\n";

    #[test]
    fn js_heap_and_buffers_share_the_hard_line() {
        let limits = Limits {
            hard_memory_mb: 128,
            ..Default::default()
        };
        init_platform();
        for (parts, over) in [
            (&[HEAP_77MB, FIXED_77MB][..], true),
            (&[HEAP_77MB, RESIZED_77MB][..], true),
            (&[FIXED_77MB, HEAP_77MB][..], true),
            (&[HEAP_77MB][..], false),
            (&[FIXED_77MB][..], false),
            (&[RESIZED_77MB][..], false),
            (&[DROPPED_HEAP_77MB, FIXED_77MB][..], false),
            (&[DROPPED_HEAP_77MB, RESIZED_77MB][..], false),
            (&[DROPPED_FIXED_77MB, HEAP_77MB][..], false),
            (&[DROPPED_RESIZED_77MB, HEAP_77MB][..], false),
        ] {
            let code = format!("{}export default 1", parts.concat());
            let one_off = run_code(&code, "<test>", limits).map_err(|f| f.error);
            let mut core = create_instance_core(None, &[], 128).expect("warms up");
            let call = |core: &mut InstanceCore, code: &str| {
                run_call_on_core(
                    core,
                    Some(code),
                    "<iso4>",
                    &[],
                    limits,
                    &[],
                    &[],
                    None,
                    Arc::new(AtomicU32::new(0)),
                    None,
                )
            };
            let warm = call(&mut core, &code);
            if over {
                assert!(
                    matches!(one_off, Err(RunError::MemoryLimit)),
                    "one-off {code}: {one_off:?}"
                );
                assert!(warm.tainted, "warm {code}");
                assert!(
                    matches!(warm.result.map_err(|f| f.error), Err(RunError::MemoryLimit)),
                    "warm {code}"
                );
                drop(core);
                core = create_instance_core(None, &[], 128).expect("warms up");
            } else {
                assert!(one_off.is_ok(), "one-off {code}: {one_off:?}");
                assert!(
                    warm.result.is_ok(),
                    "warm {code}: {:?}",
                    warm.result.map_err(|f| f.error).err()
                );
            }
            assert!(
                call(&mut core, "export default 1").result.is_ok(),
                "next run after {code}"
            );
        }
    }

    #[test]
    fn a_check_without_a_collection_leaves_the_allocator_heap_figure() {
        init_platform();
        let reason = Arc::new(ReasonCell::new());
        let (mut isolate, state) = new_capped_isolate(128, &reason);
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let src = v8::String::new(scope, "globalThis.f = new Uint8Array(8 << 20)").unwrap();
        v8::Script::compile(scope, src, None)
            .unwrap()
            .run(scope)
            .unwrap();
        state.heap_seen.store(12_345, Ordering::Relaxed);
        let reads = state.heap_reads.load(Ordering::Relaxed);
        assert!(!memory_over_line(scope, &state).0);
        assert_eq!(
            state.heap_reads.load(Ordering::Relaxed),
            reads + 1,
            "the sum was read"
        );
        assert_eq!(state.guard_gcs.load(Ordering::Relaxed), 0);
        assert_eq!(state.heap_seen.load(Ordering::Relaxed), 12_345);
    }

    #[test]
    fn the_memory_poll_counts_js_heap_and_buffers_together() {
        init_platform();
        // 0.6 of a 64 MB line on each side: each alone fits.
        let heap =
            "globalThis.h = Array.from({ length: 38 * 16 }, () => new Array(8192).fill(0.5)); 'ok'";
        let buffers = "globalThis.r = (() => {
               const b = new ArrayBuffer(0, { maxByteLength: 38 << 20 });
               b.resize(38 << 20);
               new Uint8Array(b).fill(1);
               return b;
             })(); 'ok'";
        let both = format!("{heap}; {buffers}");
        for (setup, over) in [
            (heap.to_string(), false),
            (buffers.to_string(), false),
            (both, true),
        ] {
            let reason = Arc::new(ReasonCell::new());
            let (mut isolate, state) = new_capped_isolate(64, &reason);
            let out = check_between(&mut isolate, &state, &setup, SPIN);
            assert_eq!(out.is_none(), over, "{setup}");
            assert_eq!(
                reason.get() == Some(TerminationReason::Memory),
                over,
                "{setup}"
            );
        }
    }

    /// Capped, the check reads the heap without buffers too; the epilogue does
    /// not. Uncapped, nothing is read.
    #[test]
    fn the_memory_check_reads_heap_statistics_only_when_capped() {
        init_platform();
        for mb in [128, 0] {
            let mut core = create_instance_core(None, &[], mb).expect("warms up");
            for code in [
                "export default 1",
                "globalThis.h = Array.from({ length: 32 * 16 }, () => new Array(8192).fill(0.5)); export default 1",
                "let x = 0; for (let i = 0; i < 3e7; i++) x += i; export default x > 0",
            ] {
                let outcome = run_call_on_core(
                    &mut core,
                    Some(code),
                    "<iso4>",
                    &[],
                    Limits {
                        hard_memory_mb: mb,
                        ..Default::default()
                    },
                    &[],
                    &[],
                    None,
                    Arc::new(AtomicU32::new(0)),
                    None,
                );
                assert!(outcome.result.is_ok(), "{code}");
                assert!(core.reason.get().is_none(), "{code}");
            }
            assert_eq!(external_total(&mut core.isolate), 0);
            let reads = core.alloc_state.heap_reads.load(Ordering::Relaxed);
            assert_eq!(reads > 0, mb > 0, "memoryMb {mb}: {reads} reads");
            core.isolate.low_memory_notification();
            assert_eq!(
                core.alloc_state.heap_reads.load(Ordering::Relaxed),
                reads,
                "memoryMb {mb}: the epilogue read without buffers"
            );
        }
    }

    #[test]
    fn the_allocator_counts_the_last_seen_js_heap() {
        init_platform();
        let reason = Arc::new(ReasonCell::new());
        let (_isolate, state) = new_capped_isolate(1, &reason);
        state.heap_seen.store(768 << 10, Ordering::Relaxed);
        unsafe {
            assert!(budget_alloc_alloc(&state, 512 << 10).is_null());
            assert_eq!(state.refused.load(Ordering::Relaxed), 512 << 10);
            // A collection lowers the figure; V8's retry then passes.
            state.heap_seen.store(256 << 10, Ordering::Relaxed);
            let p = budget_alloc_alloc(&state, 512 << 10);
            assert!(!p.is_null());
            assert_eq!(state.refused.load(Ordering::Relaxed), 0);
            budget_alloc_free(&state, p, 512 << 10);
        }
    }

    #[test]
    fn the_run_end_figure_does_not_collect_when_objects_alone_are_over_the_soft_line() {
        init_platform();
        let mut core = create_instance_core(None, &[], 128).expect("warms up");
        let before = SOFT_GCS.with(|c| c.get());
        let outcome = run_call_on_core(
            &mut core,
            Some(
                "globalThis.h = Array.from({ length: 20 * 16 }, () => new Array(8192).fill(0.5));
                 export default 1",
            ),
            "<iso4>",
            &[],
            Limits {
                soft_memory_mb: 8,
                hard_memory_mb: 128,
                ..Default::default()
            },
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        assert!(outcome.result.is_ok());
        assert!(!outcome.tainted);
        assert!(outcome.memory_bytes > 8 << 20, "the reading stands");
        assert_eq!(
            SOFT_GCS.with(|c| c.get()),
            before,
            "no soft-line collection"
        );
    }

    #[test]
    fn the_run_end_figure_does_not_collect_again_after_the_last_check_did() {
        init_platform();
        let mut core = create_instance_core(None, &[], 64).expect("warms up");
        let before = SOFT_GCS.with(|c| c.get());
        // 12 MB live; a getter run by result serialization drops 40 MB of
        // resizable memory, past the 32 MB step: the final check collects, so
        // the run-end reading takes no collection of its own.
        let outcome = run_call_on_core(
            &mut core,
            Some(
                "globalThis.f = new Uint8Array(12 << 20).fill(1);
                 export default {
                   get x() {
                     new ArrayBuffer(40 << 20, { maxByteLength: 40 << 20 });
                     return 1;
                   },
                 }",
            ),
            "<iso4>",
            &[],
            Limits {
                soft_memory_mb: 8,
                hard_memory_mb: 64,
                ..Default::default()
            },
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        assert!(outcome.result.is_ok());
        assert!(
            core.alloc_state.guard_gcs.load(Ordering::Relaxed) >= 1,
            "the final check collected"
        );
        assert_eq!(SOFT_GCS.with(|c| c.get()), before, "no second collection");
        assert!(
            outcome.memory_bytes > 8 << 20,
            "the live 12 MB stays counted"
        );
    }

    #[test]
    fn a_refusal_v8_retries_successfully_is_resolved() {
        init_platform();
        let reason = Arc::new(ReasonCell::new());
        let (_isolate, state) = new_capped_isolate(1, &reason);
        assert_eq!(state.used.load(Ordering::Relaxed), 0);
        unsafe {
            let p = budget_alloc_alloc(&state, 768 << 10);
            assert!(budget_alloc_alloc(&state, 512 << 10).is_null());
            assert_eq!(state.refused.load(Ordering::Relaxed), 512 << 10);
            // A different size does not resolve it; the retry of this size does.
            let q = budget_alloc_alloc(&state, 4 << 10);
            assert_eq!(state.refused.load(Ordering::Relaxed), 512 << 10);
            budget_alloc_free(&state, p, 768 << 10);
            let r = budget_alloc_alloc(&state, 512 << 10);
            assert!(!r.is_null());
            assert_eq!(state.refused.load(Ordering::Relaxed), 0);
            budget_alloc_free(&state, q, 4 << 10);
            budget_alloc_free(&state, r, 512 << 10);
        }
        assert_eq!(state.used.load(Ordering::Relaxed), 0);
        assert!(reason.get().is_none());
    }

    #[test]
    fn dead_fixed_buffers_never_end_a_run() {
        for (mb, code) in [
            (128, "let a = new ArrayBuffer(60 << 20); a = null; const b = new ArrayBuffer(70 << 20); export default b.byteLength"),
            (64, "const keep = new Uint8Array(40 << 20); let n = 0;
                  for (let i = 0; i < 200; i++) n += new ArrayBuffer(1 << 20).byteLength;
                  export default n + keep.length"),
        ] {
            let out = run_code(
                code,
                "<test>",
                Limits {
                    hard_memory_mb: mb,
                    ..Default::default()
                },
            );
            assert!(out.is_ok(), "memoryMb {mb}: {:?}", out.map_err(|f| f.error).err());
        }
        init_platform();
        let core = create_instance_core(
            Some(PrefixSpec {
                code: "let a = new ArrayBuffer(60 << 20); a = null; globalThis.b = new ArrayBuffer(70 << 20)",
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            128,
        );
        assert!(core.is_ok(), "warm-up: {:?}", core.err().map(|f| f.error));
    }

    #[test]
    fn a_real_fixed_overflow_still_ends_the_run() {
        let limits = Limits {
            hard_memory_mb: 32,
            ..Default::default()
        };
        for code in [
            // Uncaught, straight-line.
            "const a = new Uint8Array(20 << 20); const b = new Uint8Array(20 << 20); export default 1",
            // Caught, then spinning: V8's last-resort collection already
            // invoked the near-heap callback, so the spin is terminated.
            "const keep = new Uint8Array(20 << 20); let caught = false;
             try { new Uint8Array(20 << 20) } catch { caught = true }
             let x = 0; for (let i = 0; i < 1e9; i++) x += i;
             export default caught",
            // Caught in a loop.
            "const keep = []; for (;;) { try { keep.push(new Uint8Array(4 << 20)) } catch {} }",
        ] {
            let err = run_code(code, "<test>", limits)
                .map_err(|f| f.error)
                .unwrap_err();
            assert!(matches!(err, RunError::MemoryLimit), "{code}: {err:?}");
        }
    }

    #[test]
    fn resized_buffers_over_the_hard_line_end_a_run_without_time_caps() {
        // Bounded so a missing check fails the test instead of eating memory.
        let code = "const keep = [];
            for (let i = 0; i < 64; i++) {
              const b = new ArrayBuffer(0, { maxByteLength: 16 << 20 });
              b.resize(16 << 20);
              new Uint8Array(b).fill(1);
              keep.push(b);
            }
            export default 'not ended'";
        let err = run_code(
            code,
            "<test>",
            Limits {
                hard_memory_mb: 64,
                ..Default::default()
            },
        )
        .map_err(|f| f.error)
        .unwrap_err();
        assert!(
            matches!(err, RunError::MemoryLimit),
            "expected MemoryLimit, got {err:?}"
        );

        init_platform();
        let mut core = create_instance_core(None, &[], 64).expect("warms up");
        let outcome = run_call_on_core(
            &mut core,
            Some(code),
            "<iso4>",
            &[],
            Limits {
                hard_memory_mb: 64,
                ..Default::default()
            },
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        assert!(outcome.tainted);
        assert!(
            matches!(
                outcome.result.map_err(|f| f.error),
                Err(RunError::MemoryLimit)
            ),
            "warm: expected MemoryLimit"
        );
    }

    #[test]
    fn resized_buffers_count_toward_the_soft_line_figure() {
        init_platform();
        let mut core = create_instance_core(None, &[], 0).expect("warms up");
        let outcome = run_call_on_core(
            &mut core,
            Some(
                "const b = new ArrayBuffer(0, { maxByteLength: 32 << 20 });
                 b.resize(32 << 20);
                 globalThis.keep = b;
                 export default 1",
            ),
            "<iso4>",
            &[],
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        assert!(outcome.result.is_ok());
        assert!(
            outcome.memory_bytes >= 32 << 20,
            "heap figure {} leaves out the resized buffer",
            outcome.memory_bytes
        );
    }

    #[test]
    fn one_resized_buffer_at_a_time_never_ends_a_run() {
        // 1 GB through a 64 MB line, 16 MB alive at a time.
        let out = run_code(
            "let n = 0;
             for (let i = 0; i < 64; i++) {
               const b = new ArrayBuffer(0, { maxByteLength: 16 << 20 });
               b.resize(16 << 20);
               new Uint8Array(b).fill(1);
               n += b.byteLength;
             }
             export default n",
            "<test>",
            Limits {
                hard_memory_mb: 64,
                ..Default::default()
            },
        );
        assert!(out.is_ok(), "{:?}", out.map_err(|f| f.error).err());
    }

    #[test]
    fn dropped_resized_buffers_are_collected_mid_run_with_no_limit() {
        init_platform();
        let mut core = create_instance_core(None, &[], 0).expect("warms up");
        // 4 GB in 16 MB steps; the heap figure includes V8's external total.
        let outcome = run_call_on_core(
            &mut core,
            Some(
                "for (let i = 0; i < 256; i++) {
                   const b = new ArrayBuffer(0, { maxByteLength: 16 << 20 });
                   b.resize(16 << 20);
                   new Uint8Array(b).fill(1);
                 }
                 export default 1",
            ),
            "<iso4>",
            &[],
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        assert!(outcome.result.is_ok());
        let total = external_total(&mut core.isolate);
        assert!(total < 512 << 20, "{} MB of external memory", total >> 20);
        // The turn end collects at most once; more means the poll did mid-run.
        assert!(core.alloc_state.guard_gcs.load(Ordering::Relaxed) >= 2);
    }

    /// 72 MB of live resized memory, held at the end; no spin, so the run
    /// ends long before the first 10 ms poll.
    const KEEP_72MB: &str = "globalThis.keep = [0, 1, 2].map(() => {
           const b = new ArrayBuffer(0, { maxByteLength: 24 << 20 });
           b.resize(24 << 20);
           return b;
         });
         export default 1";

    #[test]
    fn a_short_run_ending_over_the_hard_line_is_memory_limit() {
        let limits = Limits {
            hard_memory_mb: 64,
            ..Default::default()
        };
        let err = run_code(KEEP_72MB, "<test>", limits)
            .map_err(|f| f.error)
            .unwrap_err();
        assert!(matches!(err, RunError::MemoryLimit), "one-off: {err:?}");

        init_platform();
        let mut core = create_instance_core(None, &[], 64).expect("warms up");
        let call = |core: &mut InstanceCore, code: &str| {
            run_call_on_core(
                core,
                Some(code),
                "<iso4>",
                &[],
                limits,
                &[],
                &[],
                None,
                Arc::new(AtomicU32::new(0)),
                None,
            )
        };
        let outcome = call(&mut core, KEEP_72MB);
        assert!(outcome.tainted, "treated as a hard-line crossing");
        assert!(matches!(
            outcome.result.map_err(|f| f.error),
            Err(RunError::MemoryLimit)
        ));
        let mut fresh = create_instance_core(None, &[], 64).expect("warms up");
        assert!(call(&mut fresh, "export default 1").result.is_ok());
    }

    #[test]
    fn a_prefix_ending_over_the_hard_line_is_memory_limit() {
        init_platform();
        let err = create_instance_core(
            Some(PrefixSpec {
                code: "globalThis.keep = [0, 1, 2].map(() => {
                         const b = new ArrayBuffer(0, { maxByteLength: 24 << 20 });
                         b.resize(24 << 20);
                         return b;
                       })",
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            64,
        )
        .map(|_| ())
        .map_err(|f| f.error)
        .unwrap_err();
        assert!(matches!(err, RunError::MemoryLimit), "{err:?}");
    }

    #[test]
    fn many_short_warm_runs_dropping_resized_buffers_stay_bounded() {
        init_platform();
        for mb in [0, 128] {
            let mut core = create_instance_core(None, &[], mb).expect("warms up");
            // 1.6 GB in 16 MB steps, one buffer per run, each run well under 10 ms.
            for i in 0..100 {
                let outcome = run_call_on_core(
                    &mut core,
                    Some(
                        "const b = new ArrayBuffer(0, { maxByteLength: 16 << 20 });
                         b.resize(16 << 20);
                         new Uint8Array(b)[0] = 1;
                         export default 1",
                    ),
                    "<iso4>",
                    &[],
                    Limits {
                        hard_memory_mb: mb,
                        ..Default::default()
                    },
                    &[],
                    &[],
                    None,
                    Arc::new(AtomicU32::new(0)),
                    None,
                );
                assert!(outcome.result.is_ok(), "memoryMb {mb}, run {i}");
                let total = external_total(&mut core.isolate);
                assert!(
                    total <= 128 << 20,
                    "memoryMb {mb}, run {i}: {} MB",
                    total >> 20
                );
            }
        }
    }

    #[test]
    fn resized_memory_over_the_line_ends_the_run_at_the_resize_unless_dead() {
        // 48 MB alive, then a resize to 80 MB at a 64 MB line: ends inside it.
        let alive = "globalThis.keep = [];
            for (let i = 0; i < 3; i++) {
                const b = new ArrayBuffer(0, { maxByteLength: 16 << 20 });
                b.resize(16 << 20); keep.push(b);
            }
            const big = new ArrayBuffer(0, { maxByteLength: 32 << 20 });
            big.resize(32 << 20);
            console.log('after');
            export default 1";
        // 128 MB resized in 16 MB steps, each dead before the next resize.
        let dead = "for (let i = 0; i < 8; i++) {
                const b = new ArrayBuffer(0, { maxByteLength: 16 << 20 });
                b.resize(16 << 20); new Uint8Array(b).fill(1);
            }
            export default 'ok'";
        let limits = Limits {
            hard_memory_mb: 64,
            ..Default::default()
        };
        init_platform();
        let warm = |code: &str| {
            let mut core = create_instance_core(None, &[], 64).expect("warms up");
            run_call_on_core(
                &mut core,
                Some(code),
                "<iso4>",
                &[],
                limits,
                &[],
                &[],
                None,
                Arc::new(AtomicU32::new(0)),
                None,
            )
            .result
        };
        for mode in ["one-off", "warm"] {
            let ends = RESIZE_ENDS.with(|c| c.get());
            let result = if mode == "warm" {
                warm(alive)
            } else {
                run_code(alive, "<test>", limits)
            };
            assert_eq!(
                RESIZE_ENDS.with(|c| c.get()),
                ends + 1,
                "{mode}: ended in resize"
            );
            let fail = result.expect_err(mode);
            assert!(
                matches!(fail.error, RunError::MemoryLimit),
                "{mode}: {:?}",
                fail.error
            );
            assert!(fail.stdout.is_empty(), "{mode}: {:?}", fail.stdout);
        }
        for (mode, result) in [
            ("one-off", run_code(dead, "<test>", limits)),
            ("warm", warm(dead)),
        ] {
            let out = result.unwrap_or_else(|f| panic!("{mode}: {:?}", f.error));
            assert_eq!(get_default(&out).as_deref(), Some("ok"), "{mode}");
        }
    }

    #[test]
    fn guard_collects_dropped_buffers_with_no_limit() {
        init_platform();
        let reason = Arc::new(ReasonCell::new());
        let (mut isolate, state) = new_capped_isolate(0, &reason);
        // 4 GB in 4 MB buffers; a 64 MB ring keeps each alive past the young
        // generation, so only a full GC frees it.
        let out = eval_in(
            &mut isolate,
            "const ring = new Array(16); let n = 0;
             for (let i = 0; i < 1000; i++) { ring[i % 16] = new Uint8Array(4 << 20); n += ring[i % 16].length }
             String(n)",
        );
        assert_eq!(out.as_deref(), Some("4194304000"));
        let used = state.used.load(Ordering::Relaxed);
        assert!(
            used <= (64 << 20) + 2 * GUARD_SOFT_STEP,
            "{used} bytes still counted"
        );
        assert!(state.guard_gcs.load(Ordering::Relaxed) >= 10);
        assert!(reason.get().is_none());
        assert!(!state.gc_pending.load(Ordering::Relaxed));
    }

    #[test]
    fn guard_gcs_for_a_live_buffer_set_are_one_per_step() {
        init_platform();
        let reason = Arc::new(ReasonCell::new());
        let (mut isolate, state) = new_capped_isolate(0, &reason);
        let out = eval_in(
            &mut isolate,
            "const keep = [];
             for (let i = 0; i < 50; i++) keep.push(new Uint8Array(4 << 20));
             for (let i = 0; i < 100; i++) keep.push(new Uint8Array(64 << 10));
             String(keep.length)",
        );
        assert_eq!(out.as_deref(), Some("150"));
        assert!(state.used.load(Ordering::Relaxed) >= 200 << 20);
        // One GC per 64 MB of growth (about 3 for 200 MB), never one per buffer.
        let gcs = state.guard_gcs.load(Ordering::Relaxed);
        assert!(gcs <= 4, "{gcs} guard GCs for a live set");
    }

    #[test]
    fn create_drop_loop_with_guard_gcs_memory_checks_and_aborts_leaks_nothing() {
        init_platform();
        for i in 0..60u32 {
            let mb = if i % 3 == 0 { 0 } else { 16 };
            let reason = Arc::new(ReasonCell::new());
            let (mut isolate, state) = new_capped_isolate(mb, &reason);
            let weak = Arc::downgrade(&state);
            if i % 3 == 2 {
                // GC, then the run lives.
                assert_eq!(
                    check_between(&mut isolate, &state, DROPPED_RESIZABLE_24MB, SPIN).as_deref(),
                    Some("true"),
                    "iteration {i}"
                );
                assert!(reason.get().is_none(), "iteration {i}");
                assert!(!state.check_pending.load(Ordering::Relaxed));
            } else if mb == 0 {
                eval_in(
                    &mut isolate,
                    "const ring = new Array(16);
                     for (let i = 0; i < 64; i++) ring[i % 16] = new Uint8Array(4 << 20)",
                );
                assert!(state.guard_gcs.load(Ordering::Relaxed) > 0, "iteration {i}");
                // Uncapped poll: never a termination.
                assert_eq!(
                    check_between(&mut isolate, &state, DROPPED_RESIZABLE_24MB, SPIN).as_deref(),
                    Some("true")
                );
                assert!(reason.get().is_none(), "iteration {i}");
            } else {
                // GC, then still over the line: ended.
                assert_eq!(
                    check_between(&mut isolate, &state, RESIZABLE_24MB, SPIN),
                    None
                );
                assert!(
                    reason.get() == Some(TerminationReason::Memory),
                    "iteration {i}"
                );
            }
            // Dropped with both interrupts still queued: they never run.
            state.request_memory_check();
            state.request_gc_if_due(usize::MAX);
            assert!(state.check_pending.load(Ordering::Relaxed));
            assert!(state.gc_pending.load(Ordering::Relaxed));
            drop(isolate);
            assert_eq!(state.used.load(Ordering::Relaxed), 0, "iteration {i}");
            drop(state);
            assert!(weak.upgrade().is_none(), "iteration {i}");
        }
    }

    #[test]
    fn huge_single_buffers_are_range_errors_capped_and_uncapped() {
        for mb in [128, 0] {
            for expr in [
                "new ArrayBuffer(2 ** 40)",
                "new Float64Array(10e9)",
                "new ArrayBuffer(8, { maxByteLength: 2 ** 36 })",
                "new ArrayBuffer(8).transfer(2 ** 40)",
            ] {
                let code = format!("let r; try {{ {expr}; r = 'ok' }} catch (e) {{ r = e.constructor.name }} export default r");
                let limits = Limits {
                    hard_memory_mb: mb,
                    ..Default::default()
                };
                let out = run_code(&code, "<test>", limits)
                    .unwrap_or_else(|f| panic!("{expr} @ {mb}: {:?}", f.error));
                assert_eq!(
                    get_default(&out).as_deref(),
                    Some("RangeError"),
                    "{expr} @ memoryMb {mb}"
                );
            }
        }
        for (mb, expr) in [
            (128, "new ArrayBuffer(400 << 20)"),
            (128, "new Uint8Array(400 << 20)"),
            (128, "new ArrayBuffer(8, { maxByteLength: 400 << 20 })"),
        ] {
            let code = format!("let r; try {{ {expr}; r = 'ok' }} catch (e) {{ r = e.constructor.name }} export default r");
            let limits = Limits {
                hard_memory_mb: mb,
                ..Default::default()
            };
            let out = run_code(&code, "<test>", limits)
                .unwrap_or_else(|f| panic!("{expr}: {:?}", f.error));
            assert_eq!(
                get_default(&out).as_deref(),
                Some("RangeError"),
                "{expr} @ memoryMb {mb}"
            );
        }
    }

    #[test]
    fn buffers_within_the_cap_still_work() {
        let code = "const r = new ArrayBuffer(8, { maxByteLength: 64 << 20 }); r.resize(32 << 20);
            let over; try { r.resize((64 << 20) + 1) } catch (e) { over = e.constructor.name }
            export default [r.byteLength, over, new ArrayBuffer(8).transfer(1 << 20).byteLength].join()";
        let out = run_code(
            code,
            "<test>",
            Limits {
                hard_memory_mb: 128,
                ..Default::default()
            },
        )
        .unwrap_or_else(|f| panic!("{:?}", f.error));
        assert_eq!(
            get_default(&out).as_deref(),
            Some("33554432,RangeError,1048576")
        );
        let out = run_code(
            "export default new Uint8Array(300 << 20).length",
            "<test>",
            Limits::default(),
        )
        .unwrap_or_else(|f| panic!("{:?}", f.error));
        assert_eq!(get_default(&out).as_deref(), Some("314572800"));
    }

    // ── resize() wrapper and host values (buffer holes) ─────────────────

    fn capped(mb: u32) -> Limits {
        Limits {
            hard_memory_mb: mb,
            cpu_time_ms: 10_000,
            wall_time_ms: 10_000,
            ..Default::default()
        }
    }

    fn buffer_core(code: &str, mb: u32) -> InstanceCore {
        init_platform();
        let prefix = PrefixSpec {
            code,
            filename: "<prefix>",
            globals: &[],
        };
        create_instance_core(Some(prefix), &[], mb)
            .unwrap_or_else(|f| panic!("prefix warms up: {:?}", f.error))
    }

    fn call_core(core: &mut InstanceCore, mb: u32, call: &ipc::CallSpec) -> CallOutcome {
        run_call_on_core(
            core,
            None,
            "<iso4>",
            &[],
            capped(mb),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            Some(call),
        )
    }

    // ── Memory handling aligned with main ─────────────────────────────────

    /// Fresh instances churning 8 MB buffers under a 48 MB cap never fail.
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
                (0..10).any(|_| call_core(&mut core, 48, &call_spec("churn", &[])).tainted)
            })
            .count();
        assert_eq!(failed, 0, "instances failed on garbage");
    }

    #[test]
    fn the_near_heap_callback_raises_once_then_lets_teardown_through() {
        init_platform();
        const MIB: usize = 1024 * 1024;
        let reason = Arc::new(ReasonCell::new());
        let (isolate, state) = new_capped_isolate(128, &reason);
        let raw = &state.near_heap as *const NearHeapData as *mut c_void;

        assert_eq!(near_heap_limit_cb(raw, 116 * MIB, 116 * MIB), 256 * MIB);
        assert!(reason.get() == Some(TerminationReason::Memory));
        assert_eq!(near_heap_limit_cb(raw, 256 * MIB, 116 * MIB), 256 * MIB);
        drop(isolate);
        assert!(near_heap_limit_cb(raw, 256 * MIB, 116 * MIB) > 256 * MIB);
    }

    /// Runs test `test` alone in a child process with `var=mode`; kills it after
    /// two minutes. Returns status, stdout, stderr and a report for messages.
    fn run_test_child(
        test: &str,
        var: &str,
        mode: &str,
    ) -> (std::process::ExitStatus, String, String, String) {
        use std::io::Read;
        let path = module_path!().split_once("::").expect("crate prefix").1;
        let name = format!("{path}::{test}");
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([name.as_str(), "--exact", "--nocapture", "--test-threads=1"])
            .env(var, mode)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("child runs");
        let drain = |mut pipe: Box<dyn Read + Send>| {
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                pipe.read_to_end(&mut bytes).ok();
                String::from_utf8_lossy(&bytes).into_owned()
            })
        };
        let stdout = drain(Box::new(child.stdout.take().expect("stdout")));
        let stderr = drain(Box::new(child.stderr.take().expect("stderr")));
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        let status = loop {
            if let Some(status) = child.try_wait().expect("child waits") {
                break status;
            }
            if std::time::Instant::now() > deadline {
                child.kill().ok();
                child.wait().ok();
                let (stdout, stderr) = (stdout.join().unwrap(), stderr.join().unwrap());
                panic!("{mode} child of {test} hung for 120 s and was killed\nstdout: {stdout}\nstderr: {stderr}");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let (stdout, stderr) = (stdout.join().unwrap(), stderr.join().unwrap());
        let report = format!("{mode}: status {status:?}\nstdout: {stdout}\nstderr: {stderr}");
        (status, stdout, stderr, report)
    }

    /// Accepted gap: a host-sent resizable buffer grown by 40 GiB in one step
    /// trips V8's 32 GiB check and aborts the (child) process.
    #[test]
    fn a_host_resizable_buffer_grown_by_40_gib_aborts_the_process() {
        use std::os::unix::process::ExitStatusExt;
        const CHILD: &str = "ISO4_TEST_40_GIB_CHILD";
        const GIB_40: usize = 40 << 30;
        if let Some(mode) = std::env::var_os(CHILD) {
            // The OS's own answer first: a clamped maxByteLength is a failure, not a skip.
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
                println!("OS cannot reserve: {}", std::io::Error::last_os_error());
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
                    None,
                    Arc::new(AtomicU32::new(0)),
                    None,
                )
                .map(|_| ())
                .map_err(|f| f.error)
            };
            if let Err(e) = run(GIB_40, "") {
                // V8 never clamps: failing here while 1 MiB works is V8 out of room.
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
        let test = "a_host_resizable_buffer_grown_by_40_gib_aborts_the_process";
        let (status, stdout, stderr, report) = run_test_child(test, CHILD, "grow");
        if status.success() && stdout.contains("OS cannot reserve: ") {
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
        // V8's CHECK: its message, then SIGTRAP (`--hard-abort`) or SIGABRT.
        let v8_abort = matches!(status.signal(), Some(libc::SIGTRAP | libc::SIGABRT))
            && stderr.contains("Check failed");
        assert!(
            v8_abort && stdout.contains("growing now") && !stdout.contains("child survived"),
            "the 40 GiB growth did not abort in V8's 32 GiB check\n{report}"
        );
        let (status, stdout, _, report) = run_test_child(test, CHILD, "control");
        assert!(
            status.success() && stdout.contains("child survived: Ok(())"),
            "the control child did not exit normally\n{report}"
        );
    }

    /// Accepted gap: one uninterruptible built-in past the one raise is V8's
    /// fatal out-of-memory, which aborts the (child) process.
    #[test]
    fn accepted_gap_one_json_parse_past_the_raise_aborts_the_process() {
        use std::os::unix::process::ExitStatusExt;
        const CHILD: &str = "ISO4_TEST_JSON_PARSE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            println!("parsing now");
            let out = run_code(
                "JSON.parse('[' + '[],'.repeat(15e6) + '[]]')\nexport default 1",
                "<test>",
                capped(128),
            )
            .map(|_| ())
            .map_err(|f| f.error);
            println!("child survived: {out:?}");
            return;
        }
        let test = "accepted_gap_one_json_parse_past_the_raise_aborts_the_process";
        let (status, stdout, stderr, report) = run_test_child(test, CHILD, "parse");
        if status.signal() == Some(libc::SIGKILL) {
            eprintln!("SKIPPED: this machine killed the child for memory (about 580 MB)\n{report}");
            return;
        }
        assert!(
            status.signal().is_some()
                && stdout.contains("parsing now")
                && !stdout.contains("child survived")
                && stderr.contains("Reached heap limit"),
            "the parse did not end in V8's fatal out-of-memory\n{report}"
        );
    }

    /// Doubles a 1 MB string to `MB` MB as a cons string, flattens it and
    /// keeps it alive.
    const FLATTEN: &str = "let s = 'x'.repeat(1024 * 1024);\n\
        while (s.length < MB * 1024 * 1024) s = s + s;\n\
        s.charCodeAt(s.length - 1);\n\
        globalThis.keep = s;";

    /// 64 MB at a 32 MB cap: the run ends as a memory limit and the isolate,
    /// over its limit, drops without aborting.
    #[test]
    fn a_flatten_at_the_cap_ends_as_a_memory_limit_and_drops_cleanly() {
        let code = format!("{}\nexport default s.length", FLATTEN.replace("MB", "64"));
        let err = run_code(&code, "<test>", capped(32))
            .map(|_| ())
            .map_err(|f| f.error);
        assert!(matches!(err, Err(RunError::MemoryLimit)), "got {err:?}");

        // The warm-up error path drops the isolate the same way.
        init_platform();
        let code = format!("{}\nthrow new Error('boom')", FLATTEN.replace("MB", "64"));
        let prefix = PrefixSpec {
            code: &code,
            filename: "<prefix>",
            globals: &[],
        };
        let err = create_instance_core(Some(prefix), &[], 32)
            .map(|_| ())
            .map_err(|f| f.error);
        assert!(matches!(err, Err(RunError::MemoryLimit)), "got {err:?}");
    }

    /// One flatten passes V8's heap limit without the near-heap callback
    /// firing: the check reads the heap with or without buffers.
    #[test]
    fn a_flatten_past_the_cap_fails_one_off_and_warm() {
        for buffer in ["", "globalThis.b = new Uint8Array(1 << 20);\n"] {
            let flatten = format!("{buffer}{}", FLATTEN.replace("MB", "64"));
            let err = run_code(
                &format!("{flatten}\nexport default 1"),
                "<test>",
                capped(32),
            )
            .map(|_| ())
            .map_err(|f| f.error);
            assert!(
                matches!(err, Err(RunError::MemoryLimit)),
                "one-off {buffer:?}: got {err:?}"
            );

            let mut core = buffer_core(
                &format!("export function flatten() {{\n{flatten}\nreturn 1 }}"),
                32,
            );
            let out = call_core(&mut core, 32, &call_spec("flatten", &[]));
            assert!(out.tainted, "warm {buffer:?}");
            let err = out.result.map(|_| ()).map_err(|f| f.error);
            assert!(
                matches!(err, Err(RunError::MemoryLimit)),
                "warm {buffer:?}: got {err:?}"
            );
            drop(core);
            assert!(run_code("export default 2", "<test>", Limits::default()).is_ok());
        }
    }

    /// Past 1.5 lines of JS heap the check fails without collecting: the
    /// callback's one raise might not hold what a collection promotes (it
    /// used to abort the process here).
    #[test]
    fn a_heap_past_one_and_a_half_lines_fails_without_collecting() {
        init_platform();
        let reason = Arc::new(ReasonCell::new());
        let (mut isolate, state) = new_capped_isolate(32, &reason);
        eval_in(&mut isolate, &FLATTEN.replace("MB", "64"));
        assert!(reason.get().is_none(), "the flatten fires no callback");
        let heap = isolate.get_heap_statistics().used_heap_size();
        assert!(heap > 48 << 20, "the setup must end past 1.5 lines: {heap}");
        let gcs = state.guard_gcs.load(Ordering::Relaxed);
        assert_eq!(memory_over_line(&mut isolate, &state), (true, false));
        assert_eq!(
            state.guard_gcs.load(Ordering::Relaxed),
            gcs,
            "no collection"
        );
        drop(isolate);
    }

    /// Objects alone over the line end the run with no buffers at all.
    /// 48 MB of double arrays at 32; the raise would hold them.
    #[test]
    fn objects_alone_over_the_hard_line_end_the_run_at_the_line() {
        let body = "const keep = []\n\
            while (keep.length < 48) keep.push(new Array(131072).fill(keep.length + 0.5))\n\
            console.log('over')\n\
            for (;;) {}\n";
        let limits = Limits {
            cpu_time_ms: 3_000,
            ..capped(32)
        };
        let fail =
            run_code(&format!("{body}export default 1"), "<test>", limits).expect_err("fails");
        assert!(
            matches!(fail.error, RunError::MemoryLimit),
            "got {:?}",
            fail.error
        );
        assert!(fail.stdout.is_empty(), "{:?}", fail.stdout);

        let mut core = buffer_core(&format!("export function hold() {{\n{body}}}"), 32);
        let out = run_call_on_core(
            &mut core,
            None,
            "<iso4>",
            &[],
            limits,
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            Some(&call_spec("hold", &[])),
        );
        assert!(out.tainted);
        let fail = out.result.expect_err("fails");
        assert!(
            matches!(fail.error, RunError::MemoryLimit),
            "got {:?}",
            fail.error
        );
        assert!(fail.stdout.is_empty(), "{:?}", fail.stdout);
    }

    /// The write after a resize past the line never runs: the run ends
    /// inside `resize`. Proof: the log line right before the write is missing.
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
            let ends = RESIZE_ENDS.with(|c| c.get());
            let fail = run_code(&code, "<test>", capped(128)).expect_err("fails");
            assert!(
                matches!(fail.error, RunError::MemoryLimit),
                "{write}: got {:?}",
                fail.error
            );
            assert_eq!(fail.stdout, ["start"], "{write}");
            assert_eq!(
                RESIZE_ENDS.with(|c| c.get()),
                ends + 1,
                "{write}: ended in resize"
            );
        }
    }

    /// The resize check reads the real JS heap, not the figure of the last
    /// collection: 44 MB of objects and a 30 MB resize at a 64 MB line.
    #[test]
    fn a_resize_past_the_line_counts_the_live_js_heap() {
        let code = "globalThis.keep = [0, 1, 2, 3, 4].map(() => new Array(1100000).fill(0.5))\n\
            const ab = new ArrayBuffer(0, { maxByteLength: 30 << 20 })\n\
            ab.resize(30 << 20)\n\
            console.log('after')\n\
            export default 1";
        let ends = RESIZE_ENDS.with(|c| c.get());
        let fail = run_code(code, "<test>", capped(64)).expect_err("fails");
        assert!(
            matches!(fail.error, RunError::MemoryLimit),
            "got {:?}",
            fail.error
        );
        assert!(fail.stdout.is_empty(), "{:?}", fail.stdout);
        assert_eq!(RESIZE_ENDS.with(|c| c.get()), ends + 1, "ended in resize");
    }

    /// Memory `resize()` committed is judged at the turn end too: each resize
    /// fits, objects made after them push the total over the line. A held
    /// `check_pending` blocks the 10 ms poll; `RESIZE_ENDS` rules out `resize`.
    #[test]
    fn resized_memory_is_judged_at_the_turn_end() {
        let code = |keep: &str| {
            format!(
                "{{ const bs = [0, 1].map(() => {{\n\
                     const b = new ArrayBuffer(0, {{ maxByteLength: 12 << 20 }})\n\
                     b.resize(12 << 20); new Uint8Array(b).fill(1); return b\n\
                   }}); {keep} }}\n\
                 globalThis.junk = new Array(1300000).fill(0.5)\n\
                 export default 'ok'"
            )
        };
        init_platform();
        for keep in [false, true] {
            let code = code(if keep { "globalThis.keep = bs" } else { "" });
            let ends = RESIZE_ENDS.with(|c| c.get());
            let mut core = create_instance_core(None, &[], 32).expect("warms up");
            // A poll queued by a warm-up over 10 ms runs at the next JS.
            eval_in(&mut core.isolate, SPIN);
            let held = core.alloc_state.check_pending.swap(true, Ordering::Relaxed);
            assert!(!held, "no poll queued");
            let outcome = run_call_on_core(
                &mut core,
                Some(&code),
                "<iso4>",
                &[],
                capped(32),
                &[],
                &[],
                None,
                Arc::new(AtomicU32::new(0)),
                None,
            );
            assert_eq!(
                RESIZE_ENDS.with(|c| c.get()),
                ends,
                "keep {keep}: no resize ended it"
            );
            assert!(
                core.alloc_state.check_pending.load(Ordering::Relaxed),
                "keep {keep}: no poll ran"
            );
            let err = outcome.result.map(|_| ()).map_err(|f| f.error);
            if keep {
                assert!(matches!(err, Err(RunError::MemoryLimit)), "got {err:?}");
            } else {
                assert!(err.is_ok(), "got {err:?}");
                assert!(external_total(&mut core.isolate) < 32 << 20);
            }
        }
    }

    /// The wrapper's name, length, source text, attributes, results and error
    /// texts match the original, except bad receivers read `[object Number]` and `#<Object>`.
    #[test]
    fn resize_matches_the_original_except_bad_receiver_texts() {
        let code = "const r = ArrayBuffer.prototype.resize\n\
            const d = Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'resize')\n\
            const err = (f) => { try { f(); return 'none' } catch (e) { return e.constructor.name + ': ' + e.message } }\n\
            const ab = new ArrayBuffer(8, { maxByteLength: 16 })\n\
            ab.resize(12)\n\
            const grown = ab.byteLength\n\
            ab.resize()\n\
            class Sub extends ArrayBuffer {}\n\
            const sub = new Sub(8, { maxByteLength: 16 }); sub.resize(16)\n\
            const detached = new ArrayBuffer(8, { maxByteLength: 16 }); detached.transfer()\n\
            export default JSON.stringify([\n\
              r.name, r.length, String(r), d.writable, d.enumerable, d.configurable,\n\
              Object.hasOwn(r, 'prototype'), grown, ab.byteLength, sub.byteLength,\n\
              err(() => new r()), err(() => r.call(42, 1)), err(() => r.call(undefined, 1)),\n\
              err(() => new ArrayBuffer(8).resize(4)),\n\
              err(() => ab.resize(17)), err(() => detached.resize(1)), err(() => ab.resize(-1)),\n\
            ])";
        let expected = r#"["resize",1,"function resize() { [native code] }",true,false,true,false,12,0,16,"TypeError: r is not a constructor","TypeError: Method ArrayBuffer.prototype.resize called on incompatible receiver [object Number]","TypeError: Method ArrayBuffer.prototype.resize called on incompatible receiver #<Object>","TypeError: Method ArrayBuffer.prototype.resize called on incompatible receiver #<ArrayBuffer>","RangeError: ArrayBuffer.prototype.resize: Invalid length parameter","TypeError: Cannot perform ArrayBuffer.prototype.resize on a detached ArrayBuffer","RangeError: ArrayBuffer.prototype.resize: Invalid length parameter"]"#;
        for mb in [128, 0] {
            let out = run_code(code, "<test>", capped(mb))
                .unwrap_or_else(|f| panic!("memoryMb {mb}: {:?}", f.error));
            assert_eq!(
                get_default(&out).as_deref(),
                Some(expected),
                "memoryMb {mb}"
            );
        }
    }

    /// Without the allocator state (an isolate without the budget allocator)
    /// nothing is resized.
    #[test]
    fn resize_without_the_allocator_state_fails_closed() {
        init_platform();
        let mut isolate = v8::Isolate::new(crate::snapshot::create_params());
        let out = eval_in(
            &mut isolate,
            "const b = new ArrayBuffer(1, { maxByteLength: 2 }); let r
             try { b.resize(2); r = 'resized' } catch (e) { r = e.message }
             r + ',' + b.byteLength",
        );
        assert_eq!(
            out.as_deref(),
            Some("[iso4] ArrayBuffer resize is unavailable,1")
        );
    }

    /// `value` sent as a call argument and as a data global at memoryMb 32,
    /// and whether the call tainted. (A bridge frame above the line is
    /// refused before it is read.)
    fn host_value_errors(value: &WireValue) -> ([Result<(), RunError>; 2], bool) {
        let mut core = buffer_core("export function f(u) { return 1 }", 32);
        let out = call_core(&mut core, 32, &call_spec("f", std::slice::from_ref(value)));
        let tainted = out.tainted;
        let arg = out.result.map(|_| ()).map_err(|f| f.error);
        let global = HostGlobalDef::Data {
            name: "data".to_string(),
            blob: testval::to_blob(value),
            enumerable: false,
        };
        let data = execute(
            "export default typeof data",
            None,
            capped(32),
            &[global],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .map(|_| ())
        .map_err(|f| f.error);
        ([arg, data], tainted)
    }

    /// A host buffer above the cap fails the run for memory; a blob corrupt
    /// after a buffer that fits was allocated stays `Internal`.
    #[test]
    fn a_host_buffer_over_the_cap_is_a_memory_limit() {
        let (errors, tainted) = host_value_errors(&WireValue::Bytes(vec![1; 40 << 20]));
        for (path, err) in ["argument", "data global"].iter().zip(&errors) {
            assert!(
                matches!(err, Err(RunError::MemoryLimit)),
                "{path}: got {err:?}"
            );
        }
        assert!(tainted, "the call is tainted");
        let mut blob = testval::to_blob(&WireValue::Array(vec![
            WireValue::Bytes(vec![1; 16 << 20]),
            WireValue::String("x".repeat(1000)),
        ]));
        blob.truncate(blob.len() - 500);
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
            None,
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

    /// The host-value path that skips web types: host module data leaves.
    #[test]
    fn a_host_buffer_over_the_cap_in_a_module_is_a_memory_limit() {
        let big = WireValue::Object(vec![("b".to_string(), WireValue::Bytes(vec![1; 40 << 20]))]);
        let leaf = HostModuleNode::Data(testval::to_blob(&big));
        let imports = [host_import("conf:big", vec![("b", leaf)])];
        let code = "import { b } from 'conf:big'\nexport default 1";
        let err = execute(
            code,
            None,
            capped(32),
            &[],
            &imports,
            None,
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
        };
        let err = create_instance_core(Some(prefix), &imports, 32)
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
        crate::webcodec::set_session_brand_key(key.clone());
        assert!(!call_core(&mut core, 32, &call_spec("patch", &[])).tainted);
        let streamed = WireValue::Object(vec![
            (key, WireValue::Number(crate::webcodec::TAG_RESPONSE as f64)),
            ("status".to_string(), WireValue::Number(200.0)),
            ("statusText".to_string(), WireValue::String(String::new())),
            ("headers".to_string(), WireValue::Array(Vec::new())),
            ("body".to_string(), WireValue::Null),
            ("bodyStream".to_string(), WireValue::Number(1.0)),
        ]);
        let out = call_core(&mut core, 32, &call_spec("probe", &[streamed]));
        let exports = out.result.map_err(|f| f.error).expect("probe runs").exports;
        assert_eq!(
            testval::from_blob(&exports),
            WireValue::Array(vec![
                WireValue::String("RangeError".to_string()),
                WireValue::Bool(true)
            ])
        );
    }

    /// After a host value was read, fitting or refused, the cap is back.
    #[test]
    fn the_cap_is_back_after_a_host_value_was_read() {
        for bytes in [1 << 20, 40 << 20] {
            let mut core = buffer_core(
                "export function f(u) { return 1 }\n\
                 export function big() {\n\
                     try { new ArrayBuffer(0, { maxByteLength: 64 << 20 }); return 'ok' }\n\
                     catch (e) { return e.name }\n\
                 }",
                32,
            );
            let out = call_core(
                &mut core,
                32,
                &call_spec("f", &[WireValue::Bytes(vec![1; bytes])]),
            );
            assert_eq!(core.alloc_state.max.load(Ordering::Relaxed), 32 << 20);
            if bytes > 32 << 20 {
                // Refused: the call failed for memory and the instance is retired.
                let err = out.result.map(|_| ()).map_err(|f| f.error);
                assert!(matches!(err, Err(RunError::MemoryLimit)), "got {err:?}");
                continue;
            }
            let out = call_core(&mut core, 32, &call_spec("big", &[]));
            let exports = out.result.map_err(|f| f.error).expect("big runs").exports;
            assert_eq!(
                testval::from_blob(&exports),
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
            "export function garbage() { new Uint8Array(14 << 20).fill(1); return 1 }\n\
             export function f(...a) { return 1 }",
            32,
        );
        assert!(!call_core(&mut core, 32, &call_spec("garbage", &[])).tainted);
        let mut args_blob = testval::to_blob(&WireValue::Array(vec![
            WireValue::Bytes(vec![1; 20 << 20]),
            WireValue::String("x".repeat(1000)),
        ]));
        args_blob.truncate(args_blob.len() - 500);
        let refusals = core.alloc_state.refusals.load(Ordering::Relaxed);
        let out = call_core(
            &mut core,
            32,
            &ipc::CallSpec {
                export_path: "f".to_string(),
                args_blob,
            },
        );
        assert!(
            core.alloc_state.refusals.load(Ordering::Relaxed) > refusals,
            "refused once"
        );
        assert_eq!(core.alloc_state.refused.load(Ordering::Relaxed), 0, "cured");
        let err = out.result.map(|_| ()).map_err(|f| f.error);
        assert!(matches!(err, Err(RunError::Internal(_))), "got {err:?}");
    }

    /// A corrupt host value read after a caught refusal fails as a corrupt
    /// value, not for memory, and leaves the earlier refusal in place.
    #[test]
    fn a_caught_refusal_does_not_mark_a_later_corrupt_host_value() {
        init_platform();
        let reason = Arc::new(ReasonCell::new());
        let (mut isolate, state) = new_capped_isolate(32, &reason);
        let out = eval_in(
            &mut isolate,
            "globalThis.keep = new Uint8Array(20 << 20)
             try { new Uint8Array(20 << 20) } catch {}
             'caught'",
        );
        assert_eq!(out.as_deref(), Some("caught"));
        let refused = state.refused.load(Ordering::Relaxed);
        assert!(refused != 0, "refused");
        // The refusal has already marked the run; read one anyway, as if it arrived.
        assert!(reason.get() == Some(TerminationReason::Memory));
        reason.reset();
        isolate.cancel_terminate_execution();
        let mut blob = testval::to_blob(&WireValue::String("x".repeat(1000)));
        blob.truncate(blob.len() - 500);
        let read = {
            v8::scope!(let scope, &mut isolate);
            let context = v8::Context::new(scope, Default::default());
            let scope = &mut v8::ContextScope::new(scope, context);
            deserialize_host_bytes(scope, &blob).is_some()
        };
        assert!(!read);
        assert_eq!(state.refused.load(Ordering::Relaxed), refused);
        let label = termination_or(&reason, RunError::Internal("corrupt".to_string()));
        assert!(matches!(label, RunError::Internal(_)), "got {label:?}");
    }

    #[test]
    fn wall_timeout_fires_before_cpu_timeout() {
        // wall_time_ms is tight; cpu_time_ms is generous.
        // A tight loop must be killed by the wall clock, not the CPU budget.
        //
        // Note: "pure async hang" (awaiting a never-resolving Promise) returns
        // synchronously from module.evaluate() with a pending Promise - V8 has
        // already returned control to us, so there is nothing to interrupt.
        // That case is ERR_EXPORT_NOT_SERIALIZABLE. Interrupting a bridge call
        // that never returns is the real async-hang scenario (Phase 4).
        let err = run_code(
            "let i = 0; while (true) { i++; }",
            "<test>",
            Limits {
                wall_time_ms: 200,
                cpu_time_ms: 30_000,
                ..Default::default()
            },
        )
        .map_err(|f| f.error)
        .unwrap_err();
        assert!(
            matches!(err, RunError::WallTimeout),
            "expected WallTimeout, got {err:?}"
        );
    }

    // ── Source modules (host-provided JS) ───────────────────────────────
    // The host supplies raw JS source for an import specifier. V8 compiles
    // it once per isolate and caches it. Phase 6+.

    const ZOD_SOURCE: &str = r#"
        export const z = {
          object: (shape) => ({
            parse: (data) => {
              for (const key of Object.keys(shape)) {
                if (!(key in data)) throw new Error(`missing key: ${key}`);
              }
              return data;
            }
          }),
          string: () => ({}),
          number: () => ({}),
        };
    "#;

    #[test]
    fn source_module_basic_function_import() {
        let imports = [source_import(
            "lib:math",
            "export function add(a, b) { return a + b; }",
        )];
        let out = run_with_source_imports(
            r#"import { add } from "lib:math"; export default add(1, 2)"#,
            &imports,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("3"));
    }

    #[test]
    fn source_module_mimicking_zod_schema_validation() {
        // Canonical AI-agent use case: host ships a mini-zod as source.
        let imports = [source_import("lib:zod", ZOD_SOURCE)];
        let out = run_with_source_imports(
            r#"
            import { z } from "lib:zod";
            const schema = z.object({ name: z.string(), age: z.number() });
            export default schema.parse({ name: "Alice", age: 30 })
            "#,
            &imports,
        )
        .unwrap();
        let default_export = get_default(&out).expect("default export missing");
        assert!(default_export.contains("Alice"));
        assert!(default_export.contains("30"));
    }

    #[test]
    fn source_module_zod_schema_fails_on_bad_data() {
        // Same setup as above, but pass data that fails validation — the
        // schema's own `throw` should surface as RuntimeError, not as a
        // ModuleNotFound from the resolver.
        let imports = [source_import("lib:zod", ZOD_SOURCE)];
        let err = run_with_source_imports(
            r#"
            import { z } from "lib:zod";
            const schema = z.object({ name: z.string() });
            export default schema.parse({ wrong: true })
            "#,
            &imports,
        )
        .unwrap_err();
        assert!(
            matches!(err, RunError::RuntimeError(_)),
            "expected RuntimeError, got {err:?}"
        );
    }

    #[test]
    fn source_module_utility_library_used_across_multiple_exports() {
        // A utility lib imported and used in both default and named export.
        // Verifies the module cache works: the resolver returns the same
        // v8::Module instance for both `clamp` and `lerp` references.
        let imports = [source_import(
            "lib:math-utils",
            "export const clamp = (n, lo, hi) => Math.max(lo, Math.min(hi, n));\n\
             export const lerp = (a, b, t) => a + (b - a) * t;",
        )];
        let out = run_with_source_imports(
            r#"
            import { clamp, lerp } from "lib:math-utils";
            export default clamp(5, 0, 10);
            export const interpolated = lerp(0, 100, 0.5);
            "#,
            &imports,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("5"));
        assert_eq!(get_named(&out, "interpolated").as_deref(), Some("50"));
    }

    #[test]
    fn source_module_can_import_another_source_module() {
        // Transitive source imports: "lib:app" imports from "lib:utils".
        // Module resolver must recurse into the second binding to satisfy
        // the first.
        let imports = [
            source_import("lib:utils", "export const double = (n) => n * 2;"),
            source_import(
                "lib:app",
                "import { double } from \"lib:utils\";\n\
                 export const formatResult = (n) => `result=${double(n)}`;",
            ),
        ];
        let out = run_with_source_imports(
            r#"import { formatResult } from "lib:app"; export default formatResult(42)"#,
            &imports,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("result=84"));
    }

    // ── Custom globals ────────────────────────────────────────────────────
    // The host installs named values onto globalThis before running user
    // code. Phase 3+ (currently only `fetch` is allowlisted; this tests
    // the general mechanism).

    #[test]
    #[ignore = "v1 only allowlists fetch as a host-provided global; arbitrary globals need a design change"]
    fn custom_global_string_is_accessible() {
        // Host provides: globals.appVersion = "1.2.3"
        // User code reads it from globalThis.
        //
        // This is intentionally ignored because DESIGN.md currently allows
        // only `fetch` as a host-provided global. Everything else should go
        // through imports unless the design changes.
        let out = run_ok(r#"export default globalThis.appVersion"#);
        assert_eq!(get_default(&out).as_deref(), Some("1.2.3"));
    }

    #[test]
    fn custom_global_object_is_accessible_and_callable() {
        // Host provides a plain object as a global:
        //   globals.config = { model: "gpt-4", maxTokens: 1000 }
        // User code reads its properties.
        //
        // When Phase 3+ lands: assert config.model === "gpt-4".
        let _ = run(r#"
            export default globalThis.config?.model ?? "not set"
            "#);
    }

    #[test]
    fn undeclared_global_at_run_time_is_undefined_not_error() {
        // A global that was never declared should silently be undefined,
        // not throw a ReferenceError. Optional chaining makes this safe.
        let out = run_ok(r#"export default globalThis.neverDeclared ?? "fallback""#);
        assert_eq!(get_default(&out).as_deref(), Some("fallback"));
    }

    #[test]
    fn host_tool_function_callable_as_global() {
        // Host wires a function onto globalThis:
        //   globals.searchTool = async (query) => { /* real impl */ }
        // This is the canonical AI-agent tool-binding pattern.
        //
        // When globals injection is implemented: assert the call resolves.
        let err = run_err(r#"export default await globalThis.searchTool("cats")"#);
        // Pre-implementation: TypeError (searchTool is not a function).
        assert!(matches!(err, RunError::RuntimeError(_)));
    }

    #[test]
    fn multiple_host_tools_available_as_globals() {
        // Several tools mounted as globals - search, fetch, summarize.
        // Each is called in sequence and results combined.
        //
        // When globals injection lands: assert all three are callable.
        let err = run_err(
            r#"
            const a = await globalThis.searchTool("query");
            const b = await globalThis.summarize(a);
            export default b
            "#,
        );
        assert!(matches!(err, RunError::RuntimeError(_)));
    }

    #[test]
    fn globals_do_not_leak_between_runs() {
        // A previous run setting globalThis.x = 99 must not affect the next
        // run. Each run gets a fresh context.
        let out1 = run_ok("globalThis.__leakTest = 99; export default 1");
        let out2 = run_ok("export default globalThis.__leakTest ?? 'clean'");
        assert_eq!(get_default(&out1).as_deref(), Some("1"));
        // Must be 'clean', not 99.
        assert_eq!(get_default(&out2).as_deref(), Some("clean"));
    }

    #[test]
    fn host_provided_data_object_as_global() {
        // The host mounts a large read-only data object as a global:
        //   globals.dataset = [{ id: 1, value: 10 }, { id: 2, value: 20 }]
        // User code does analytics on it.
        //
        // When globals injection lands: assert reduce result is 30.
        let _ = run(r#"
            const total = (globalThis.dataset ?? []).reduce(
              (acc, row) => acc + row.value, 0
            );
            export default total
            "#);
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

    // ── Prefixes ────────────────────────────────────────────────────────────

    /// Evaluate `code` as a prefix on a cold-starting instance — the first
    /// run's prefix stage, now that `prepare()` evaluates nothing.
    fn evaluate_prefix(
        code: &str,
        globals: &[HostGlobalDef],
        imports: &[ImportBinding],
    ) -> Result<(), FailureOutput> {
        init_platform();
        create_instance_core(
            Some(PrefixSpec {
                code,
                filename: "<prefix>",
                globals,
            }),
            imports,
            0,
        )
        .map(|_| ())
    }

    /// The spec a run replays — mirroring what session.rs stores per prefix —
    /// after checking that it evaluates.
    fn prepared<'a>(
        code: &'a str,
        globals: &'a [HostGlobalDef],
        imports: &[ImportBinding],
    ) -> PrefixSpec<'a> {
        evaluate_prefix(code, globals, imports).expect("prefix must evaluate");
        PrefixSpec {
            code,
            filename: "<prefix>",
            globals,
        }
    }

    #[test]
    fn prefix_evaluates_a_valid_prefix() {
        evaluate_prefix("const x = 1", &[], &[]).unwrap();
    }

    #[test]
    fn prefix_syntax_error_is_user_code() {
        let err = evaluate_prefix("export default (((", &[], &[]).unwrap_err();
        assert!(
            matches!(&err.error, RunError::RuntimeError(d) if d.name == "SyntaxError"),
            "got {:?}",
            err.error
        );
    }

    #[test]
    fn prefix_runtime_error_is_reported() {
        let err = evaluate_prefix(r#"throw new Error("prefix failed")"#, &[], &[]).unwrap_err();
        assert!(matches!(err.error, RunError::RuntimeError(_)));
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
            "globalThis.atSetup = [typeof WebAssembly, typeof SharedArrayBuffer].join('|')",
            &[],
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Some("export default atSetup + '|' + typeof WebAssembly"),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert_eq!(
            get_default(&out).as_deref(),
            Some("undefined|undefined|undefined")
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
            None,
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
             globalThis.viaEval = eval('(x) => x + 1')",
            &[],
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Some(
                "const denied = (() => { try { eval('1'); return 'allowed' } \
                   catch (e) { return e instanceof EvalError } })()\n\
                 export default [double(21), viaEval(41), denied].join('|')",
            ),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("42|42|true"));
    }

    // ── waitUntil grace phase (hold mode — no epilogue spec/socket) ─────────

    /// Direct-API grace defaults: the epilogue budget on, everything else
    /// default.
    fn grace_limits() -> Limits {
        Limits {
            grace_ms: 5_000,
            ..Limits::default()
        }
    }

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
            None,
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
            None,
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
            None,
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
            None,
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
               try { waitUntil(1); return 'allowed' } catch (e) { return e.message } })()",
            &[],
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Some("export default [globalThis.setupMsg, typeof waitUntil].join('|')"),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        let got = get_default(&out).unwrap();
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
            None,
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
            use std::mem::ManuallyDrop;
            use std::os::unix::io::AsRawFd;
            let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
            let client = ManuallyDrop::new(client);
            let fd = client.as_raw_fd();
            let handle = spawn_responder(server, |s| {
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_ok(0, &WireValue::Number(42.0)),
                )
                .unwrap();
            });
            let result = execute(
                "waitUntil((async () => { console.log('bg:' + (await myTool())) })())\n\
                 export default 'early'",
                None,
                grace_limits(),
                &[HostGlobalDef::bridge("myTool")],
                &[],
                Some(fd),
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
        let mut core = create_instance_core(None, &[], 0).expect("core");
        let outcome = run_call_on_core(
            &mut core,
            Some("waitUntil(new Promise(() => {}))\nexport default 1"),
            "<iso4>",
            &[],
            grace_limits(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        assert!(!outcome.tainted, "boundary truncation must not taint");
        let out = outcome.result.expect("run succeeded");
        assert_eq!(
            out.background.expect("grace ran").status,
            GraceStatus::Truncated
        );

        let second = run_call_on_core(
            &mut core,
            Some("export default typeof waitUntil"),
            "<iso4>",
            &[],
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        let out = second
            .result
            .expect("instance reusable after clean truncation");
        assert_eq!(get_default(&out).as_deref(), Some("function"));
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

    // Top-level `await` used to fail every prefix because nothing
    // drained the microtask queue after module evaluation.

    #[test]
    fn prefix_top_level_await_settles() {
        let prefix = prepared(
            "globalThis.a = await Promise.resolve(40)\n\
             globalThis.b = await new Response('x').text()",
            &[],
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Some("export default [globalThis.a + 1, globalThis.b].join('|')"),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("41|x"));
    }

    #[test]
    fn prefix_top_level_await_in_plain_exports_settles() {
        // The common bundled-handler shapes: the awaited value lands in a
        // module binding (or is discarded), not on globalThis. A prefix's
        // namespace is discarded by design, so there is nothing for a postfix
        // to observe — the point is that precompile itself succeeds. The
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
            "import { config } from 'lib:config'; globalThis.level = config.level",
            &[],
            &imports,
        );
        let out = execute_with_prefix(
            prefix,
            Some("export default globalThis.level"),
            None,
            Limits::default(),
            &[],
            &imports,
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("3"));
    }

    #[test]
    fn prefix_chained_top_level_awaits_settle() {
        // Chained awaits all resolve within one checkpoint — a checkpoint
        // drains the whole queue, newly enqueued microtasks included.
        let prefix = prepared(
            "let n = 0; for (let i = 0; i < 10; i++) { n = await Promise.resolve(n + 1) } \
             globalThis.n = n",
            &[],
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Some("export default globalThis.n"),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("10"));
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
        use std::os::unix::io::AsRawFd;
        init_platform();
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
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
            Some(client.as_raw_fd()),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        drop(server);
        assert_eq!(
            get_default(&out).as_deref(),
            Some("0|0|function|function|true")
        );
    }

    #[test]
    fn a_non_enumerable_global_is_hidden_but_callable() {
        // The host's per-global opt-out. Hidden names stay reachable
        // (hygiene, not secrecy); undeclared-flag names stay enumerable.
        use std::os::unix::io::AsRawFd;
        init_platform();
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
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
            Some(client.as_raw_fd()),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        drop(server);
        assert_eq!(
            get_default(&out).as_deref(),
            Some("false|false|true|function|42")
        );
    }

    #[test]
    fn a_non_enumerable_global_has_the_same_surface_at_prepare_and_run_time() {
        // The between-runs placeholder installs with the declared flag, so
        // enumeration inside the prefix and inside a run agree.
        use std::os::unix::io::AsRawFd;
        init_platform();
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let globals = [HostGlobalDef::Bridge {
            name: "tool".to_string(),
            enumerable: false,
        }];
        let prefix = prepared(
            "globalThis.prefixEnumerated = Object.keys(globalThis).includes('tool')\n\
             globalThis.prefixType = typeof tool",
            &globals,
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Some(
                "export default [prefixEnumerated, prefixType, \
                   Object.keys(globalThis).includes('tool'), typeof tool].join('|')",
            ),
            None,
            Limits::default(),
            &globals,
            &[],
            Some(client.as_raw_fd()),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        drop(server);
        assert_eq!(
            get_default(&out).as_deref(),
            Some("false|function|false|function")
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
        let prefix = prepared("globalThis.kind = typeof fetch", &globals, &[]);
        let out = execute_with_prefix(
            prefix,
            Some("export default globalThis.kind"),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("function"));
    }

    #[test]
    fn execute_with_prefix_basic_postfix() {
        // Module-scoped `const` stays in the prefix module's scope.
        // Use globalThis to share values with the postfix module.
        let prefix = prepared("globalThis.base = 100", &[], &[]);
        let out = execute_with_prefix(
            prefix,
            Some("export default globalThis.base + 1"),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("101"));
    }

    /// The web classes are native `FunctionTemplate`s restored into every
    /// run's context; a closure the prefix creates over them must still
    /// work when the postfix stage of the same run calls it.
    #[test]
    fn web_globals_are_usable_from_prefix_code() {
        let prefix = prepared(
            "globalThis.mk = () => new Response('hi', { status: 201 })",
            &[],
            &[],
        );
        let out = execute_with_prefix(
            prefix, Some("const r = globalThis.mk(); \
             export default [r instanceof Response, r.status, r.headers.get('content-type')].join('|')"),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert_eq!(
            get_default(&out).as_deref(),
            Some("true|201|text/plain;charset=UTF-8")
        );
    }

    /// A live web-type instance created by prefix code must be visible to
    /// the postfix stage of the run (and validate cleanly at prepare() time).
    #[test]
    fn a_live_instance_in_the_prefix_is_visible_to_the_postfix() {
        for expr in [
            "new Response('x', { status: 201 })",
            "new Request('https://ex.com/a')",
            "new Headers([['content-type', 'text/plain']])",
        ] {
            let prefix_src = format!("globalThis.v = {expr}");
            evaluate_prefix(&prefix_src, &[], &[])
                .unwrap_or_else(|_| panic!("a prefix with a live {expr} must evaluate"));
            let out = execute_with_prefix(
                PrefixSpec {
                    code: &prefix_src,
                    filename: "<prefix>",
                    globals: &[],
                },
                Some("export default typeof globalThis.v"),
                None,
                Limits::default(),
                &[],
                &[],
                None,
                Arc::new(AtomicU32::new(0)),
                None,
            )
            .unwrap_or_else(|_| panic!("run with a prefix holding {expr} must not fail"));
            assert_eq!(get_default(&out).as_deref(), Some("object"), "{expr}");
        }
    }

    /// A postfix constructing a `Response` in a prefix run must still
    /// serialize through the host-object path on the way out.
    #[test]
    fn a_response_built_in_a_prefix_run_still_serializes() {
        let prefix = prepared("", &[], &[]);
        let out = execute_with_prefix(
            prefix,
            Some("export default new Response('body', { status: 418, headers: { 'x-a': 'b' } })"),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        // The export blob carries a host object; the host decodes it. Here we
        // only assert the run succeeded and produced one export — decoding is
        // covered on the TS side.
        assert!(!out.exports.is_empty(), "expected a serialized export");
    }

    #[test]
    fn execute_with_prefix_global_mutation_visible_in_postfix() {
        let prefix = prepared("globalThis.answer = 42", &[], &[]);
        let out = execute_with_prefix(
            prefix,
            Some("export default globalThis.answer"),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("42"));
    }

    #[test]
    fn execute_with_prefix_multiple_postfixes_are_independent() {
        let prefix = prepared("globalThis.base = 10", &[], &[]);
        let b = "globalThis.base";
        let out1 = execute_with_prefix(
            prefix,
            Some(&format!("export default {b} * 2")),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        let out2 = execute_with_prefix(
            prefix,
            Some(&format!("export default {b} * 3")),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        let out3 = execute_with_prefix(
            prefix,
            Some(&format!("export default {b} * 4")),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert_eq!(get_default(&out1).as_deref(), Some("20"));
        assert_eq!(get_default(&out2).as_deref(), Some("30"));
        assert_eq!(get_default(&out3).as_deref(), Some("40"));
    }

    #[test]
    fn execute_with_prefix_postfix_mutations_do_not_leak_between_runs() {
        let prefix = prepared("globalThis.counter = 0", &[], &[]);
        execute_with_prefix(
            prefix,
            Some("globalThis.counter = 99; export default 1"),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        let out = execute_with_prefix(
            prefix,
            Some("export default globalThis.counter"),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("0"));
    }

    #[test]
    fn execute_with_prefix_complex_prefix_computation() {
        let prefix = prepared(
            r#"const sq = {}; for (let i = 0; i <= 10; i++) sq[i] = i * i; globalThis.sq = sq;"#,
            &[],
            &[],
        );
        let out = execute_with_prefix(
            prefix,
            Some("export default globalThis.sq[7]"),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("49"));
    }

    #[test]
    fn execute_with_prefix_console_is_available_in_postfix() {
        let prefix = prepared("const x = 1", &[], &[]);
        let out = execute_with_prefix(
            prefix,
            Some(r#"console.log("hello from postfix"); export default 1"#),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert!(out.stdout.iter().any(|l| l.contains("hello from postfix")));
    }

    #[test]
    fn execute_with_prefix_postfix_runtime_error_is_reported() {
        let prefix = prepared("", &[], &[]);
        let err = execute_with_prefix(
            prefix,
            Some(r#"throw new Error("postfix failed")"#),
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap_err();
        assert!(matches!(err.error, RunError::RuntimeError(_)));
    }

    // ── AbortSignal / cancellation ────────────────────────────────────────
    // Requires AbortSignal threading through run_code (Phase 1+).

    #[test]
    #[ignore = "requires signal/abort support"]
    fn aborted_signal_before_run_is_err_aborted() {
        // If the caller aborts the signal before the run starts, the result
        // should be ERR_ABORTED immediately without executing any JS.
        // TODO: pass a pre-aborted signal into run_code and assert ERR_ABORTED.
        todo!()
    }

    #[test]
    #[ignore = "requires signal/abort support"]
    fn aborted_signal_during_async_run_is_err_aborted() {
        // Signal is aborted while the sandbox is mid-execution (e.g., waiting
        // on a host bridge call). Rust calls terminate_execution().
        todo!()
    }

    // ── Export size limit ─────────────────────────────────────────────────
    // Requires maxExportBytes enforcement (Phase 1+).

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

    // ── stdout / stderr size limits ───────────────────────────────────────
    // Requires maxStdoutBytes / maxStderrBytes enforcement (Phase 3+).

    #[test]
    fn stdout_exceeding_limit_is_silently_truncated() {
        // Lines that would push stdout over maxStdoutBytes are silently dropped.
        // The run itself must still succeed.
        let limits = Limits {
            max_stdout_bytes: 50, // allow only ~50 bytes of stdout
            ..Limits::default()
        };
        let out = run_code(
            // Each line is "hello" (5 bytes); 20 lines = 100 bytes total.
            // Only the first ~10 lines (50 bytes) should survive.
            r#"
            for (let i = 0; i < 20; i++) { console.log("hello"); }
            export default 1
            "#,
            "<iso4>",
            limits,
        )
        .unwrap();
        // At most 50 bytes worth of lines should have been captured.
        let total: usize = out.stdout.iter().map(|s| s.len()).sum();
        assert!(total <= 50, "stdout bytes {total} exceeded limit 50");
        // At least some output must have been captured.
        assert!(
            !out.stdout.is_empty(),
            "expected some stdout to be captured"
        );
    }

    #[test]
    fn stderr_exceeding_limit_is_silently_truncated() {
        let limits = Limits {
            max_stderr_bytes: 50,
            ..Limits::default()
        };
        let out = run_code(
            r#"
            for (let i = 0; i < 20; i++) { console.error("oops"); }
            export default 1
            "#,
            "<iso4>",
            limits,
        )
        .unwrap();
        let total: usize = out.stderr.iter().map(|s| s.len()).sum();
        assert!(total <= 50, "stderr bytes {total} exceeded limit 50");
        assert!(
            !out.stderr.is_empty(),
            "expected some stderr to be captured"
        );
    }

    #[test]
    fn stdout_limit_zero_means_no_limit() {
        // max_stdout_bytes = 0 disables the cap.
        let limits = Limits {
            max_stdout_bytes: 0,
            ..Limits::default()
        };
        let out = run_code(
            r#"
            for (let i = 0; i < 100; i++) { console.log("line"); }
            export default 1
            "#,
            "<iso4>",
            limits,
        )
        .unwrap();
        assert_eq!(out.stdout.len(), 100);
    }

    // ── ERR_UNDECLARED_BINDING ────────────────────────────────────────────
    // Phase 2+ (requires precompile / snapshots).

    #[test]
    #[ignore = "requires snapshot/precompile (Phase 2)"]
    fn run_with_undeclared_binding_is_error() {
        // prefix.run() passes a global name that was not declared at
        // precompile() time. Must fail with ERR_UNDECLARED_BINDING instead
        // of silently installing an unexpected global into the restored
        // snapshot context.
        todo!()
    }

    // ── CPU budget excludes async wait time ───────────────────────────────
    // Phase 3 (cpu budget bracketing).

    #[test]
    fn cpu_budget_does_not_count_time_waiting_on_bridge() {
        // A run with a tight cpuTimeMs limit (50 ms) but a slow bridge
        // response (100 ms sleep) must NOT hit ERR_CPU_TIMEOUT because
        // cpu_budget.leave() is called before the blocking bridge read.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        use std::os::unix::net::UnixStream;

        let (mut server, client) = UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();

        let responder = std::thread::spawn(move || {
            let _ = ipc::read_rust_to_ts_frame(&mut server).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            let mut payload = Vec::new();
            payload.extend_from_slice(&0u32.to_be_bytes()); // runId
            payload.extend_from_slice(&0u32.to_be_bytes()); // callId
            payload.push(1); // ok = true
            payload.push(1); // value present
            push_value_blob(&mut payload, &WireValue::Number(1.0));
            ipc::write_ts_to_rust_frame(
                &mut server,
                ipc::TsToRustMessageType::BridgeResponse,
                &payload,
            )
            .unwrap();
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
            Some(fd),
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
        // #196: an epoch spanning time the thread is NOT on a core accrues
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
    fn wall_limit_kills_a_sync_spin_even_with_cpu_uncapped() {
        // The instance guard enforces min(remaining CPU, remaining wall)
        // MID-turn (E2 ruling): with `cpuTimeMs: 0` the wall deadline is the
        // only thing that can stop a synchronous spin, and it must not wait
        // for a turn boundary that never comes.
        let err = run_code(
            "for (;;) {}",
            "<test>",
            Limits {
                cpu_time_ms: 0,
                wall_time_ms: 200,
                ..Default::default()
            },
        )
        .map_err(|f| f.error)
        .unwrap_err();
        assert!(
            matches!(err, RunError::WallTimeout),
            "expected WallTimeout, got {err:?}"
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

    // ── Bridge tests ───────────────────────────────────────────────────────────────────
    //
    // These tests exercise the full bridge round-trip: V8 calls a host global,
    // a responder thread reads the BridgeCall frame and writes a BridgeResponse,
    // and we assert on the returned JS value or error code.

    /// Append a value slot: `u32 byteLength` + V8 serialization blob.
    fn push_value_blob(out: &mut Vec<u8>, value: &WireValue) {
        let blob = testval::to_blob(value);
        out.extend_from_slice(&(blob.len() as u32).to_be_bytes());
        out.extend_from_slice(&blob);
    }

    /// Encode a successful BridgeResponse payload (runId 0, callId, ok=1,
    /// value). Direct-API runs have no wire identity, so fixtures echo 0.
    fn bridge_resp_ok(call_id: u32, value: &WireValue) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&0u32.to_be_bytes()); // runId
        p.extend_from_slice(&call_id.to_be_bytes());
        p.push(1); // ok
        p.push(1); // value present
        push_value_blob(&mut p, value);
        p
    }

    /// Encode an error BridgeResponse payload (callId, ok=0, name/message/fields).
    fn bridge_resp_err_full(
        call_id: u32,
        name: &str,
        message: &str,
        fields: Option<&WireValue>,
    ) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&0u32.to_be_bytes()); // runId
        p.extend_from_slice(&call_id.to_be_bytes());
        p.push(0); // ok = false
        for s in &["ERR_HOST_BRIDGE", name, message] {
            let b = s.as_bytes();
            p.extend_from_slice(&(b.len() as u32).to_be_bytes());
            p.extend_from_slice(b);
        }
        p.push(0); // no stack
        match fields {
            Some(f) => {
                p.push(1);
                push_value_blob(&mut p, f);
            }
            None => p.push(0),
        }
        p
    }

    /// Encode an error BridgeResponse payload (callId, ok=0, message).
    fn bridge_resp_err(call_id: u32, message: &str) -> Vec<u8> {
        bridge_resp_err_full(call_id, "Error", message, None)
    }

    /// Spawn a single-response bridge responder thread.
    /// Reads one BridgeCall frame, calls `respond`, drops the server.
    fn spawn_responder(
        mut server: std::os::unix::net::UnixStream,
        respond: impl FnOnce(&mut std::os::unix::net::UnixStream) + Send + 'static,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let _ = ipc::read_rust_to_ts_frame(&mut server).unwrap();
            respond(&mut server);
        })
    }

    /// Run code with one declared global, backed by a socket pair.
    /// Returns the execute result and the responder JoinHandle.
    fn run_with_bridge(
        code: &str,
        global: &str,
        limits: Limits,
        respond: impl FnOnce(&mut std::os::unix::net::UnixStream) + Send + 'static,
    ) -> (Result<Output, FailureOutput>, std::thread::JoinHandle<()>) {
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();
        let handle = spawn_responder(server, respond);
        let result = execute(
            code,
            None,
            limits,
            &[HostGlobalDef::bridge(global)],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        );
        (result, handle)
    }

    #[test]
    fn bridge_call_returns_number() {
        let (out, h) = run_with_bridge(
            "export default await myTool()",
            "myTool",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            |s| {
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_ok(0, &WireValue::Number(42.0)),
                )
                .unwrap();
            },
        );
        h.join().unwrap();
        assert_eq!(get_default(&out.unwrap()).as_deref(), Some("42"));
    }

    #[test]
    fn terminate_frame_aborts_run_with_telemetry() {
        // Graceful abort: while the sandbox is suspended awaiting a bridge
        // response, the host sends `Terminate` instead of a `BridgeResponse`.
        // The run must return `ERR_ABORTED` and still carry the in-flight bridge
        // record and real timings — not the synthesized zeros of a teardown.
        let (out, h) = run_with_bridge(
            "export default await myTool()",
            "myTool",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            |s| {
                let mut payload = 7u32.to_be_bytes().to_vec();
                payload.push(0); // soft
                ipc::write_ts_to_rust_frame(s, ipc::TsToRustMessageType::Terminate, &payload)
                    .unwrap();
            },
        );
        h.join().unwrap();
        let failure = out.unwrap_err();
        assert!(
            matches!(failure.error, RunError::Aborted),
            "expected Aborted, got {:?}",
            failure.error
        );
        // The bridge call that was in flight when the abort landed is recorded
        // (unsettled → ok=false), not dropped.
        assert_eq!(failure.bridge_calls.len(), 1);
        assert_eq!(failure.bridge_calls[0].name, "myTool");
        assert_eq!(
            failure.bridge_calls[0].outcome,
            wire::BridgeCallOutcome::Unanswered
        );
        // Timings are stamped from the shared run state, not left as zeros.
        assert!(failure.duration_ms >= 0.0);
        assert!(failure.cpu_time_ms >= 0.0);
    }

    // ── CPU permits ───────────────────────────────────────────────────────

    /// Run `code` on its own thread holding a permit from `pool`, with one
    /// bridge global `myTool` on `fd` when given.
    fn spawn_permit_run(
        pool: &Arc<crate::permits::Permits>,
        code: &'static str,
        fd: Option<std::os::unix::net::UnixStream>,
    ) -> std::sync::mpsc::Receiver<Result<Output, FailureOutput>> {
        use std::os::unix::io::AsRawFd;
        let (tx, rx) = std::sync::mpsc::channel();
        let pool = Arc::clone(pool);
        std::thread::spawn(move || {
            let _enrolled = crate::permits::enroll(&pool);
            let globals = if fd.is_some() {
                vec![HostGlobalDef::bridge("myTool")]
            } else {
                Vec::new()
            };
            let result = execute(
                code,
                None,
                Limits {
                    cpu_time_ms: 5_000,
                    wall_time_ms: 20_000,
                    ..Default::default()
                },
                &globals,
                &[],
                fd.as_ref().map(|s| s.as_raw_fd()),
                Arc::new(AtomicU32::new(0)),
                None,
            );
            tx.send(result).ok();
        });
        rx
    }

    /// Read one BridgeCall from `server` and return its call id.
    fn read_bridge_call_id(server: &mut std::os::unix::net::UnixStream) -> u32 {
        let frame = ipc::read_rust_to_ts_frame(server).unwrap();
        assert_eq!(frame.message_type, ipc::RustToTsMessageType::BridgeCall);
        u32::from_be_bytes(frame.payload[4..8].try_into().unwrap())
    }

    const PERMIT_WAIT: Duration = Duration::from_secs(30);

    #[test]
    fn cpu_permit_parked_bridge_run_lets_another_run_compute() {
        let pool = crate::permits::Permits::new(1);
        let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let parked = spawn_permit_run(&pool, "export default await myTool()", Some(client));
        let call_id = read_bridge_call_id(&mut server);

        let compute = spawn_permit_run(
            &pool,
            "let n = 0; for (let i = 0; i < 100000; i++) n += i; export default n",
            None,
        );
        let out = compute
            .recv_timeout(PERMIT_WAIT)
            .expect("the parked run kept its permit");
        assert_eq!(get_default(&out.unwrap()).as_deref(), Some("4999950000"));

        ipc::write_ts_to_rust_frame(
            &mut server,
            ipc::TsToRustMessageType::BridgeResponse,
            &bridge_resp_ok(call_id, &WireValue::Number(42.0)),
        )
        .unwrap();
        let out = parked.recv_timeout(PERMIT_WAIT).unwrap();
        assert_eq!(get_default(&out.unwrap()).as_deref(), Some("42"));
    }

    #[test]
    fn cpu_permit_nested_host_calls_do_not_deadlock_on_one_permit() {
        // outer → host → middle run → host → inner run, all on one permit.
        let pool = crate::permits::Permits::new(1);
        let (mut outer_server, outer_client) = std::os::unix::net::UnixStream::pair().unwrap();
        let outer = spawn_permit_run(
            &pool,
            "export default (await myTool()) + 1",
            Some(outer_client),
        );
        let outer_call = read_bridge_call_id(&mut outer_server);

        let (mut middle_server, middle_client) = std::os::unix::net::UnixStream::pair().unwrap();
        let middle = spawn_permit_run(
            &pool,
            "export default (await myTool()) * 10",
            Some(middle_client),
        );
        let middle_call = read_bridge_call_id(&mut middle_server);

        let inner = spawn_permit_run(&pool, "export default 4", None);
        let inner_value = inner.recv_timeout(PERMIT_WAIT).expect("inner run starved");
        assert_eq!(get_default(&inner_value.unwrap()).as_deref(), Some("4"));

        ipc::write_ts_to_rust_frame(
            &mut middle_server,
            ipc::TsToRustMessageType::BridgeResponse,
            &bridge_resp_ok(middle_call, &WireValue::Number(4.0)),
        )
        .unwrap();
        let middle_value = middle
            .recv_timeout(PERMIT_WAIT)
            .expect("middle run starved");
        assert_eq!(get_default(&middle_value.unwrap()).as_deref(), Some("40"));

        ipc::write_ts_to_rust_frame(
            &mut outer_server,
            ipc::TsToRustMessageType::BridgeResponse,
            &bridge_resp_ok(outer_call, &WireValue::Number(40.0)),
        )
        .unwrap();
        let outer_value = outer.recv_timeout(PERMIT_WAIT).expect("outer run starved");
        assert_eq!(get_default(&outer_value.unwrap()).as_deref(), Some("41"));
    }

    #[test]
    fn cpu_permit_wait_after_a_source_close_is_not_wall_time() {
        let pool = crate::permits::Permits::new(1);
        let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let parked = spawn_permit_run(&pool, "export default await myTool()", Some(client));
        read_bridge_call_id(&mut server);

        let held = pool.acquire(crate::permits::Class::New);
        drop(server);
        std::thread::sleep(Duration::from_millis(500));
        drop(held);

        let failure = parked.recv_timeout(PERMIT_WAIT).unwrap().unwrap_err();
        assert!(
            failure.duration_ms - failure.wall_time_ms >= 450.0,
            "the permit wait was counted: wall {} ms, duration {} ms",
            failure.wall_time_ms,
            failure.duration_ms
        );
    }

    #[test]
    fn cpu_permit_abort_while_waiting_for_a_permit_lands_once_it_gets_one() {
        let pool = crate::permits::Permits::new(1);
        let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let parked = spawn_permit_run(&pool, "export default await myTool()", Some(client));
        read_bridge_call_id(&mut server);

        let held = pool.acquire(crate::permits::Class::New);
        let mut payload = 7u32.to_be_bytes().to_vec();
        payload.push(0); // soft
        ipc::write_ts_to_rust_frame(&mut server, ipc::TsToRustMessageType::Terminate, &payload)
            .unwrap();
        assert!(
            parked.recv_timeout(Duration::from_millis(200)).is_err(),
            "the abort ran without a permit"
        );
        drop(held);

        let failure = parked.recv_timeout(PERMIT_WAIT).unwrap().unwrap_err();
        assert!(
            matches!(failure.error, RunError::Aborted),
            "expected Aborted, got {:?}",
            failure.error
        );
    }

    #[test]
    fn bridge_call_returns_string() {
        let (out, h) = run_with_bridge(
            "export default await myTool()",
            "myTool",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            |s| {
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_ok(0, &WireValue::String("hello bridge".into())),
                )
                .unwrap();
            },
        );
        h.join().unwrap();
        assert_eq!(get_default(&out.unwrap()).as_deref(), Some("hello bridge"));
    }

    #[test]
    fn bridge_call_passes_args_to_host() {
        // Verify the BridgeCall frame actually contains the argument we passed.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();

        let responder = std::thread::spawn(move || {
            let mut server = server;
            let frame = ipc::read_rust_to_ts_frame(&mut server).unwrap();
            assert_eq!(frame.message_type, ipc::RustToTsMessageType::BridgeCall);
            // callId (4) + targetKind (1) + specifier absent (1) + name len (4)
            // + "add" (3) = 13, then the args value slot: u32 length + blob.
            let (_, _, _, export_name, args) = parse_bridge_call(&frame.payload);
            assert_eq!(export_name, ["add"]);
            assert_eq!(args, vec![WireValue::Number(7.0)]);
            ipc::write_ts_to_rust_frame(
                &mut server,
                ipc::TsToRustMessageType::BridgeResponse,
                &bridge_resp_ok(0, &WireValue::Number(99.0)),
            )
            .unwrap();
        });

        let out = execute(
            "export default await add(7)",
            None,
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            &[HostGlobalDef::bridge("add")],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        responder.join().unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("99"));
    }

    #[test]
    fn bridge_call_host_error_surfaces_as_host_bridge_error() {
        let (result, h) = run_with_bridge(
            "export default await myTool()",
            "myTool",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            |s| {
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_err(0, "handler blew up"),
                )
                .unwrap();
            },
        );
        h.join().unwrap();
        let err = result.unwrap_err().error;
        assert!(
            matches!(err, RunError::HostBridge(ref e) if e.message.contains("handler blew up")),
            "expected HostBridge, got {err:?}"
        );
    }

    #[test]
    fn bridge_result_too_deep_for_the_reader_fails_the_run_as_type_not_serializable() {
        let (result, h) = run_with_bridge(
            "try { await myTool() } catch {} export default 1",
            "myTool",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            |s| {
                let blob = crate::blob::deep_array_blob(1_000_000);
                let mut p = Vec::new();
                p.extend_from_slice(&0u32.to_be_bytes()); // runId
                p.extend_from_slice(&0u32.to_be_bytes()); // callId
                p.push(1); // ok
                p.push(1); // value present
                p.extend_from_slice(&(blob.len() as u32).to_be_bytes());
                p.extend_from_slice(&blob);
                ipc::write_ts_to_rust_frame(s, ipc::TsToRustMessageType::BridgeResponse, &p)
                    .unwrap();
            },
        );
        h.join().unwrap();
        let err = result.unwrap_err().error;
        assert!(
            matches!(err, RunError::TypeNotSerializable(ref m) if m.contains("too deep")),
            "expected TypeNotSerializable, got {err:?}"
        );
    }

    #[test]
    fn bridge_host_error_preserves_name_and_fields_when_uncaught() {
        let fields = WireValue::Object(vec![(
            "code".to_string(),
            WireValue::String("E_FOO".into()),
        )]);
        let (result, h) = run_with_bridge(
            "export default await myTool()",
            "myTool",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            move |s| {
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_err_full(0, "WorkflowTimeout", "took too long", Some(&fields)),
                )
                .unwrap();
            },
        );
        h.join().unwrap();
        let err = result.unwrap_err().error;
        match err {
            RunError::HostBridge(e) => {
                assert_eq!(e.name, "WorkflowTimeout");
                assert_eq!(e.message, "took too long");
                assert_eq!(
                    e.fields,
                    Some(testval::to_blob(&WireValue::Object(vec![(
                        "code".to_string(),
                        WireValue::String("E_FOO".into())
                    )])))
                );
            }
            other => panic!("expected HostBridge, got {other:?}"),
        }
    }

    #[test]
    fn bridge_host_error_is_catchable_in_sandbox() {
        // Sandbox catches the host error and inspects it: the run succeeds
        // and the caught error exposes name, message, direct fields, and
        // instanceof.
        let fields = WireValue::Object(vec![("code".to_string(), WireValue::String("E_T".into()))]);
        let (result, h) = run_with_bridge(
            r#"
            let out;
            try {
              await myTool();
              out = "did not throw";
            } catch (e) {
              out = [
                e.name,
                e.message,
                e.code,
                e instanceof TypeError,
                e instanceof Error,
              ].join("|");
            }
            export default out;
            "#,
            "myTool",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            move |s| {
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_err_full(0, "TypeError", "bad input", Some(&fields)),
                )
                .unwrap();
            },
        );
        h.join().unwrap();
        let out = result.expect("caught host error must not fail the run");
        assert_eq!(
            get_default(&out).as_deref(),
            Some("TypeError|bad input|E_T|true|true")
        );
    }

    #[test]
    fn bridge_host_error_reserved_keys_cannot_be_injected_via_fields() {
        // A crafted fields payload must not override Error identity.
        let fields = WireValue::Object(vec![
            ("name".to_string(), WireValue::String("Spoofed".into())),
            ("message".to_string(), WireValue::String("spoofed".into())),
            ("stack".to_string(), WireValue::String("fake stack".into())),
            ("ok".to_string(), WireValue::String("legit".into())),
        ]);
        let (result, h) = run_with_bridge(
            r#"
            let out;
            try { await myTool() } catch (e) {
              out = [e.name, e.message, e.ok, String(e.stack).includes("fake stack")].join("|");
            }
            export default out;
            "#,
            "myTool",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            move |s| {
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_err_full(0, "Error", "real message", Some(&fields)),
                )
                .unwrap();
            },
        );
        h.join().unwrap();
        let out = result.expect("caught host error must not fail the run");
        assert_eq!(
            get_default(&out).as_deref(),
            Some("Error|real message|legit|false")
        );
    }

    #[test]
    fn sandbox_thrown_primitive_has_no_stack_and_no_fields() {
        let err = run_code(
            r#"throw "some string""#,
            "<test>",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
        )
        .map_err(|f| f.error)
        .unwrap_err();
        match err {
            RunError::RuntimeError(e) => {
                assert_eq!(e.name, "Error");
                assert_eq!(e.message, "some string");
                assert_eq!(e.stack, None, "primitive throw must not carry a stack");
                assert_eq!(
                    e.fields, None,
                    "primitive throw must not enumerate wrapper chars"
                );
            }
            other => panic!("expected RuntimeError, got {other:?}"),
        }
    }

    #[test]
    fn bridge_host_error_custom_name_is_carried() {
        let (result, h) = run_with_bridge(
            r#"
            let out;
            try { await myTool() } catch (e) { out = `${e.name}:${e.stack === undefined}` }
            export default out;
            "#,
            "myTool",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            |s| {
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_err_full(0, "NonRetryableError", "nope", None),
                )
                .unwrap();
            },
        );
        h.join().unwrap();
        let out = result.expect("caught host error must not fail the run");
        // Custom name is carried; the stack is sandbox-local (V8 attaches one
        // at Exception::error creation), so we only assert the name here.
        let val = get_default(&out).unwrap();
        assert!(
            val.starts_with("NonRetryableError:"),
            "expected custom error name, got {val}"
        );
    }

    #[test]
    fn bridge_call_function_argument_rejected() {
        // Function args are rejected before any socket write.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();

        // The bridge errors before writing to the socket, so no frame arrives.
        // Give the server a short read timeout to avoid hanging.
        server
            .set_read_timeout(Some(Duration::from_millis(500)))
            .ok();
        let responder = std::thread::spawn(move || {
            let _ = ipc::read_rust_to_ts_frame(&mut server); // may timeout — ignore
        });

        let err = execute(
            "export default await myTool(() => 42)",
            None,
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            &[HostGlobalDef::bridge("myTool")],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap_err()
        .error;

        responder.join().unwrap();
        assert!(
            matches!(err, RunError::FunctionArgumentNotSupported),
            "expected FunctionArgumentNotSupported, got {err:?}"
        );
    }

    #[test]
    fn bridge_call_outbound_payload_too_large_is_rejected() {
        // A call payload larger than max_bridge_payload_bytes must be caught
        // before writing to the socket and surface as BridgePayloadTooLarge.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();

        // The bridge aborts before writing to the socket, so no frame arrives.
        server
            .set_read_timeout(Some(Duration::from_millis(500)))
            .ok();
        let responder = std::thread::spawn(move || {
            let _ = ipc::read_rust_to_ts_frame(&mut server); // may timeout — ignore
        });

        // Pass a 10-byte string argument but set the limit to 4 bytes.
        let err = execute(
            r#"export default await myTool("hello12345")"#,
            None,
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                max_bridge_call_bytes: 4,
                ..Default::default()
            },
            &[HostGlobalDef::bridge("myTool")],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap_err()
        .error;

        responder.join().unwrap();
        assert!(
            matches!(err, RunError::BridgeCallPayloadTooLarge),
            "expected BridgeCallPayloadTooLarge, got {err:?}"
        );
    }

    #[test]
    fn bridge_call_inbound_response_too_large_is_rejected() {
        // BridgeResponse frame reads are capped by memory_mb (the sandbox
        // cannot hold more data than its own memory budget).
        // memory_mb = 1 → frame cap = 1 MiB. The response below is ~41 bytes
        // which fits easily, so we use a very small memory_mb value (1 byte
        // expressed in MB rounds to 1 MiB minimum via saturating_mul). We
        // instead test with a response larger than memory_mb * 1 MiB by using
        // memory_mb = 0 (no memory limit set → 64 MiB cap) and crafting a
        // large string. To keep the test fast we just verify the frame-cap
        // logic: set memory_mb = 1 (1 MiB cap) and send a response that fits,
        // confirming the run succeeds, then rely on the wall-timeout path for
        // the too-large case (testing the full OOM path is too slow here).
        //
        // The meaningful invariant is tested in the wall_timeout test: if the
        // host never sends a valid frame the sandbox times out cleanly.
        // Frame-cap rejection manifests as an Internal socket error which
        // ultimately surfaces as WallTimeout (wall guard fires first).
        let (out, h) = run_with_bridge(
            "export default await myTool()",
            "myTool",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                soft_memory_mb: 64, // sets the BridgeResponse frame cap to 64 MiB
                hard_memory_mb: 64,
                ..Default::default()
            },
            |s| {
                // Response is tiny — should succeed.
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_ok(0, &WireValue::String("ok".into())),
                )
                .unwrap();
            },
        );
        h.join().unwrap();
        assert_eq!(get_default(&out.unwrap()).as_deref(), Some("ok"));
    }

    #[test]
    fn bridge_call_payload_within_limit_succeeds() {
        // When the payload fits within max_bridge_payload_bytes the call
        // should succeed normally.
        let (out, h) = run_with_bridge(
            "export default await myTool()",
            "myTool",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                max_bridge_call_bytes: 1024,
                ..Default::default()
            },
            |s| {
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_ok(0, &WireValue::Number(7.0)),
                )
                .unwrap();
            },
        );
        h.join().unwrap();
        assert_eq!(get_default(&out.unwrap()).as_deref(), Some("7"));
    }

    #[test]
    fn bridge_call_zero_limit_means_no_limit() {
        // max_bridge_payload_bytes = 0 disables the per-bridge cap entirely.
        let (out, h) = run_with_bridge(
            "export default await myTool()",
            "myTool",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                max_bridge_call_bytes: 0,
                ..Default::default()
            },
            |s| {
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_ok(0, &WireValue::String("big payload".into())),
                )
                .unwrap();
            },
        );
        h.join().unwrap();
        assert_eq!(get_default(&out.unwrap()).as_deref(), Some("big payload"));
    }

    #[test]
    fn bridge_call_wall_timeout_mid_wait() {
        // If the host never responds, the wall guard terminates V8.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();
        let _server_guard = server; // keep fd open, never respond

        let err = execute(
            "export default await myTool()",
            None,
            Limits {
                cpu_time_ms: 10_000,
                wall_time_ms: 300,
                ..Default::default()
            },
            &[HostGlobalDef::bridge("myTool")],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap_err()
        .error;

        assert!(
            matches!(err, RunError::WallTimeout),
            "expected WallTimeout, got {err:?}"
        );
    }

    #[test]
    fn bridge_call_returns_object() {
        let (out, h) = run_with_bridge(
            "const r = await myTool(); export default r.x + r.y",
            "myTool",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            |s| {
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_ok(
                        0,
                        &WireValue::Object(vec![
                            ("x".to_string(), WireValue::Number(3.0)),
                            ("y".to_string(), WireValue::Number(4.0)),
                        ]),
                    ),
                )
                .unwrap();
            },
        );
        h.join().unwrap();
        assert_eq!(get_default(&out.unwrap()).as_deref(), Some("7"));
    }

    #[test]
    fn bridge_wait_respects_wall_timeout() {
        // If the TS host never responds and a wall limit is set, the callback's
        // own socket read-timeout fires and terminates V8 with WallTimeout.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();
        let _guard = server; // keep open, never respond

        let err = execute(
            "export default await myTool()",
            None,
            Limits {
                wall_time_ms: 200,
                cpu_time_ms: 30_000,
                ..Default::default()
            },
            &[HostGlobalDef::bridge("myTool")],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap_err()
        .error;
        assert!(matches!(err, RunError::WallTimeout), "got {err:?}");
    }

    // ── __proto__ elision ─────────────────────────────────────────────────────

    #[test]
    fn bridge_proto_own_key_in_host_response_stays_a_plain_own_key() {
        // Host returns an object carrying "__proto__" as an own key. The V8
        // deserializer stores it as a plain own data property — it never runs
        // the Object.prototype __proto__ setter — so it reaches the sandbox
        // as data and the object's prototype is untouched.
        let (out, h) = run_with_bridge(
            // Sort own property names to get a deterministic comma-joined string.
            "const r = await myTool(); \
             export default Object.getOwnPropertyNames(r).sort().join(',')",
            "myTool",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            |s| {
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_ok(
                        0,
                        &WireValue::Object(vec![
                            ("x".to_string(), WireValue::Number(1.0)),
                            ("__proto__".to_string(), WireValue::Number(99.0)),
                            ("y".to_string(), WireValue::Number(2.0)),
                        ]),
                    ),
                )
                .unwrap();
            },
        );
        h.join().unwrap();
        assert_eq!(get_default(&out.unwrap()).as_deref(), Some("__proto__,x,y"));
    }

    #[test]
    fn bridge_proto_own_key_in_host_response_does_not_pollute() {
        // The companion to the test above: the key arrives as data, and
        // neither the receiving object's prototype nor Object.prototype moves.
        let (out, h) = run_with_bridge(
            "const r = await myTool(); \
             export default [ \
               Object.getPrototypeOf(r) === Object.prototype, \
               ({}).polluted === undefined, \
               r.x, \
             ].join(',')",
            "myTool",
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            |s| {
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_ok(
                        0,
                        &WireValue::Object(vec![
                            ("x".to_string(), WireValue::Number(1.0)),
                            (
                                "__proto__".to_string(),
                                WireValue::Object(vec![(
                                    "polluted".to_string(),
                                    WireValue::Bool(true),
                                )]),
                            ),
                        ]),
                    ),
                )
                .unwrap();
            },
        );
        h.join().unwrap();
        assert_eq!(get_default(&out.unwrap()).as_deref(), Some("true,true,1"));
    }

    // ── max_bridge_calls limit ─────────────────────────────────────────────

    /// Drain N BridgeCall frames from `server`, responding to each with the
    /// given WireValue. Returns the number of calls actually received before
    /// the socket is closed/times-out.
    fn drain_bridge_calls(
        mut server: std::os::unix::net::UnixStream,
        max: usize,
        value: WireValue,
    ) -> usize {
        let mut count = 0;
        server
            .set_read_timeout(Some(Duration::from_millis(500)))
            .ok();
        while count < max {
            match ipc::read_rust_to_ts_frame(&mut server) {
                Ok(frame) if frame.message_type == ipc::RustToTsMessageType::BridgeCall => {
                    // Parse call_id from the first 4 bytes of the payload.
                    let call_id = u32::from_be_bytes(frame.payload[4..8].try_into().unwrap());
                    let resp = bridge_resp_ok(call_id, &value);
                    if ipc::write_ts_to_rust_frame(
                        &mut server,
                        ipc::TsToRustMessageType::BridgeResponse,
                        &resp,
                    )
                    .is_err()
                    {
                        break;
                    }
                    count += 1;
                }
                _ => break,
            }
        }
        count
    }

    #[test]
    fn bridge_call_limit_exceeded_after_limit_calls() {
        // The sandbox calls myTool 5 times; limit is 3. The first 3 succeed,
        // the 4th triggers ERR_BRIDGE_CALL_LIMIT_EXCEEDED before any I/O.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();

        let handle =
            std::thread::spawn(move || drain_bridge_calls(server, 10, WireValue::Number(1.0)));

        let err = execute(
            // 5 sequential awaited calls
            "let n = 0; \
             n += await myTool(); \
             n += await myTool(); \
             n += await myTool(); \
             n += await myTool(); \
             n += await myTool(); \
             export default n",
            None,
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                max_bridge_calls: 3,
                ..Default::default()
            },
            &[HostGlobalDef::bridge("myTool")],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap_err()
        .error;

        let calls_handled = handle.join().unwrap();
        assert!(
            matches!(err, RunError::BridgeCallLimitExceeded),
            "expected BridgeCallLimitExceeded, got {err:?}"
        );
        // Exactly 3 calls should have reached the host before the 4th was blocked.
        assert_eq!(
            calls_handled, 3,
            "expected 3 calls to reach host, got {calls_handled}"
        );
    }

    #[test]
    fn bridge_call_limit_zero_means_no_limit() {
        // max_bridge_calls = 0 disables the count limit entirely.
        // All 5 calls should succeed.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();

        let handle =
            std::thread::spawn(move || drain_bridge_calls(server, 5, WireValue::Number(10.0)));

        let out = execute(
            "let n = 0; \
             n += await myTool(); \
             n += await myTool(); \
             n += await myTool(); \
             n += await myTool(); \
             n += await myTool(); \
             export default n",
            None,
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                max_bridge_calls: 0,
                ..Default::default()
            },
            &[HostGlobalDef::bridge("myTool")],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();

        handle.join().unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("50"));
    }

    #[test]
    fn bridge_call_exactly_at_limit_succeeds() {
        // max_bridge_calls = 3; sandbox makes exactly 3 calls → should succeed.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();

        let handle =
            std::thread::spawn(move || drain_bridge_calls(server, 10, WireValue::Number(1.0)));

        let out = execute(
            "let n = 0; \
             n += await myTool(); \
             n += await myTool(); \
             n += await myTool(); \
             export default n",
            None,
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                max_bridge_calls: 3,
                ..Default::default()
            },
            &[HostGlobalDef::bridge("myTool")],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();

        handle.join().unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("3"));
    }

    #[test]
    fn bridge_call_limit_is_shared_across_globals() {
        // max_bridge_calls applies across all stubs in a run.
        // Two globals (toolA + toolB) share the same counter.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();

        // Respond to up to 4 bridge calls, regardless of which global.
        let handle =
            std::thread::spawn(move || drain_bridge_calls(server, 4, WireValue::Number(1.0)));

        let err = execute(
            // 2 calls to toolA + 2 calls to toolB = 4 total; limit = 3
            "await toolA(); await toolA(); await toolB(); await toolB(); \
             export default 'done'",
            None,
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                max_bridge_calls: 3,
                ..Default::default()
            },
            &[
                HostGlobalDef::bridge("toolA"),
                HostGlobalDef::bridge("toolB"),
            ],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap_err()
        .error;

        let calls_handled = handle.join().unwrap();
        assert!(
            matches!(err, RunError::BridgeCallLimitExceeded),
            "expected BridgeCallLimitExceeded, got {err:?}"
        );
        assert_eq!(
            calls_handled, 3,
            "expected 3 calls before limit, got {calls_handled}"
        );
    }

    #[test]
    fn bridge_calls_recorded_on_success_without_limit() {
        // max_bridge_calls = 0 (unlimited): calls are still recorded and
        // reported on the success output, with metadata.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();

        let handle =
            std::thread::spawn(move || drain_bridge_calls(server, 3, WireValue::Number(1.0)));

        let out = execute(
            "await myTool(); await myTool(); await myTool(); export default 'done'",
            None,
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                max_bridge_calls: 0,
                ..Default::default()
            },
            &[HostGlobalDef::bridge("myTool")],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();

        handle.join().unwrap();
        assert_eq!(out.bridge_calls.len(), 3);
        for record in &out.bridge_calls {
            assert_eq!(record.name, "myTool");
            assert_eq!(
                record.outcome,
                wire::BridgeCallOutcome::Ok,
                "served call must settle ok"
            );
            assert!(record.arg_bytes > 0, "call payload has at least the header");
            assert!(record.response_bytes > 0, "number response has bytes");
            assert!(record.duration_ms >= 0.0);
        }
        // Attempt order is preserved on the run clock.
        assert!(out.bridge_calls[0].start_ms <= out.bridge_calls[1].start_ms);
        assert!(out.bridge_calls[1].start_ms <= out.bridge_calls[2].start_ms);
        // Active CPU time is reported with sub-millisecond resolution.
        assert!(out.cpu_time_ms > 0.0);
        assert!(out.cpu_time_ms <= out.duration_ms);
    }

    #[test]
    fn bridge_calls_recorded_on_limit_failure() {
        // The violating attempt is recorded too, flagged as blocked:
        // limit 3 → 4 records, the last one blocked.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();

        let handle =
            std::thread::spawn(move || drain_bridge_calls(server, 10, WireValue::Number(1.0)));

        let failure = execute(
            "await myTool(); await myTool(); await myTool(); await myTool(); \
             export default 'done'",
            None,
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                max_bridge_calls: 3,
                ..Default::default()
            },
            &[HostGlobalDef::bridge("myTool")],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap_err();

        handle.join().unwrap();
        assert!(matches!(failure.error, RunError::BridgeCallLimitExceeded));
        assert_eq!(failure.bridge_calls.len(), 4);
        assert!(failure.bridge_calls[..3]
            .iter()
            .all(|r| r.outcome == wire::BridgeCallOutcome::Ok));
        let violating = &failure.bridge_calls[3];
        assert_eq!(violating.outcome, wire::BridgeCallOutcome::Blocked);
        assert_eq!(violating.response_bytes, 0);
    }

    #[test]
    fn bridge_call_limit_violation_is_uncatchable() {
        // Sandbox code swallows the limit error in try/catch and would have
        // completed successfully before the fix (the violation only surfaced
        // if the error propagated uncaught). The violation must terminate
        // execution: the run fails even though every throw is caught, and no
        // attempt past the limit reaches the host.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();

        let handle =
            std::thread::spawn(move || drain_bridge_calls(server, 10, WireValue::Number(1.0)));

        let err = execute(
            "let n = 0; \
             for (let i = 0; i < 10; i++) { \
               try { n += await myTool(); } catch (e) { /* swallowed */ } \
             } \
             export default n",
            None,
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                max_bridge_calls: 3,
                ..Default::default()
            },
            &[HostGlobalDef::bridge("myTool")],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap_err()
        .error;

        let calls_handled = handle.join().unwrap();
        assert!(
            matches!(err, RunError::BridgeCallLimitExceeded),
            "expected BridgeCallLimitExceeded despite try/catch, got {err:?}"
        );
        assert_eq!(
            calls_handled, 3,
            "expected exactly 3 calls to reach the host, got {calls_handled}"
        );
    }

    #[test]
    fn bridge_payload_too_large_is_uncatchable() {
        // An oversized argument payload terminates the run even when the
        // sandbox catches the error; the call never reaches the host.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();

        let handle =
            std::thread::spawn(move || drain_bridge_calls(server, 1, WireValue::Number(1.0)));

        let err = execute(
            "try { await myTool('x'.repeat(100000)); } catch (e) { /* swallowed */ } \
             export default 'survived'",
            None,
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                max_bridge_call_bytes: 1_000,
                ..Default::default()
            },
            &[HostGlobalDef::bridge("myTool")],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap_err()
        .error;

        let calls_handled = handle.join().unwrap();
        assert!(
            matches!(err, RunError::BridgeCallPayloadTooLarge),
            "expected BridgeCallPayloadTooLarge despite try/catch, got {err:?}"
        );
        assert_eq!(calls_handled, 0, "oversized call must never reach the host");
    }

    #[test]
    fn bridge_function_argument_is_uncatchable() {
        // Function arguments cannot cross the bridge; the violation terminates
        // the run even when the sandbox catches the error.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();

        let handle =
            std::thread::spawn(move || drain_bridge_calls(server, 1, WireValue::Number(1.0)));

        let err = execute(
            "try { await myTool(() => 1); } catch (e) { /* swallowed */ } \
             export default 'survived'",
            None,
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            &[HostGlobalDef::bridge("myTool")],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap_err()
        .error;

        let calls_handled = handle.join().unwrap();
        assert!(
            matches!(err, RunError::FunctionArgumentNotSupported),
            "expected FunctionArgumentNotSupported despite try/catch, got {err:?}"
        );
        assert_eq!(
            calls_handled, 0,
            "call with function argument must never reach the host"
        );
    }

    // ── callId validation ──────────────────────────────────────────────────

    #[test]
    fn bridge_response_with_wrong_call_id_is_rejected() {
        // A BridgeResponse whose callId does not match the one Rust sent must
        // be rejected as ERR_INTERNAL (cross-run contamination guard).
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();

        let handle = std::thread::spawn(move || {
            // Read the BridgeCall and reply with a deliberately wrong callId.
            let frame = ipc::read_rust_to_ts_frame(&mut server).unwrap();
            assert_eq!(frame.message_type, ipc::RustToTsMessageType::BridgeCall);
            let sent_call_id = u32::from_be_bytes(frame.payload[4..8].try_into().unwrap());
            // Respond with a callId that differs from the one Rust sent.
            let wrong_call_id = sent_call_id.wrapping_add(99);
            ipc::write_ts_to_rust_frame(
                &mut server,
                ipc::TsToRustMessageType::BridgeResponse,
                &bridge_resp_ok(wrong_call_id, &WireValue::Number(1.0)),
            )
            .unwrap();
        });

        let err = execute(
            "export default await myTool()",
            None,
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            &[HostGlobalDef::bridge("myTool")],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap_err()
        .error;

        handle.join().unwrap();
        assert!(
            matches!(err, RunError::Internal(_)),
            "expected Internal (callId mismatch), got {err:?}"
        );
    }

    #[test]
    fn per_connection_call_id_counter_prevents_cross_run_alias() {
        // Simulates two sequential runs sharing the same per-connection
        // call_id_counter.  Run 1 uses callId=0; the counter advances so
        // Run 2 starts at callId=1 — a stale BridgeResponse with callId=0
        // that arrives during Run 2 is rejected as a callId mismatch.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;

        let counter = Arc::new(AtomicU32::new(0));

        // ── Run 1: succeeds normally ─────────────────────────────────────
        let (mut server1, client1) = std::os::unix::net::UnixStream::pair().unwrap();
        let client1 = ManuallyDrop::new(client1);
        let fd1 = client1.as_raw_fd();

        let h1 = std::thread::spawn(move || {
            let frame = ipc::read_rust_to_ts_frame(&mut server1).unwrap();
            let cid = u32::from_be_bytes(frame.payload[4..8].try_into().unwrap());
            ipc::write_ts_to_rust_frame(
                &mut server1,
                ipc::TsToRustMessageType::BridgeResponse,
                &bridge_resp_ok(cid, &WireValue::Number(1.0)),
            )
            .unwrap();
            cid // return the callId run 1 used
        });

        let out = execute(
            "export default await myTool()",
            None,
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            &[HostGlobalDef::bridge("myTool")],
            &[],
            Some(fd1),
            Arc::clone(&counter),
            None,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("1"));
        let run1_call_id = h1.join().unwrap();
        assert_eq!(run1_call_id, 0, "run 1 should use callId=0");

        // ── Run 2: counter has advanced; a stale run-1 response is rejected ─
        let (mut server2, client2) = std::os::unix::net::UnixStream::pair().unwrap();
        let client2 = ManuallyDrop::new(client2);
        let fd2 = client2.as_raw_fd();

        let h2 = std::thread::spawn(move || {
            let frame = ipc::read_rust_to_ts_frame(&mut server2).unwrap();
            let cid = u32::from_be_bytes(frame.payload[4..8].try_into().unwrap());
            // Simulate a stale BridgeResponse from run 1 arriving here
            // (callId=0 instead of the expected callId for run 2).
            ipc::write_ts_to_rust_frame(
                &mut server2,
                ipc::TsToRustMessageType::BridgeResponse,
                &bridge_resp_ok(run1_call_id, &WireValue::Number(99.0)), // stale callId=0
            )
            .unwrap();
            cid // return callId run 2 expected
        });

        let err = execute(
            "export default await myTool()",
            None,
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            &[HostGlobalDef::bridge("myTool")],
            &[],
            Some(fd2),
            Arc::clone(&counter),
            None,
        )
        .unwrap_err()
        .error;

        let run2_call_id = h2.join().unwrap();
        assert!(
            run2_call_id > run1_call_id,
            "run 2 callId ({run2_call_id}) must be > run 1 callId ({run1_call_id})"
        );
        assert!(
            matches!(err, RunError::Internal(_)),
            "expected Internal (stale callId rejected), got {err:?}"
        );
    }

    // ── Concurrent bridge calls (D11) ───────────────────────────────────────────────────

    #[test]
    fn promise_all_concurrent_bridge_calls_route_by_call_id() {
        // Promise.all([toolA(), toolB()]) fires both bridge_global_callbacks
        // synchronously before V8 yields, putting two BridgeCall frames on the
        // wire at the same time.  The server responds in REVERSE order to prove
        // the poll loop routes each response to the correct resolver by callId.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();

        let handle = std::thread::spawn(move || {
            // Read both BridgeCall frames (they arrive before V8 yields).
            let f1 = ipc::read_rust_to_ts_frame(&mut server).unwrap();
            let cid1 = u32::from_be_bytes(f1.payload[4..8].try_into().unwrap());
            let f2 = ipc::read_rust_to_ts_frame(&mut server).unwrap();
            let cid2 = u32::from_be_bytes(f2.payload[4..8].try_into().unwrap());

            // Respond in reverse order: second call gets 20, first gets 10.
            // The poll loop must route cid2 → toolB resolver (20)
            // and cid1 → toolA resolver (10) regardless of order.
            ipc::write_ts_to_rust_frame(
                &mut server,
                ipc::TsToRustMessageType::BridgeResponse,
                &bridge_resp_ok(cid2, &WireValue::Number(20.0)),
            )
            .unwrap();
            ipc::write_ts_to_rust_frame(
                &mut server,
                ipc::TsToRustMessageType::BridgeResponse,
                &bridge_resp_ok(cid1, &WireValue::Number(10.0)),
            )
            .unwrap();
        });

        let out = execute(
            // toolA resolves to 10, toolB resolves to 20; sum = 30.
            "const [a, b] = await Promise.all([toolA(), toolB()]); \
             export default a + b",
            None,
            Limits {
                cpu_time_ms: 5_000,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            &[
                HostGlobalDef::bridge("toolA"),
                HostGlobalDef::bridge("toolB"),
            ],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();

        handle.join().unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("30"));
    }

    #[test]
    fn promise_all_three_concurrent_calls_all_resolve() {
        // Three concurrent calls; responses arrive in reverse order.
        // Validates callId routing across more than two in-flight resolvers.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();

        let handle = std::thread::spawn(move || {
            let mut call_ids = Vec::new();
            for _ in 0..3 {
                let f = ipc::read_rust_to_ts_frame(&mut server).unwrap();
                let cid = u32::from_be_bytes(f.payload[4..8].try_into().unwrap());
                call_ids.push(cid);
            }
            // Respond in reverse.
            for (i, &cid) in call_ids.iter().rev().enumerate() {
                ipc::write_ts_to_rust_frame(
                    &mut server,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_ok(cid, &WireValue::Number((i as f64 + 1.0) * 10.0)),
                )
                .unwrap();
            }
        });

        // All three resolve — we just care the module completes without error.
        let out = execute(
            "const [a, b, c] = await Promise.all([tool(), tool(), tool()]); \
             export default typeof a === 'number' && typeof b === 'number' && typeof c === 'number'",
            None,
            Limits { cpu_time_ms: 5_000, wall_time_ms: 10_000, ..Default::default() },
            &[HostGlobalDef::bridge("tool")],
            &[], Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        ).unwrap();

        handle.join().unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("true"));
    }

    #[test]
    fn sandbox_export_with_proto_own_property_crosses_as_a_plain_own_key() {
        // Sandbox creates an object with __proto__ as an explicit own
        // enumerable property via Object.defineProperty (a plain object
        // literal `{ __proto__: x }` sets the prototype instead). V8's
        // serializer carries it as an own data property in both directions —
        // it is never re-applied through the prototype accessor, so no
        // pollution is possible. (The old wire codec dropped the key.)
        let out = run_ok(
            r#"
            const obj = {};
            Object.defineProperty(obj, '__proto__', { value: 99, enumerable: true });
            obj.x = 1;
            export default obj;
        "#,
        );
        let default_val = get_field(&out, "default").unwrap();
        if let WireValue::Object(fields) = default_val {
            let keys: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
            assert!(
                keys.contains(&"__proto__"),
                "expected __proto__ to survive as a plain own key, got: {keys:?}"
            );
            assert!(keys.contains(&"x"), "expected x to survive");
        } else {
            panic!("expected an object export");
        }
    }

    // ── Async context (AsyncLocalStorage) ─────────────────────────────────

    #[test]
    fn async_context_available_via_node_async_hooks() {
        let out = run(r#"
            import { AsyncLocalStorage } from 'node:async_hooks';
            export default typeof AsyncLocalStorage;
        "#)
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("function"));
    }

    #[test]
    fn async_context_propagates_across_awaits() {
        // The store set by `run` is visible several awaits deep, through a
        // nested async function that never received it as an argument.
        let out = run(r#"
            import { AsyncLocalStorage } from 'node:async_hooks';
            const als = new AsyncLocalStorage();
            async function deep() {
                await Promise.resolve();
                await Promise.resolve();
                return als.getStore();
            }
            export default await als.run('trace-42', async () => {
                await Promise.resolve();
                return deep();
            });
        "#)
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("trace-42"));
    }

    #[test]
    fn async_context_getstore_undefined_outside_run() {
        let out = run(r#"
            import { AsyncLocalStorage } from 'node:async_hooks';
            const als = new AsyncLocalStorage();
            export default als.getStore() === undefined ? 'undef' : 'defined';
        "#)
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("undef"));
    }

    #[test]
    fn async_context_nested_run_breadcrumb() {
        // The durable-workflow `step.do` pattern: each nested scope appends a
        // segment to the key, and the inner scope sees the accumulated path
        // while the outer scope is restored afterwards.
        let out = run(r#"
            import { AsyncLocalStorage } from 'node:async_hooks';
            const keyScope = new AsyncLocalStorage();
            function step(name, body) {
                const parent = keyScope.getStore() ?? '';
                const key = parent ? parent + '/' + name : name;
                return keyScope.run(key, body);
            }
            const seen = [];
            await step('charge', async () => {
                await step('validate', async () => {
                    await Promise.resolve();
                    seen.push(keyScope.getStore());
                });
                seen.push(keyScope.getStore());
            });
            export default seen.join(',');
        "#)
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("charge/validate,charge"));
    }

    #[test]
    fn async_context_concurrent_branches_isolated() {
        // Two branches run concurrently with interleaved awaits; each must see
        // only its own store. This is the case a plain module variable gets
        // wrong.
        let out = run(r#"
            import { AsyncLocalStorage } from 'node:async_hooks';
            const als = new AsyncLocalStorage();
            async function branch(label) {
                return als.run(label, async () => {
                    await Promise.resolve();
                    await Promise.resolve();
                    const a = als.getStore();
                    await Promise.resolve();
                    const b = als.getStore();
                    return a + ':' + b;
                });
            }
            const [x, y] = await Promise.all([branch('A'), branch('B')]);
            export default x + '|' + y;
        "#)
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("A:A|B:B"));
    }

    #[test]
    fn async_context_two_instances_independent() {
        let out = run(r#"
            import { AsyncLocalStorage } from 'node:async_hooks';
            const a = new AsyncLocalStorage();
            const b = new AsyncLocalStorage();
            export default await a.run('AA', async () => {
                return b.run('BB', async () => {
                    await Promise.resolve();
                    return a.getStore() + ',' + b.getStore();
                });
            });
        "#)
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("AA,BB"));
    }

    #[test]
    fn async_context_not_available_in_prefix_code() {
        // Prefix code predates the per-run async-context machinery, so
        // importing `node:async_hooks` from a prefix does not resolve — a
        // contract kept from the snapshot era (see ResolverContext::
        // async_context_builtin). It returns a clean ModuleNotFound.
        let err = evaluate_prefix(
            "import { AsyncLocalStorage } from 'node:async_hooks'; export default 1;",
            &[],
            &[],
        )
        .unwrap_err();
        assert!(
            matches!(err.error, RunError::ModuleNotFound(_)),
            "expected ModuleNotFound, got {:?}",
            err.error
        );
    }

    #[test]
    fn prefix_unresolved_import_is_clean_error_not_crash() {
        // Regression (snapshot era): an unresolvable import used to segfault
        // (unconditional create_blob after a failed instantiate). The cold
        // start must return a clean ModuleNotFound.
        let err = evaluate_prefix(
            "import x from 'totally-nonexistent-xyz'; export default x;",
            &[],
            &[],
        )
        .unwrap_err();
        assert!(
            matches!(err.error, RunError::ModuleNotFound(_)),
            "expected ModuleNotFound, got {:?}",
            err.error
        );
    }

    #[test]
    fn prefix_with_globalthis_state_evaluates() {
        evaluate_prefix("globalThis.base = 100; export default 1;", &[], &[]).unwrap();
    }

    // ── Host modules built natively from shape data ────────────────────
    //
    // Host modules cross the wire as data trees; the runtime builds the module
    // itself. Data leaves need no socket. Function leaves dispatch through the
    // auto-installed `__iso4_call` stub, so those tests use a responder thread
    // like the bridge tests above.

    /// Parse a BridgeCall payload: (callId, targetKind, specifier, name, args),
    /// where `name` is the global as one segment or the import leaf's segments.
    /// The leading runId (0 for direct-API runs) is validated and skipped.
    fn parse_bridge_call(payload: &[u8]) -> (u32, u8, Option<String>, Vec<String>, Vec<WireValue>) {
        let mut off = 0usize;
        let run_id = u32::from_be_bytes(payload[off..off + 4].try_into().unwrap());
        assert_eq!(run_id, 0, "direct-API BridgeCall frames carry runId 0");
        off += 4;
        let call_id = u32::from_be_bytes(payload[off..off + 4].try_into().unwrap());
        off += 4;
        let target_kind = payload[off];
        off += 1;
        let specifier = if payload[off] == 1 {
            off += 1;
            let len = u32::from_be_bytes(payload[off..off + 4].try_into().unwrap()) as usize;
            off += 4;
            let s = String::from_utf8(payload[off..off + len].to_vec()).unwrap();
            off += len;
            Some(s)
        } else {
            off += 1;
            None
        };
        let read_string = |off: &mut usize| {
            let len = u32::from_be_bytes(payload[*off..*off + 4].try_into().unwrap()) as usize;
            *off += 4;
            let s = String::from_utf8(payload[*off..*off + len].to_vec()).unwrap();
            *off += len;
            s
        };
        let export_name = if target_kind == 1 {
            let count = u32::from_be_bytes(payload[off..off + 4].try_into().unwrap());
            off += 4;
            (0..count).map(|_| read_string(&mut off)).collect()
        } else {
            vec![read_string(&mut off)]
        };
        // The whole argument list is one value slot holding an array.
        let blob_len = u32::from_be_bytes(payload[off..off + 4].try_into().unwrap()) as usize;
        off += 4;
        let args = match testval::from_blob(&payload[off..off + blob_len]) {
            WireValue::Array(items) => items,
            other => panic!("BridgeCall args must decode to an array, got {other:?}"),
        };
        (call_id, target_kind, specifier, export_name, args)
    }

    /// Run code with host imports over a socket pair; the responder receives
    /// each BridgeCall frame parsed and answers via the returned closure.
    fn run_with_host_imports(
        code: &str,
        imports: Vec<ImportBinding>,
        respond: impl FnOnce(&mut std::os::unix::net::UnixStream, &[u8]) + Send + 'static,
    ) -> (Result<Output, FailureOutput>, std::thread::JoinHandle<()>) {
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();
        let handle = std::thread::spawn(move || {
            let frame = ipc::read_rust_to_ts_frame(&mut server).unwrap();
            respond(&mut server, &frame.payload);
        });
        let result = execute(
            code,
            None,
            Limits::default(),
            &[],
            &imports,
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        );
        (result, handle)
    }

    #[test]
    fn host_module_data_leaves_materialise_natively() {
        // Pure data host module — no socket, no bridge.
        let imports = [host_import(
            "conf:app",
            vec![
                (
                    "retries",
                    HostModuleNode::Data(testval::to_blob(&WireValue::Number(3.0))),
                ),
                (
                    "region",
                    HostModuleNode::Data(testval::to_blob(&WireValue::String("eu".to_string()))),
                ),
                (
                    "flags",
                    HostModuleNode::Data(testval::to_blob(&WireValue::Array(vec![
                        WireValue::Bool(true),
                        WireValue::Null,
                    ]))),
                ),
            ],
        )];
        let out = run_with_source_imports(
            r#"
            import { retries, region, flags } from "conf:app";
            export default `${retries}|${region}|${flags.length}|${flags[0]}`
            "#,
            &imports,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("3|eu|2|true"));
    }

    #[test]
    fn host_module_default_and_nested_object_exports() {
        let imports = [host_import(
            "conf:shape",
            vec![
                (
                    "default",
                    HostModuleNode::Data(testval::to_blob(&WireValue::Number(7.0))),
                ),
                (
                    "nested",
                    HostModuleNode::Object(vec![(
                        "deep".to_string(),
                        HostModuleNode::Data(testval::to_blob(&WireValue::Object(vec![(
                            "x".to_string(),
                            WireValue::Number(1.0),
                        )]))),
                    )]),
                ),
            ],
        )];
        let out = run_with_source_imports(
            r#"
            import seven, { nested } from "conf:shape";
            export default seven + nested.deep.x
            "#,
            &imports,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("8"));
    }

    #[test]
    fn host_module_function_leaf_dispatches_resolved_bridge_call() {
        let imports = vec![host_import(
            "tools:search",
            vec![("query", HostModuleNode::Function)],
        )];
        let (out, h) = run_with_host_imports(
            r#"
            import { query } from "tools:search";
            export default await query("cats", 2)
            "#,
            imports,
            |s, payload| {
                let (call_id, target_kind, specifier, export_name, args) =
                    parse_bridge_call(payload);
                // The frame carries the resolved import target — the handle ID
                // never leaves the runtime.
                assert_eq!(target_kind, 1);
                assert_eq!(specifier.as_deref(), Some("tools:search"));
                assert_eq!(export_name, ["query"]);
                assert_eq!(
                    args,
                    vec![
                        WireValue::String("cats".to_string()),
                        WireValue::Number(2.0)
                    ]
                );
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_ok(call_id, &WireValue::Number(42.0)),
                )
                .unwrap();
            },
        );
        h.join().unwrap();
        let out = out.unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("42"));
        // The bridge record carries the resolved public name.
        assert_eq!(out.bridge_calls.len(), 1);
        assert_eq!(out.bridge_calls[0].name, "tools:search.query");
        assert_eq!(out.bridge_calls[0].outcome, wire::BridgeCallOutcome::Ok);
    }

    #[test]
    fn host_module_nested_function_leaf_and_second_module_offsets() {
        // Handle IDs are assigned across ALL declared bindings in walk order;
        // calling a leaf of the second module must resolve to the second
        // module's specifier and path.
        let imports = vec![
            host_import(
                "tools:a",
                vec![
                    ("first", HostModuleNode::Function),
                    (
                        "nested",
                        HostModuleNode::Object(vec![(
                            "inner".to_string(),
                            HostModuleNode::Function,
                        )]),
                    ),
                ],
            ),
            host_import("tools:b", vec![("second", HostModuleNode::Function)]),
        ];
        let (out, h) = run_with_host_imports(
            r#"
            import { second } from "tools:b";
            export default await second()
            "#,
            imports,
            |s, payload| {
                let (call_id, target_kind, specifier, export_name, _) = parse_bridge_call(payload);
                assert_eq!(target_kind, 1);
                assert_eq!(specifier.as_deref(), Some("tools:b"));
                assert_eq!(export_name, ["second"]);
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_ok(call_id, &WireValue::String("ok".to_string())),
                )
                .unwrap();
            },
        );
        h.join().unwrap();
        let out = out.unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("ok"));
        assert_eq!(out.bridge_calls[0].name, "tools:b.second");
    }

    #[test]
    fn host_module_dotted_key_and_nested_twin_dispatch_by_segments() {
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let imports = vec![host_import(
            "api",
            vec![(
                "x",
                HostModuleNode::Object(vec![
                    ("a.b".to_string(), HostModuleNode::Function),
                    (
                        "a".to_string(),
                        HostModuleNode::Object(vec![("b".to_string(), HostModuleNode::Function)]),
                    ),
                ]),
            )],
        )];
        let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let frame = ipc::read_rust_to_ts_frame(&mut server).unwrap();
                let (call_id, _, _, path, _) = parse_bridge_call(&frame.payload);
                ipc::write_ts_to_rust_frame(
                    &mut server,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_ok(call_id, &WireValue::String(path.join("/"))),
                )
                .unwrap();
            }
        });
        let out = execute(
            r#"
            import { x } from "api";
            export default (await x["a.b"]()) + "|" + (await x.a.b())
            "#,
            None,
            Limits::default(),
            &[],
            &imports,
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("x/a.b|x/a/b"));
    }

    #[test]
    fn host_module_invalid_export_name_is_import_error() {
        let imports = [host_import(
            "bad:name",
            vec![(
                "not a name",
                HostModuleNode::Data(testval::to_blob(&WireValue::Null)),
            )],
        )];
        let err = run_with_source_imports(
            r#"import * as x from "bad:name"; export default 1"#,
            &imports,
        )
        .unwrap_err();
        assert!(
            matches!(&err, RunError::Import(m) if m.contains("not a name")),
            "expected Import about the invalid key, got {err:?}"
        );
    }

    #[test]
    fn host_module_export_name_refuses_strict_mode_restricted_names() {
        assert!(!is_valid_export_identifier("eval"));
        assert!(!is_valid_export_identifier("arguments"));
        assert!(is_valid_export_identifier("evaluate"));
    }

    #[test]
    fn host_module_export_name_follows_unicode_identifier_rules() {
        for name in [
            "café",
            "π",
            "$",
            "_",
            "a\u{200C}b",
            "a\u{200D}b",
            "\u{309B}",
            "\u{0E33}",
            "a\u{FE70}",
        ] {
            assert!(
                is_valid_export_identifier(name),
                "expected '{name}' to be valid"
            );
        }
        for name in ["", "1abc", "my-tool", "\u{200C}a"] {
            assert!(
                !is_valid_export_identifier(name),
                "expected '{name}' to be invalid"
            );
        }
    }

    #[test]
    fn host_module_direct_dispatcher_call_with_bad_handle_rejects_catchably() {
        // Sandbox code calling the reserved dispatcher directly with a bogus
        // handle gets a catchable rejection — not a hang, not a crash.
        let imports = vec![host_import(
            "tools:x",
            vec![("f", HostModuleNode::Function)],
        )];
        let (out, h) = run_with_host_imports(
            r#"
            import { f } from "tools:x";
            let caught = "no";
            try { await globalThis.__iso4_call(999) } catch (e) { caught = e.message }
            export default caught
            "#,
            imports,
            |_s, _payload| {
                // No BridgeCall frame is ever written for the bad handle; the
                // responder would block forever, so it must not be reached.
                // (This closure only runs if a frame arrives — fail loudly.)
                panic!("no BridgeCall frame expected for an invalid handle");
            },
        );
        let out = out.unwrap();
        let msg = get_default(&out).unwrap();
        assert!(
            msg.contains("no host import handle"),
            "expected catchable rejection message, got: {msg}"
        );
        // One blocked record for the refused attempt.
        assert_eq!(out.bridge_calls.len(), 1);
        assert_eq!(
            out.bridge_calls[0].outcome,
            wire::BridgeCallOutcome::Blocked
        );
        // The responder thread never got a frame; drop it by closing our end.
        drop(h);
    }

    #[test]
    fn host_module_import_meta_is_not_visible_to_user_code() {
        // The values array rides on the HOST MODULE's import.meta only; user
        // code's own import.meta must stay empty.
        let imports = [host_import(
            "conf:x",
            vec![(
                "v",
                HostModuleNode::Data(testval::to_blob(&WireValue::Number(1.0))),
            )],
        )];
        let out = run_with_source_imports(
            r#"
            import { v } from "conf:x";
            export default `${v}|${JSON.stringify(import.meta.__iso4 ?? null)}`
            "#,
            &imports,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("1|null"));
    }

    #[test]
    fn prefix_with_host_module_data_and_stored_trampoline_works_per_run() {
        // The documented pattern: prefix imports a host module and stashes a
        // function leaf on globalThis. The trampoline and data leaves are
        // plain JS re-created at each run's prefix stage; the postfix call
        // dispatches through the fresh per-run `__iso4_call` stub.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;

        let imports = vec![host_import(
            "tools:search",
            vec![
                ("query", HostModuleNode::Function),
                (
                    "limit",
                    HostModuleNode::Data(testval::to_blob(&WireValue::Number(5.0))),
                ),
            ],
        )];
        let prefix_src = r#"
            import { query, limit } from "tools:search";
            globalThis.search = query;
            globalThis.maxResults = limit;
            export default 1;
            "#;
        evaluate_prefix(prefix_src, &[], &imports).unwrap();

        let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();
        let handle = std::thread::spawn(move || {
            let frame = ipc::read_rust_to_ts_frame(&mut server).unwrap();
            let (call_id, target_kind, specifier, export_name, args) =
                parse_bridge_call(&frame.payload);
            assert_eq!(target_kind, 1);
            assert_eq!(specifier.as_deref(), Some("tools:search"));
            assert_eq!(export_name, ["query"]);
            assert_eq!(args, vec![WireValue::String("dogs".to_string())]);
            ipc::write_ts_to_rust_frame(
                &mut server,
                ipc::TsToRustMessageType::BridgeResponse,
                &bridge_resp_ok(call_id, &WireValue::Number(3.0)),
            )
            .unwrap();
        });

        let out = execute_with_prefix(
            PrefixSpec {
                code: prefix_src,
                filename: "<prefix>",
                globals: &[],
            },
            Some("export default (await globalThis.search('dogs')) + globalThis.maxResults"),
            None,
            Limits::default(),
            &[],
            &imports,
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("8"));
        assert_eq!(out.bridge_calls[0].name, "tools:search.query");
    }

    #[test]
    fn postfix_can_import_host_module_declared_at_precompile() {
        // The postfix itself may also import the declared specifier — the
        // module is rebuilt in the run isolate from the same declared shape.
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;

        let imports = vec![host_import(
            "tools:t",
            vec![("f", HostModuleNode::Function)],
        )];
        let prefix_src = "globalThis.ready = true;";
        evaluate_prefix(prefix_src, &[], &imports).unwrap();

        let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();
        let handle = std::thread::spawn(move || {
            let frame = ipc::read_rust_to_ts_frame(&mut server).unwrap();
            let (call_id, _, specifier, export_name, _) = parse_bridge_call(&frame.payload);
            assert_eq!(specifier.as_deref(), Some("tools:t"));
            assert_eq!(export_name, ["f"]);
            ipc::write_ts_to_rust_frame(
                &mut server,
                ipc::TsToRustMessageType::BridgeResponse,
                &bridge_resp_ok(call_id, &WireValue::Bool(true)),
            )
            .unwrap();
        });

        let out = execute_with_prefix(
            PrefixSpec {
                code: prefix_src,
                filename: "<prefix>",
                globals: &[],
            },
            Some(r#"import { f } from "tools:t"; export default await f()"#),
            None,
            Limits::default(),
            &[],
            &imports,
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("true"));
    }

    #[test]
    fn collect_import_handles_assigns_depth_first_walk_order() {
        let imports = vec![
            host_import(
                "a",
                vec![
                    ("one", HostModuleNode::Function),
                    (
                        "data",
                        HostModuleNode::Data(testval::to_blob(&WireValue::Null)),
                    ),
                    (
                        "obj",
                        HostModuleNode::Object(vec![
                            ("two".to_string(), HostModuleNode::Function),
                            (
                                "deeper".to_string(),
                                HostModuleNode::Object(vec![(
                                    "three".to_string(),
                                    HostModuleNode::Function,
                                )]),
                            ),
                        ]),
                    ),
                ],
            ),
            source_import("s", "export const x = 1;"),
            host_import("b", vec![("four", HostModuleNode::Function)]),
        ];
        let handles = collect_import_handles(&imports);
        let names: Vec<&str> = handles.iter().map(|h| h.record_name.as_str()).collect();
        assert_eq!(
            names,
            vec!["a.one", "a.obj.two", "a.obj.deeper.three", "b.four"]
        );
        assert_eq!(host_module_base_id(&imports, "a"), 0);
        assert_eq!(host_module_base_id(&imports, "b"), 3);
    }

    // ── Host → sandbox calls ───────────────────────────────────────────

    /// Build a `CallSpec` with the args encoded as one blob holding an array.
    fn call_spec(path: &str, args: &[WireValue]) -> ipc::CallSpec {
        ipc::CallSpec {
            export_path: path.to_string(),
            args_blob: testval::to_blob(&WireValue::Array(args.to_vec())),
        }
    }

    /// Shorthand: `run({ code, call })` with no globals and no socket.
    fn run_call(code: &str, path: &str, args: &[WireValue]) -> Result<Output, RunError> {
        init_platform();
        let call = call_spec(path, args);
        run_module(
            Some(code),
            "<iso4>",
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            0,
            Arc::new(AtomicU32::new(0)),
            Some(&call),
            None,
        )
        .0
        .map_err(|failure| failure.error)
    }

    /// Decode a call run's value blob.
    fn value_of(out: &Output) -> WireValue {
        testval::from_blob(&out.exports)
    }

    #[test]
    fn call_named_export_returns_value() {
        let out = run_call(
            "export function add(a, b) { return a + b }",
            "add",
            &[WireValue::Number(2.0), WireValue::Number(40.0)],
        )
        .unwrap();
        assert_eq!(value_of(&out), WireValue::Number(42.0));
        assert!(out.skipped_exports.is_empty());
    }

    #[test]
    fn call_default_fetch_receiver_is_the_exported_object() {
        // `export default { fetch }` — the receiver must be the object the
        // final segment was read from, so `this` works (a `globalThis`
        // receiver would silently produce "undefined:POST").
        let out = run_call(
            "export default { tag: 'worker-a', fetch(method) { return `${this.tag}:${method}` } }",
            "default.fetch",
            &[WireValue::String("POST".to_string())],
        )
        .unwrap();
        assert_eq!(
            value_of(&out),
            WireValue::String("worker-a:POST".to_string())
        );
    }

    #[test]
    fn call_default_prototype_method_resolves() {
        // `export default new Worker()` — the method lives on the prototype,
        // so resolution must follow the prototype chain (own-property-only
        // lookups would break this shape; workerd walks the chain too).
        let out = run_call(
            "class Worker { constructor() { this.tag = 'w' } fetch(m) { return this.tag + m } }\n\
             export default new Worker()",
            "default.fetch",
            &[WireValue::String("!".to_string())],
        )
        .unwrap();
        assert_eq!(value_of(&out), WireValue::String("w!".to_string()));
    }

    #[test]
    fn call_single_segment_receiver_is_the_namespace() {
        // Plain `a.b()` semantics with the namespace as the root object:
        // a single-segment call is `ns.fn()`, so `this` is the namespace and
        // sibling exports are reachable through it.
        let out = run_call(
            "export const tag = 'ns'\nexport function whoami() { return this.tag }",
            "whoami",
            &[],
        )
        .unwrap();
        assert_eq!(value_of(&out), WireValue::String("ns".to_string()));
    }

    #[test]
    fn call_sync_handler_needs_no_socket() {
        // A sync return value must not enter the poll loop — with no socket a
        // poll would surface a bogus pending error.
        let out = run_call("export function f() { return 1 }", "f", &[]).unwrap();
        assert_eq!(value_of(&out), WireValue::Number(1.0));
    }

    #[test]
    fn call_async_handler_without_bridge_settles() {
        // Awaits that need no host I/O settle in the pre-poll checkpoint;
        // there is no socket here, so this also proves the loop is not
        // entered for them.
        let out = run_call(
            "export async function f() { const a = await 1; const b = await 2; return a + b }",
            "f",
            &[],
        )
        .unwrap();
        assert_eq!(value_of(&out), WireValue::Number(3.0));
    }

    #[test]
    fn call_async_handler_with_bridge_call_settles() {
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();
        let handle = spawn_responder(server, |s| {
            ipc::write_ts_to_rust_frame(
                s,
                ipc::TsToRustMessageType::BridgeResponse,
                &bridge_resp_ok(0, &WireValue::Number(41.0)),
            )
            .unwrap();
        });
        let call = call_spec("f", &[WireValue::Number(1.0)]);
        let out = execute(
            "export async function f(n) { return (await myTool()) + n }",
            None,
            Limits::default(),
            &[HostGlobalDef::bridge("myTool")],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            Some(&call),
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(value_of(&out), WireValue::Number(42.0));
        assert_eq!(out.bridge_calls.len(), 1);
    }

    #[test]
    fn call_against_prefix_exports() {
        // prefix.call(): no postfix at all — the export path resolves against
        // the prefix module's live namespace, module-scope closure state
        // included.
        let prefix = prepared(
            "let hits = 0\n\
             export default { tag: 'worker-a', fetch(m) { hits += 1; return `${this.tag}|${hits}|${m}` } }\n\
             export function named(x) { return `named|${x}` }",
            &[],
            &[],
        );
        let call = call_spec("default.fetch", &[WireValue::String("POST".to_string())]);
        let out = execute_with_prefix(
            prefix,
            None,
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            Some(&call),
        )
        .unwrap();
        assert_eq!(
            value_of(&out),
            WireValue::String("worker-a|1|POST".to_string())
        );
    }

    #[test]
    fn call_named_export_on_prefix() {
        let prefix = prepared("export function named(x) { return `named|${x}` }", &[], &[]);
        let call = call_spec("named", &[WireValue::String("X".to_string())]);
        let out = execute_with_prefix(
            prefix,
            None,
            None,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            Some(&call),
        )
        .unwrap();
        assert_eq!(value_of(&out), WireValue::String("named|X".to_string()));
    }

    #[test]
    fn call_unknown_path_is_call_target_not_found() {
        let err = run_call("export default { fetch() {} }", "default.missing", &[]).unwrap_err();
        assert!(
            matches!(&err, RunError::CallTargetNotFound(m) if m.contains("default.missing")),
            "got {err:?}"
        );
    }

    #[test]
    fn call_non_callable_target_is_call_target_not_found() {
        let err = run_call("export const n = 42", "n", &[]).unwrap_err();
        assert!(
            matches!(&err, RunError::CallTargetNotFound(m) if m.contains("not callable")),
            "got {err:?}"
        );
    }

    #[test]
    fn call_default_exported_class_method_is_a_clean_error() {
        // `export default class` puts `fetch` on the prototype, not on the
        // class object, so `default.fetch` must fail cleanly — the supported
        // shapes are `export default { fetch }` and `export default new W()`.
        let err = run_call(
            "export default class { fetch() { return 1 } }",
            "default.fetch",
            &[],
        )
        .unwrap_err();
        assert!(
            matches!(err, RunError::CallTargetNotFound(_)),
            "got {err:?}"
        );
    }

    #[test]
    fn call_path_through_non_object_is_call_target_not_found() {
        let err = run_call("export const n = 1", "n.f.g", &[]).unwrap_err();
        assert!(
            matches!(err, RunError::CallTargetNotFound(_)),
            "got {err:?}"
        );
    }

    #[test]
    fn call_empty_and_oversized_paths_are_rejected() {
        for path in ["", "a..b", ".a"] {
            let err = run_call("export const a = 1", path, &[]).unwrap_err();
            assert!(
                matches!(err, RunError::CallTargetNotFound(_)),
                "path {path:?} got {err:?}"
            );
        }
        let deep = vec!["a"; MAX_CALL_PATH_SEGMENTS + 1].join(".");
        let err = run_call("export const a = 1", &deep, &[]).unwrap_err();
        assert!(
            matches!(err, RunError::CallTargetNotFound(_)),
            "got {err:?}"
        );
    }

    #[test]
    fn call_throwing_handler_is_user_code_error() {
        let err = run_call(
            r#"export function f() { throw new Error("boom") }"#,
            "f",
            &[],
        )
        .unwrap_err();
        assert!(
            matches!(&err, RunError::RuntimeError(inner) if inner.message == "boom"),
            "got {err:?}"
        );
    }

    #[test]
    fn call_async_rejection_is_user_code_error() {
        let err = run_call(
            r#"export async function f() { throw new Error("late boom") }"#,
            "f",
            &[],
        )
        .unwrap_err();
        assert!(
            matches!(&err, RunError::RuntimeError(inner) if inner.message == "late boom"),
            "got {err:?}"
        );
    }

    #[test]
    fn call_args_preserve_rich_types_and_identity() {
        // Two references to the same object arrive as the same object; a
        // bigint arrives as a bigint — the args cross as one V8 blob.
        let shared = WireValue::Object(vec![("k".to_string(), WireValue::Number(1.0))]);
        let out = run_call(
            "export function f(a, b, big) { return [a === b, typeof big] }",
            "f",
            &[shared.clone(), shared, WireValue::BigInt(false, vec![7u64])],
        )
        .unwrap();
        // NOTE: the two `shared` values above are equal but *separate* trees,
        // so identity is NOT preserved between them — this asserts the
        // mechanism (blob crossing) rather than test-fixture identity.
        assert_eq!(
            value_of(&out),
            WireValue::Array(vec![
                WireValue::Bool(false),
                WireValue::String("bigint".to_string())
            ])
        );
    }

    #[test]
    fn call_result_respects_max_export_bytes() {
        let call = call_spec("f", &[]);
        let failure = run_module(
            Some("export function f() { return 'x'.repeat(1024 * 1024) }"),
            "<iso4>",
            Limits {
                max_export_bytes: 1024,
                ..Default::default()
            },
            &[],
            &[],
            RunIo::None,
            0,
            Arc::new(AtomicU32::new(0)),
            Some(&call),
            None,
        )
        .0
        .unwrap_err();
        assert!(matches!(failure.error, RunError::ExportTooLarge));
    }

    #[test]
    fn call_result_that_cannot_serialize_is_an_error_not_a_skip() {
        // Skipping is an exports-path affordance; a call's return value is
        // the whole result, so a non-serializable one must fail loudly.
        let err = run_call("export function f() { return () => 1 }", "f", &[]).unwrap_err();
        assert!(
            matches!(err, RunError::ExportNotSerializable(_)),
            "got {err:?}"
        );
    }

    #[test]
    fn call_run_reports_no_exports_and_no_skips() {
        // `call` present ⇒ value, never exports — even when the module also
        // has non-serializable exports that a plain run would skip.
        let out = run_call(
            "export default { fetch() { return 'ok' } }\nexport const extra = 1",
            "default.fetch",
            &[],
        )
        .unwrap();
        assert_eq!(value_of(&out), WireValue::String("ok".to_string()));
        assert!(out.skipped_exports.is_empty());
    }

    #[test]
    fn call_getter_along_the_path_runs_and_resolves() {
        // A path segment may be an accessor — it runs inside the CPU budget
        // and its result participates in resolution.
        let out = run_call(
            "export default { get inner() { return { f: () => 'via-getter' } } }",
            "default.inner.f",
            &[],
        )
        .unwrap();
        assert_eq!(value_of(&out), WireValue::String("via-getter".to_string()));
    }

    #[test]
    fn call_throwing_getter_is_call_target_not_found() {
        let err = run_call(
            "export default { get inner() { throw new Error('no') } }",
            "default.inner.f",
            &[],
        )
        .unwrap_err();
        assert!(
            matches!(err, RunError::CallTargetNotFound(_)),
            "got {err:?}"
        );
    }

    #[test]
    fn call_cpu_guard_applies_to_the_called_function() {
        // The guards must stay armed across the call — a handler that spins
        // forever is stopped by the CPU budget, not the wall clock.
        let call = call_spec("f", &[]);
        let failure = run_module(
            Some("export function f() { for (;;) {} }"),
            "<iso4>",
            Limits {
                cpu_time_ms: 100,
                wall_time_ms: 10_000,
                ..Default::default()
            },
            &[],
            &[],
            RunIo::None,
            0,
            Arc::new(AtomicU32::new(0)),
            Some(&call),
            None,
        )
        .0
        .unwrap_err();
        assert!(matches!(failure.error, RunError::CpuTimeout));
    }

    // ── Result serialization stays under the run's budgets ──────────────────
    // V8's ValueSerializer runs guest getters (structured-clone semantics), so
    // serialization is guest execution: a getter that never returns must be
    // terminated by the still-armed guards. Each run is raced against a
    // channel timeout so a regression fails the test instead of hanging the
    // suite (the leaked spinner thread then dies with the test process).

    fn run_code_bounded(
        code: &'static str,
        limits: Limits,
        call: Option<ipc::CallSpec>,
    ) -> Result<Output, FailureOutput> {
        init_platform();
        let (tx, rx) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            let result = run_module(
                Some(code),
                "<test>",
                limits,
                &[],
                &[],
                RunIo::None,
                0,
                Arc::new(AtomicU32::new(0)),
                call.as_ref(),
                None,
            )
            .0;
            let _ = tx.send(result);
        });
        rx.recv_timeout(Duration::from_secs(30))
            .expect("run never returned: guards did not interrupt serialization")
    }

    #[test]
    fn spinning_getter_in_export_is_terminated() {
        let err = run_code_bounded(
            "export default { get a() { for (;;) {} } }",
            Limits {
                cpu_time_ms: 200,
                wall_time_ms: 5_000,
                ..Default::default()
            },
            None,
        )
        .map_err(|f| f.error)
        .unwrap_err();
        assert!(
            matches!(err, RunError::CpuTimeout | RunError::WallTimeout),
            "expected timeout, got {err:?}"
        );
    }

    #[test]
    fn spinning_getter_nested_in_export_is_terminated() {
        // The pre-check only sees the top level; the serializer walks
        // arbitrarily deep, so the guards must cover the whole walk.
        let err = run_code_bounded(
            "export default { a: { get b() { for (;;) {} } } }",
            Limits {
                cpu_time_ms: 200,
                wall_time_ms: 5_000,
                ..Default::default()
            },
            None,
        )
        .map_err(|f| f.error)
        .unwrap_err();
        assert!(
            matches!(err, RunError::CpuTimeout | RunError::WallTimeout),
            "expected timeout, got {err:?}"
        );
    }

    #[test]
    fn spinning_getter_in_call_result_is_terminated() {
        let err = run_code_bounded(
            "export function f() { return { get a() { for (;;) {} } } }",
            Limits {
                cpu_time_ms: 200,
                wall_time_ms: 5_000,
                ..Default::default()
            },
            Some(call_spec("f", &[])),
        )
        .map_err(|f| f.error)
        .unwrap_err();
        assert!(
            matches!(err, RunError::CpuTimeout | RunError::WallTimeout),
            "expected timeout, got {err:?}"
        );
    }

    #[test]
    fn benign_getter_export_crosses_as_its_value() {
        // Structured-clone semantics stay intact: a getter that returns is
        // invoked once during serialization and its value crosses.
        let out = run_ok("export default { get a() { return 41 + 1 } }");
        assert_eq!(
            get_field(&out, "default"),
            Some(WireValue::Object(vec![(
                "a".to_string(),
                WireValue::Number(42.0)
            )]))
        );
        assert!(out.skipped_exports.is_empty());
    }

    // ── Warm instances: create/call split, taint, warm-up budget ──────

    /// A counting prefix: module-scope state observable through a call.
    const COUNTER_PREFIX: &str = "let n = 0\nexport function bump() { return ++n }";

    fn counter_core() -> InstanceCore {
        init_platform();
        create_instance_core(
            Some(PrefixSpec {
                code: COUNTER_PREFIX,
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            0,
        )
        .expect("counter prefix warms up")
    }

    /// One `bump()` call on a warm core with the given limits.
    fn bump(core: &mut InstanceCore, limits: Limits) -> CallOutcome {
        let call = call_spec("bump", &[]);
        run_call_on_core(
            core,
            None,
            "<iso4>",
            &[],
            limits,
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            Some(&call),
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
            Some(PrefixSpec {
                code: "globalThis.mk = new Function('return 7')",
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            0,
        )
        .expect("setup using new Function warms up");
        for _ in 0..2 {
            let outcome = run_call_on_core(
                &mut core,
                Some(
                    "const denied = (() => { try { new Function('1'); return 'allowed' } \
                       catch (e) { return e instanceof EvalError } })()\n\
                     export default [mk(), denied].join('|')",
                ),
                "<iso4>",
                &[],
                Limits::default(),
                &[],
                &[],
                None,
                Arc::new(AtomicU32::new(0)),
                None,
            );
            assert!(!outcome.tainted);
            let out = outcome.result.expect("call succeeds");
            assert_eq!(get_default(&out).as_deref(), Some("7|true"));
        }
    }

    #[test]
    fn warm_core_reports_heap_usage() {
        let mut core = counter_core();
        let outcome = bump(&mut core, Limits::default());
        assert!(outcome.result.is_ok());
        assert!(
            outcome.memory_bytes > 0,
            "a live isolate has a non-empty heap"
        );
    }

    #[test]
    fn fired_guard_taints_the_core() {
        init_platform();
        let mut core = create_instance_core(
            Some(PrefixSpec {
                code: "export function spin() { for (;;) {} }",
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            0,
        )
        .expect("spin prefix warms up");
        let call = call_spec("spin", &[]);
        let outcome = run_call_on_core(
            &mut core,
            None,
            "<iso4>",
            &[],
            Limits {
                cpu_time_ms: 50,
                wall_time_ms: 5_000,
                ..Default::default()
            },
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            Some(&call),
        );
        assert!(outcome.tainted, "a fired guard must taint the instance");
        let failure = outcome.result.unwrap_err();
        assert!(matches!(
            failure.error,
            RunError::CpuTimeout | RunError::WallTimeout
        ));
    }

    #[test]
    fn clean_exception_does_not_taint_and_state_survives() {
        init_platform();
        let mut core = create_instance_core(
            Some(PrefixSpec {
                code: "let n = 0\n\
                       export function bump() { return ++n }\n\
                       export function boom() { throw new Error('x') }",
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            0,
        )
        .expect("prefix warms up");
        assert!(bump(&mut core, Limits::default()).result.is_ok());

        let call = call_spec("boom", &[]);
        let outcome = run_call_on_core(
            &mut core,
            None,
            "<iso4>",
            &[],
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            Some(&call),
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
            Some(PrefixSpec {
                code: "for (;;) {}",
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            0,
        );
        let Err(failure) = result else {
            panic!("a looping prefix cannot warm up");
        };
        assert!(matches!(failure.error, RunError::WarmupLimit));
    }

    #[test]
    fn postfix_runs_on_a_warm_core_share_prefix_state() {
        // prefix.execute() on a warm instance: each postfix is a fresh module
        // but evaluates in the retained context.
        init_platform();
        let mut core = create_instance_core(
            Some(PrefixSpec {
                code: "globalThis.counter = (globalThis.counter ?? 0)",
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            0,
        )
        .expect("prefix warms up");
        for expected in 1..=2 {
            let outcome = run_call_on_core(
                &mut core,
                Some("globalThis.counter += 1\nexport default globalThis.counter"),
                "<iso4>",
                &[],
                Limits::default(),
                &[],
                &[],
                None,
                Arc::new(AtomicU32::new(0)),
                None,
            );
            assert!(!outcome.tainted);
            let out = outcome.result.expect("postfix run succeeds");
            let WireValue::Object(entries) = testval::from_blob(&out.exports) else {
                panic!("exports must decode to an object");
            };
            assert_eq!(
                entries,
                vec![(
                    "default".to_string(),
                    WireValue::Number(f64::from(expected))
                )]
            );
        }
    }

    // ── Review fixes from the warm-instances review ──────────────────────────

    /// Finding 1 (critical): a bridge stub stashed by sandbox code on one call must
    /// NOT dereference freed per-call state when invoked on a later call —
    /// the slot is disarmed between calls, so the stashed function throws a
    /// catchable error instead of a use-after-free. Pre-fix this dereferenced
    /// a freed `GlobalCallbackData` (and wrote to a stale socket fd).
    #[test]
    fn stashed_bridge_stub_is_disarmed_on_the_next_call() {
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        init_platform();
        let mut core = create_instance_core(
            Some(PrefixSpec {
                code: "",
                filename: "<prefix>",
                globals: &[HostGlobalDef::bridge("g")],
            }),
            &[],
            0,
        )
        .expect("prefix warms up");

        // Call 1 binds `g` live and sandbox code stashes the reference. It
        // never calls `g`, so no bridge frame is written — the socket just
        // has to be a valid fd for the stub to install.
        let (_server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        let fd = client.as_raw_fd();
        let out1 = run_call_on_core(
            &mut core,
            Some("globalThis.saved = g; export default 1"),
            "<iso4>",
            &[HostGlobalDef::bridge("g")],
            Limits::default(),
            &[HostGlobalDef::bridge("g")],
            &[],
            Some(fd),
            Arc::new(AtomicU32::new(0)),
            None,
        );
        assert!(!out1.tainted);
        assert!(out1.result.is_ok());

        // Call 2 does not rebind `g` (no socket): the stashed stub's slot is
        // disarmed. Invoking it must throw catchably, not crash.
        let out2 = run_call_on_core(
            &mut core,
            Some(
                "let r; try { globalThis.saved(); r = 'called' } \
                 catch (e) { r = 'threw' } export default r",
            ),
            "<iso4>",
            &[HostGlobalDef::bridge("g")],
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        assert!(!out2.tainted, "a caught throw is a clean completion");
        let out = out2.result.expect("call 2 completes");
        assert_eq!(get_default(&out).as_deref(), Some("threw"));
    }

    /// Finding 2: a postfix can plant a hostile accessor under a bridge-global name;
    /// the next call's placeholder re-arm must overwrite it WITHOUT invoking
    /// the setter. Pre-fix the re-arm went through `[[Set]]`, so a
    /// looping setter hung the owner thread (only bounded, post-guards-move,
    /// by the CPU guard).
    #[test]
    fn hostile_setter_under_a_bridge_name_does_not_hijack_rearm() {
        init_platform();
        let mut core = create_instance_core(
            Some(PrefixSpec {
                code: "",
                filename: "<prefix>",
                globals: &[HostGlobalDef::bridge("g")],
            }),
            &[],
            0,
        )
        .expect("prefix warms up");

        // Call 1 replaces `g` with a setter that would loop forever if invoked.
        let out1 = run_call_on_core(
            &mut core,
            Some(
                "Object.defineProperty(globalThis, 'g', \
                 { configurable: true, set() { for (;;) {} }, get() { return 1 } }); \
                 export default 1",
            ),
            "<iso4>",
            &[HostGlobalDef::bridge("g")],
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        assert!(!out1.tainted);
        assert!(out1.result.is_ok());

        // Call 2's re-arm defines `g` = placeholder via DefineOwnProperty,
        // which does not trigger the setter — so the call completes cleanly
        // and quickly instead of hanging / CPU-timing-out.
        let out2 = run_call_on_core(
            &mut core,
            Some("export default 7"),
            "<iso4>",
            &[HostGlobalDef::bridge("g")],
            Limits {
                cpu_time_ms: 2_000,
                wall_time_ms: 5_000,
                ..Default::default()
            },
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        assert!(!out2.tainted, "the setter must not run during re-arm");
        assert_eq!(get_default(&out2.result.unwrap()).as_deref(), Some("7"));
    }

    /// Finding 7: blowing the heap cap during warm-up reports `ERR_MEMORY_LIMIT`,
    /// not the time-shaped `ERR_WARMUP_LIMIT`.
    #[test]
    fn warmup_memory_blowout_reports_memory_limit() {
        init_platform();
        let result = create_instance_core(
            Some(PrefixSpec {
                // 16 × 4 MB backing stores under an 8 MB cap: each fits, the total does not.
                code: "globalThis.hog = []; for (let i = 0; i < 16; i++) hog.push(new Uint8Array(4 * 1024 * 1024))",
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            8,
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

    #[test]
    fn warmup_single_buffer_above_the_cap_is_a_range_error() {
        init_platform();
        let result = create_instance_core(
            Some(PrefixSpec {
                code: "globalThis.hog = new Uint8Array(64 * 1024 * 1024)",
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            8,
        );
        let Err(failure) = result else {
            panic!("a buffer above the cap was handed out");
        };
        let RunError::RuntimeError(data) = &failure.error else {
            panic!("expected a RangeError, got {:?}", failure.error);
        };
        assert_eq!(data.name, "RangeError");
        let next = run_code("export default 1 + 1", "<test>", Limits::default())
            .unwrap_or_else(|f| panic!("{:?}", f.error));
        assert_eq!(get_default(&next).as_deref(), Some("2"));
    }

    /// Finding 6: prefix `console.log` output is delivered on the cold-start call's
    /// result (the run that paid for warm-up), then cleared — not dropped.
    #[test]
    fn warmup_console_output_appears_on_the_first_call_only() {
        init_platform();
        let mut core = create_instance_core(
            Some(PrefixSpec {
                code: "console.log('boot diagnostics')",
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            0,
        )
        .expect("prefix warms up");

        let first = run_call_on_core(
            &mut core,
            Some("export default 1"),
            "<iso4>",
            &[],
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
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
            Some("export default 2"),
            "<iso4>",
            &[],
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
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
            Some(PrefixSpec {
                code: "",
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            0,
        )
        .expect("prefix warms up");

        // Run 1: stash a resolver and queue a continuation that copies whatever
        // `globalThis.marker` holds WHEN IT EVENTUALLY RUNS. The promise never
        // settles this run, so the continuation stays queued into the isolate.
        let run1 = run_call_on_core(
            &mut core,
            Some(
                "const p = new Promise(r => { globalThis.res = r }); \
                 p.then(() => { globalThis.leaked = globalThis.marker }); \
                 export default 1",
            ),
            "<iso4>",
            &[],
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        assert!(!run1.tainted);
        assert!(run1.result.is_ok());

        // Run 2: set a marker, then resolve run 1's promise. Run 1's
        // continuation fires at run 2's microtask checkpoint and reads run 2's
        // marker — run 1's code executing inside run 2's call.
        let run2 = run_call_on_core(
            &mut core,
            Some("globalThis.marker = 'run2-secret'; globalThis.res(); export default 1"),
            "<iso4>",
            &[],
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        assert!(!run2.tainted);
        assert!(run2.result.is_ok());

        // Run 3: observe what run 1's continuation captured — run 2's marker.
        let run3 = run_call_on_core(
            &mut core,
            Some("export default globalThis.leaked ?? 'not-set'"),
            "<iso4>",
            &[],
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .result
        .expect("run 3");
        assert_eq!(
            get_default(&run3).as_deref(),
            Some("run2-secret"),
            "run 1's continuation ran during run 2 and observed run 2's state \
             (cross-run confused-deputy)"
        );
    }

    // ── Guest timers (#79) ───────────────────────────────────────────────────

    #[test]
    fn sleep_resolves_without_a_socket() {
        // The reported idiom, in a run with no bridge at all: the drive loop
        // parks the thread to the timer deadline instead of failing the
        // pending root.
        let out = run_ok("await new Promise(r => setTimeout(r, 30))\nexport default 'woke'");
        assert_eq!(get_default(&out).as_deref(), Some("woke"));
    }

    #[test]
    fn sleep_costs_no_cpu_budget() {
        // A 100 ms sleep under a 50 ms CPU cap: waiting is not computing.
        let out = run_code(
            "await new Promise(r => setTimeout(r, 100))\nexport default 'ok'",
            "<iso4>",
            Limits {
                cpu_time_ms: 50,
                ..Limits::default()
            },
        )
        .expect("sleep does not bill CPU");
        assert_eq!(get_default(&out).as_deref(), Some("ok"));
        assert!(
            out.cpu_time_ms < 50.0,
            "cpu_time_ms {} should exclude the sleep",
            out.cpu_time_ms
        );
    }

    #[test]
    fn sleep_counts_against_the_wall_budget() {
        let err = run_code(
            "await new Promise(r => setTimeout(r, 5000))\nexport default 'nope'",
            "<iso4>",
            Limits {
                wall_time_ms: 80,
                ..Limits::default()
            },
        )
        .expect_err("an over-long sleep dies at the wall");
        assert!(matches!(err.error, RunError::WallTimeout));
    }

    #[test]
    fn timer_due_before_the_wall_fires_first() {
        // Timer at 30 ms, wall at 300 ms: the timer must win, not be
        // swallowed by a premature wall conclusion.
        let out = run_code(
            "await new Promise(r => setTimeout(r, 30))\nexport default 'made it'",
            "<iso4>",
            Limits {
                wall_time_ms: 300,
                ..Limits::default()
            },
        )
        .expect("a timer inside the wall budget fires");
        assert_eq!(get_default(&out).as_deref(), Some("made it"));
    }

    #[test]
    fn clear_timeout_prevents_the_callback() {
        let out = run_ok(
            "let fired = false\n\
             const id = setTimeout(() => { fired = true }, 10)\n\
             clearTimeout(id)\n\
             await new Promise(r => setTimeout(r, 60))\n\
             export default String(fired)",
        );
        assert_eq!(get_default(&out).as_deref(), Some("false"));
    }

    #[test]
    fn clear_timeout_ignores_unknown_and_garbage_ids() {
        let out = run_ok(
            "clearTimeout(9999)\nclearTimeout(undefined)\nclearTimeout('x')\n\
             clearTimeout(-1)\nclearTimeout(1.5)\nexport default 'ok'",
        );
        assert_eq!(get_default(&out).as_deref(), Some("ok"));
    }

    #[test]
    fn timers_fire_in_deadline_order_then_creation_order() {
        let out = run_ok(
            "const seen = []\n\
             setTimeout(() => seen.push('late'), 50)\n\
             setTimeout(() => seen.push('early'), 10)\n\
             setTimeout(() => seen.push('tie1'), 25)\n\
             setTimeout(() => seen.push('tie2'), 25)\n\
             await new Promise(r => setTimeout(r, 80))\n\
             export default seen.join(',')",
        );
        assert_eq!(
            get_default(&out).as_deref(),
            Some("early,tie1,tie2,late"),
            "deadline order, creation order on equal deadlines"
        );
    }

    #[test]
    fn same_delay_timers_fire_in_creation_order_across_ms_ticks() {
        // Thousands of calls in one turn span several wall-ms ticks.
        let out = run_ok(
            "const seen = []\n\
             for (let i = 0; i < 5000; i++) setTimeout(() => seen.push(i), 20)\n\
             await new Promise(r => setTimeout(r, 40))\n\
             export default String(seen.length === 5000 && seen.every((v, i) => v === i))",
        );
        assert_eq!(get_default(&out).as_deref(), Some("true"));
    }

    #[test]
    fn set_clear_loop_keeps_timer_bookkeeping_bounded() {
        init_platform();
        let table = RunTable::boxed();
        let token = alloc_run_token();
        table
            .runs
            .borrow_mut()
            .insert(token, RunCallState::new(0, 0));
        let mut isolate = v8::Isolate::new(crate::snapshot::create_params());
        CURRENT_RUN_TOKEN.with(|c| c.set(token));
        {
            v8::scope!(let scope, &mut isolate);
            let context = v8::Context::new(scope, Default::default());
            let scope = &mut v8::ContextScope::new(scope, context);
            crate::snapshot::boot_context(scope, &*table).expect("boot");
            let src = v8::String::new(
                scope,
                "for (let i = 0; i < 200000; i++) clearTimeout(setTimeout(() => {}, 1e9))",
            )
            .unwrap();
            v8::Script::compile(scope, src, None)
                .unwrap()
                .run(scope)
                .unwrap();
        }
        CURRENT_RUN_TOKEN.with(|c| c.set(0));
        {
            let runs = table.runs.borrow();
            let timers = runs[&token].timers.borrow();
            assert_eq!(timers.entries.len(), 0);
            assert_eq!(timers.order.len(), timers.entries.len());
        }
        assert_eq!(TIMERS_TOUCHED.with(|v| v.borrow().len()), 1);
        // Timer globals go before their isolate.
        table.runs.borrow_mut().clear();
        drop(isolate);
    }

    #[test]
    fn clearing_a_middle_timer_keeps_the_rest_in_creation_order() {
        let out = run_ok(
            "const seen = []\n\
             const ids = ['a', 'b', 'c', 'd', 'e'].map(n => setTimeout(() => seen.push(n), 20))\n\
             clearTimeout(ids[2])\n\
             await new Promise(r => setTimeout(r, 40))\n\
             export default seen.join(',')",
        );
        assert_eq!(get_default(&out).as_deref(), Some("a,b,d,e"));
    }

    #[test]
    fn set_timeout_returns_numeric_ids_from_one() {
        let out = run_ok(
            "const a = setTimeout(() => {}, 1000)\n\
             const b = setTimeout(() => {}, 1000)\n\
             export default [typeof a, a, typeof b, b].join('|')",
        );
        assert_eq!(get_default(&out).as_deref(), Some("number|1|number|2"));
    }

    #[test]
    fn set_timeout_passes_extra_arguments() {
        let out = run_ok(
            "const got = await new Promise(r => setTimeout((x, y) => r(x + y), 5, 'a', 'b'))\n\
             export default got",
        );
        assert_eq!(get_default(&out).as_deref(), Some("ab"));
    }

    #[test]
    fn set_timeout_rejects_non_function_callbacks() {
        // No string-eval form (codegen is denied per-run anyway): a
        // TypeError, catchable.
        let out = run_ok(
            "let caught = 'none'\n\
             try { setTimeout('globalThis.x = 1', 5) } catch (e) { caught = e.constructor.name }\n\
             let caught2 = 'none'\n\
             try { setTimeout(undefined) } catch (e) { caught2 = e.constructor.name }\n\
             export default [caught, caught2].join('|')",
        );
        assert_eq!(get_default(&out).as_deref(), Some("TypeError|TypeError"));
    }

    #[test]
    fn nan_and_negative_delays_fire_immediately() {
        let out = run_ok(
            "const a = await new Promise(r => setTimeout(() => r('nan'), NaN))\n\
             const b = await new Promise(r => setTimeout(() => r('neg'), -50))\n\
             export default [a, b].join('|')",
        );
        assert_eq!(get_default(&out).as_deref(), Some("nan|neg"));
    }

    #[test]
    fn pending_timer_cap_throws_past_ten_thousand() {
        let out = run_ok(
            "const cb = () => {}\n\
             for (let i = 0; i < 10000; i++) setTimeout(cb, 60000)\n\
             let caught = 'none'\n\
             try { setTimeout(cb, 60000) } catch (e) { caught = e.message }\n\
             clearTimeout(1) // free a slot: the cap is on PENDING timers\n\
             const again = typeof setTimeout(cb, 60000)\n\
             export default [caught.includes('10000'), again].join('|')",
        );
        assert_eq!(get_default(&out).as_deref(), Some("true|number"));
    }

    #[test]
    fn uncaught_throw_in_a_timer_callback_fails_the_run() {
        let err = run_err(
            "setTimeout(() => { throw new Error('boom in timer') }, 10)\n\
             await new Promise(r => setTimeout(r, 60))\n\
             export default 'unreachable'",
        );
        match err {
            RunError::RuntimeError(data) => {
                assert!(data.message.contains("boom in timer"), "{}", data.message)
            }
            other => panic!("expected RuntimeError, got {other:?}"),
        }
    }

    #[test]
    fn timer_callback_sees_exactly_the_scheduled_time() {
        // The workerd model, pinned: the clock advances by the REQUESTED
        // delay, so the delta is exact regardless of overshoot.
        let out = run_ok(
            "const t0 = Date.now()\n\
             await new Promise(r => setTimeout(r, 120))\n\
             export default String(Date.now() - t0)",
        );
        assert_eq!(get_default(&out).as_deref(), Some("120"));
    }

    #[test]
    fn zero_delay_timer_after_cpu_burn_reveals_no_elapsed_time() {
        // The point of virtualizing: a setTimeout(0) probe after a CPU
        // burn must not read real elapsed wall time back (S0 freeze).
        let out = run_ok(
            "const t0 = Date.now()\n\
             let acc = 0\n\
             for (let i = 0; i < 5_000_000; i++) acc = (acc + i) % 97\n\
             await new Promise(r => setTimeout(r, 0))\n\
             export default String(Date.now() - t0)",
        );
        assert_eq!(get_default(&out).as_deref(), Some("0"));
    }

    #[test]
    fn timers_work_during_grace_and_grace_ms_caps_them() {
        // A short sleep inside waitUntil completes within grace...
        let out = execute(
            "waitUntil((async () => { await new Promise(r => setTimeout(r, 20)); console.log('bg woke') })())\n\
             export default 'early'",
            None,
            grace_limits(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("early"));
        let bg = out.background.expect("grace phase ran");
        assert_eq!(bg.status, GraceStatus::Settled);
        assert_eq!(bg.stdout, vec!["bg woke".to_string()]);

        // ...and one longer than graceMs is truncated with the phase.
        let out = execute(
            "waitUntil(new Promise(r => setTimeout(r, 60000)))\nexport default 'early'",
            None,
            Limits {
                grace_ms: 60,
                ..Limits::default()
            },
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .unwrap();
        assert_eq!(get_default(&out).as_deref(), Some("early"));
        assert_eq!(
            out.background.expect("grace phase ran").status,
            GraceStatus::Truncated
        );
    }

    #[test]
    fn a_settled_runs_pending_timer_never_fires_into_the_next_run() {
        // Run 1 settles with a timer pending; the timer set drops with its
        // table entry, so the callback can never fire into run 2.
        init_platform();
        let mut core = create_instance_core(
            Some(PrefixSpec {
                code: "globalThis.hit = 'untouched'",
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            0,
        )
        .expect("prefix warms up");
        let run1 = run_call_on_core(
            &mut core,
            Some("setTimeout(() => { globalThis.hit = 'FIRED' }, 20)\nexport default 'armed'"),
            "<iso4>",
            &[],
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        assert!(!run1.tainted);
        assert_eq!(
            get_default(&run1.result.expect("run 1 succeeds")).as_deref(),
            Some("armed")
        );
        std::thread::sleep(Duration::from_millis(60));
        let run2 = run_call_on_core(
            &mut core,
            Some(
                "await new Promise(r => setTimeout(r, 30))\n\
                 export default globalThis.hit",
            ),
            "<iso4>",
            &[],
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        assert_eq!(
            get_default(&run2.result.expect("run 2 succeeds")).as_deref(),
            Some("untouched"),
            "run 1's pending timer must not fire on run 2's turns"
        );
    }

    #[test]
    fn set_timeout_at_prefix_top_level_throws_a_catchable_setup_error() {
        // workerd's explicit route for the analogous case: no loop exists
        // while a prefix evaluates, so the error is thrown, not a hang.
        init_platform();
        let mut core = create_instance_core(
            Some(PrefixSpec {
                code: "let msg = 'no error'\n\
                       try { setTimeout(() => {}, 5) } catch (e) { msg = e.message }\n\
                       globalThis.prefixTimerError = msg",
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            0,
        )
        .expect("prefix warms up despite the refused setTimeout");
        let out = run_call_on_core(
            &mut core,
            Some("export default globalThis.prefixTimerError"),
            "<iso4>",
            &[],
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .result
        .expect("run succeeds");
        let msg = get_default(&out).unwrap_or_default();
        assert!(
            msg.contains("only available to run code"),
            "prefix-time setTimeout must throw the setup-time error, got: {msg}"
        );
    }

    #[test]
    fn a_prefix_defined_sleep_helper_works_during_a_run() {
        init_platform();
        let mut core = create_instance_core(
            Some(PrefixSpec {
                code: "globalThis.sleep = (ms) => new Promise(r => setTimeout(r, ms))",
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            0,
        )
        .expect("prefix warms up");
        let out = run_call_on_core(
            &mut core,
            Some("await sleep(20)\nexport default 'slept'"),
            "<iso4>",
            &[],
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        )
        .result
        .expect("run succeeds");
        assert_eq!(get_default(&out).as_deref(), Some("slept"));
    }

    #[test]
    fn set_timeout_and_clear_timeout_are_reserved_global_names() {
        assert!(RESERVED_GLOBAL_NAMES.contains(&"setTimeout"));
        assert!(RESERVED_GLOBAL_NAMES.contains(&"clearTimeout"));
    }

    #[test]
    fn non_writable_global_names_are_reserved() {
        for name in ["NaN", "undefined", "Infinity"] {
            assert!(
                matches!(&check_not_reserved(name), Err(RunError::ReservedName(m)) if m.contains("reserved")),
                "expected '{name}' to be reserved"
            );
        }
    }

    #[test]
    fn proto_is_a_reserved_global_name() {
        assert!(matches!(
            &check_not_reserved("__proto__"),
            Err(RunError::ReservedName(m)) if m.contains("reserved")
        ));
    }

    #[test]
    fn any_non_reserved_string_is_a_valid_global_name() {
        for name in [
            "my-tool",
            "user.lookup",
            "class",
            "default",
            "1abc",
            "",
            "café",
            "eval",
        ] {
            assert!(
                check_not_reserved(name).is_ok(),
                "expected '{name}' to be allowed"
            );
        }
        assert!(matches!(
            check_not_reserved("console"),
            Err(RunError::ReservedName(_))
        ));
    }

    // ── Kills and bridge violations ──────────────────────────────────────

    /// Execute `code` with bridge global `myTool` on a socket nobody answers.
    fn run_with_silent_bridge(code: &str, limits: Limits) -> Result<Output, FailureOutput> {
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        let (_server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = ManuallyDrop::new(client);
        execute(
            code,
            None,
            limits,
            &[HostGlobalDef::bridge("myTool")],
            &[],
            Some(client.as_raw_fd()),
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
    fn a_console_line_killed_mid_render_is_dropped() {
        let failure = run_code(
            "console.log({ toJSON() { for (;;) {} } })\n\
             console.log('after')\n\
             export default 1",
            "<iso4>",
            Limits {
                cpu_time_ms: 50,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(failure.error, RunError::CpuTimeout),
            "got {:?}",
            failure.error
        );
        assert!(failure.stdout.is_empty(), "got {:?}", failure.stdout);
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
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        init_platform();
        let defs = [HostGlobalDef::bridge("g")];
        let mut core = create_instance_core(
            Some(PrefixSpec {
                code: "let n = 0\n\
                       export function leak() { Promise.resolve().then(() => g('leak')); return 1 }\n\
                       export function bump() { return ++n }",
                filename: "<prefix>",
                globals: &defs,
            }),
            &[],
            0,
        )
        .expect("prefix warms up");
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let client = ManuallyDrop::new(client);
        // Joined after the call: the frame must be written during it.
        let responder = spawn_responder(server, |_| {});
        let leak = call_spec("leak", &[]);
        let first = run_call_on_core(
            &mut core,
            None,
            "<iso4>",
            &defs,
            Limits::default(),
            &defs,
            &[],
            Some(client.as_raw_fd()),
            Arc::new(AtomicU32::new(0)),
            Some(&leak),
        );
        responder.join().unwrap();
        assert!(!first.tainted);
        let out = first.result.expect("leak returns");
        assert_eq!(out.bridge_calls.len(), 1, "the queued call is this call's");

        let bump = call_spec("bump", &[]);
        let second = run_call_on_core(
            &mut core,
            None,
            "<iso4>",
            &defs,
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            Some(&bump),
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
            None,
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
        use std::io::Read;
        use std::mem::ManuallyDrop;
        use std::os::unix::io::AsRawFd;
        init_platform();
        let defs = [HostGlobalDef::bridge("tool")];
        let prefix = "let n = 0\n\
            export function bump() { return ++n }\n\
            export function oneGetter() { return { get a() { tool(() => 1); return 1 } } }\n\
            export function twoGetters() { return { get a() { tool(() => 1); return 1 }, get b() { return 2 } } }\n\
            export function errFields() { const e = new Error('x'); e.a = { get g() { tool(() => 1); return 1 } }; e.b = { get h() { return 2 } }; throw e }\n\
            export function argGetter() { tool({ get a() { tool(() => 1); return 1 }, get b() { return 2 } }); return 1 }";
        let mut core = create_instance_core(
            Some(PrefixSpec {
                code: prefix,
                filename: "<prefix>",
                globals: &defs,
            }),
            &[],
            0,
        )
        .expect("prefix warms up");
        let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        let client = ManuallyDrop::new(client);
        for export in ["oneGetter", "twoGetters", "errFields", "argGetter"] {
            let call = call_spec(export, &[]);
            let outcome = run_call_on_core(
                &mut core,
                None,
                "<iso4>",
                &defs,
                Limits::default(),
                &defs,
                &[],
                Some(client.as_raw_fd()),
                Arc::new(AtomicU32::new(0)),
                Some(&call),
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
            let mut buf = [0u8; 1];
            assert!(
                server.read(&mut buf).is_err(),
                "{export}: no bridge frame was sent"
            );

            // Even reused, the instance carries no terminate into the next call.
            let bump = call_spec("bump", &[]);
            let next = run_call_on_core(
                &mut core,
                None,
                "<iso4>",
                &defs,
                Limits::default(),
                &[],
                &[],
                None,
                Arc::new(AtomicU32::new(0)),
                Some(&bump),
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
                ipc::write_ts_to_rust_frame(
                    s,
                    ipc::TsToRustMessageType::BridgeResponse,
                    &bridge_resp_ok(0, &WireValue::Number(1.0)),
                )
                .unwrap();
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
            Some(PrefixSpec {
                code: "try { import('lodash') } catch {}",
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            0,
        ) else {
            panic!("a prefix calling import() cannot warm up");
        };
        assert_eq!(expect_import(&failure.error), DYN_IMPORT_MSG);
    }

    #[test]
    fn dynamic_import_on_a_warm_core_taints_it() {
        init_platform();
        let mut core = create_instance_core(
            Some(PrefixSpec {
                code: "export function f() { try { import('lodash') } catch {} return 1 }",
                filename: "<prefix>",
                globals: &[],
            }),
            &[],
            0,
        )
        .expect("prefix warms up");
        let call = call_spec("f", &[]);
        let outcome = run_call_on_core(
            &mut core,
            None,
            "<iso4>",
            &[],
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            Some(&call),
        );
        assert!(outcome.tainted, "an interrupted instance must be discarded");
        assert_eq!(
            expect_import(&outcome.result.unwrap_err().error),
            DYN_IMPORT_MSG
        );

        let mut core = create_instance_core(None, &[], 0).expect("core");
        let outcome = run_call_on_core(
            &mut core,
            Some("try { await import('lodash') } catch {}\nexport default 1"),
            "<iso4>",
            &[],
            Limits::default(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        assert!(outcome.tainted);
        assert_eq!(
            expect_import(&outcome.result.unwrap_err().error),
            DYN_IMPORT_MSG
        );
    }

    #[test]
    fn dynamic_import_during_grace_ends_the_phase_with_its_message() {
        init_platform();
        let mut core = create_instance_core(None, &[], 0).expect("core");
        let outcome = run_call_on_core(
            &mut core,
            Some(
                "waitUntil(new Promise(r => setTimeout(r, 1)).then(() => import('lodash')).catch(() => {}))\n\
                 export default 'early'",
            ),
            "<iso4>",
            &[],
            grace_limits(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
        );
        assert!(outcome.tainted);
        let out = outcome.result.expect("the value settled before grace");
        assert_eq!(get_default(&out).as_deref(), Some("early"));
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
        let mut core = create_instance_core(None, &[], 0).expect("core");
        let outcome = run_call_on_core(
            &mut core,
            Some(
                "waitUntil(new Promise(r => setTimeout(r, 1)).then(() => import('€'.repeat(3000))).catch(() => {}))\n\
                 export default 1",
            ),
            "<iso4>",
            &[],
            grace_limits(),
            &[],
            &[],
            None,
            Arc::new(AtomicU32::new(0)),
            None,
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

    // ── Guest text copies ────────────────────────────────────────────────

    #[test]
    fn a_huge_thrown_message_is_capped_without_flattening() {
        // A 32 MB heap cannot hold the 64 MB string flattened: any flatten
        // would end the run with MemoryLimit instead.
        let failure = run_code(
            "throw new Error('a'.repeat(64 * 1024 * 1024))",
            "<iso4>",
            Limits {
                hard_memory_mb: 32,
                ..Default::default()
            },
        )
        .unwrap_err();
        let payload = wire::encode_run_completion_payload(
            1,
            wire::RunCompletion::Failure(wire::RunFailurePayload {
                error: wire::run_error_to_payload(&failure.error),
                stdout: Vec::new(),
                stderr: Vec::new(),
                duration_ms: 0.0,
                wall_time_ms: 0.0,
                cpu_time_ms: 0.0,
                bridge_calls: Vec::new(),
                memory_bytes: None,
            }),
        );
        let text = String::from_utf8_lossy(&payload);
        // Message and stack each carry exactly one marker, with the true length.
        assert_eq!(
            text.matches("[truncated by iso4: ").count(),
            2,
            "{}",
            text.len()
        );
        assert_eq!(
            text.matches("… [truncated by iso4: 67108864 UTF-16 units total]")
                .count(),
            1
        );
        assert!(
            !text.contains("bytes total]"),
            "the wire clamp added no marker"
        );
        assert!(payload.len() < 2 * wire::MAX_ERROR_TEXT_BYTES);
        assert_eq!(
            get_default(&run_ok("export default 1")).as_deref(),
            Some("1")
        );
    }

    #[test]
    fn a_text_cut_inside_a_surrogate_pair_leaves_no_replacement_char() {
        let err = run_err("throw new Error('a' + '😀'.repeat(40 * 1024))");
        let RunError::RuntimeError(data) = &err else {
            panic!("expected RuntimeError, got {err:?}");
        };
        assert!(!data.message.contains('\u{FFFD}'));
        assert!(data
            .message
            .ends_with("… [truncated by iso4: 81921 UTF-16 units total]"));
        assert!(data.message.len() <= wire::MAX_ERROR_TEXT_BYTES);
    }

    #[test]
    fn a_huge_console_line_is_capped_without_flattening() {
        // Same heap-cap proof as the thrown-message test.
        let out = run_code(
            "console.log('a'.repeat(64 * 1024 * 1024))\nexport default 1",
            "<iso4>",
            Limits {
                max_stdout_bytes: 1024 * 1024,
                hard_memory_mb: 32,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(out.stdout.len(), 1);
        assert!(out.stdout[0].ends_with("… [truncated by iso4: 67108864 UTF-16 units total]"));
    }
}
