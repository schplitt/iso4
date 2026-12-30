//! The engine as a frontend sees it: one [`Engine`] per process owns the
//! prefix store and the warm registry. It answers through the caller's
//! [`HostLink`] and never sees a frame.
#![expect(
    clippy::expect_used,
    reason = "not yet reworked: expect() still stands in for returned errors"
)]

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::container;
use crate::errors;
use crate::link::{HostLink, Inbound, Observer, Outbound};
use crate::prefix::{validate_global_rebinds, validate_import_rebinds, PrefixData, PrefixEntry};
use crate::types;
use crate::v8 as sandbox;
use crate::warm;

/// Per-run trace lines (`Run`/`PrefixRun` received / succeeded / failed) are
/// off by default: two stderr lines per run cost 2-4 % of a hot
/// `prefix.call()`. `ISO4_V8_TRACE=1` turns them on.
#[doc(hidden)]
pub fn trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        matches!(
            std::env::var("ISO4_V8_TRACE").as_deref(),
            Ok("1") | Ok("true")
        )
    })
}

/// [`log!`](crate::log!) gated on [`trace_enabled`]; arguments are only evaluated when
/// tracing is on.
#[macro_export]
macro_rules! trace {
    ($($arg:tt)*) => {
        if $crate::trace_enabled() {
            $crate::log!($($arg)*);
        }
    };
}

/// What a frontend hands every run it starts.
pub struct Caller {
    pub link: Arc<dyn HostLink>,
    pub observer: Arc<dyn Observer>,
    /// Bridge call ids, unique across all of this caller's runs.
    pub call_ids: Arc<AtomicU32>,
    /// The key host-type descriptors from this caller must carry.
    pub brand_key: String,
}

/// A run refused before it started: nothing ran, nothing is held.
#[derive(Debug)]
pub enum Refusal {
    /// The memory admission line.
    Capacity(String),
    /// The cores are full; the message says why.
    CapacityCpu(String),
    /// No such prefix here: never prepared, disposed, or prepared with another hash.
    PrefixUnknown(String),
    /// The prefix's cold start failed; `cause` is that failure.
    PrefixBroken {
        prefix_id: String,
        cause: Arc<types::RunErrorPayload>,
    },
    /// A rebind the prefix did not declare, or of a frozen binding.
    Binding(sandbox::RunError),
    /// The runtime could not start the run, or the caller erred (a duplicate run id).
    Internal(String),
}

impl Refusal {
    pub fn to_payload(&self) -> types::RunErrorPayload {
        let plain = |code: &str, message: String, cause| types::RunErrorPayload {
            code: code.to_string(),
            name: "Error".to_string(),
            message,
            stack: None,
            fields: None,
            reset: None,
            prefix_stage: false,
            cause,
        };
        match self {
            Refusal::Capacity(refusal) => sandbox::RunError::Capacity(refusal.clone()).to_payload(),
            Refusal::CapacityCpu(refusal) => {
                sandbox::RunError::CapacityCpu(refusal.clone()).to_payload()
            }
            Refusal::Internal(detail) => sandbox::RunError::Internal(detail.clone()).to_payload(),
            Refusal::Binding(error) => error.to_payload(),
            Refusal::PrefixUnknown(prefix_id) => plain(
                "ERR_PREFIX_UNKNOWN",
                format!("prefix '{prefix_id}' is unknown to the runtime: never prepared, disposed, or prepared with other code"),
                None,
            ),
            Refusal::PrefixBroken { prefix_id, cause } => plain(
                "ERR_PREFIX_BROKEN",
                format!(
                    "prefix '{prefix_id}' is broken: its cold start failed with {}: {}",
                    cause.code, cause.message
                ),
                Some(Arc::clone(cause)),
            ),
        }
    }
}

/// A frontend's own admission check, asked after the engine's CPU and memory
/// lines passed for a fresh run. Called under the warm registry's lock: it
/// must not block or call into the engine.
pub trait Admission: Send + Sync + std::fmt::Debug {
    /// `Err` refuses the run with that refusal, normally
    /// [`Refusal::Capacity`] or [`Refusal::CapacityCpu`]; nothing ran. A
    /// refused further spawn joins an existing instance instead, asked again
    /// as [`AskKind::Join`].
    fn admit(&self, ask: &Ask) -> Result<(), Refusal>;
}

/// One fresh run as [`Admission::admit`] sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ask {
    pub kind: AskKind,
    /// The memory cap of the isolate the run would start, or of the
    /// instance it joins or reuses; 0 = uncapped.
    pub cap_bytes: u64,
    /// The caps of isolates this engine admitted that are still starting:
    /// a one-off until its first turn ends, an instance until its prefix is
    /// evaluated. Part of it may already show in resident memory.
    pub starting_bytes: u64,
}

/// What a fresh run needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskKind {
    /// A one-off run: a new isolate.
    OneOff,
    /// A prefix call that starts a new warm instance.
    Spawn,
    /// A prefix call that joins an instance with runs in flight.
    Join,
    /// A prefix call on an idle instance.
    Reuse,
}

/// A started run as its frontend holds it: where the run's inbound
/// messages go. Handed to `register` before the run can receive anything;
/// deliver only after `run`/`prefix_run` returned `Ok`, and drop it on `Err`.
#[derive(Clone)]
pub struct RunHandle {
    token: u64,
    run_id: u32,
    events: Events,
    /// The owning instance guard's cross-thread face, filled once the
    /// isolate exists; the mid-turn target of a hard Terminate.
    ctl: sandbox::CtlSlot,
    /// The run's heap lines: the one-off's own, or its prefix's.
    pub heap: types::HeapLimits,
}

/// Where a run's inbound messages go.
#[derive(Clone)]
enum Events {
    /// A one-off's private channel; a send wakes the parked run.
    Oneoff(sandbox::OneoffSender),
    /// The warm instance's shared channel.
    Instance(sandbox::RunEventSender),
}

impl RunHandle {
    /// Send one message to the run; dropped if the run has finished. A hard
    /// Terminate kills the run's turn if it is executing right now;
    /// otherwise it is delivered like any message and abandons the run at
    /// its next turn boundary.
    pub fn deliver(&self, msg: Inbound) {
        if let Inbound::Terminate {
            mode: types::TerminateMode::Hard,
        } = msg
        {
            if let Some(ctl) = &*self.ctl.lock().unwrap_or_else(|p| p.into_inner()) {
                if ctl.abort_executing(self.token) {
                    crate::log!(
                        "[iso4-v8] hard Terminate for run {} landed mid-turn — terminating",
                        self.run_id
                    );
                    return;
                }
            }
        }
        let event = sandbox::RoutedEvent::new(self.token, sandbox::RunEvent::Host(msg));
        match &self.events {
            Events::Oneoff(tx) => tx.send(event),
            Events::Instance(tx) => {
                tx.send(event).ok();
            }
        }
    }
}

/// Process-wide settings for [`Engine::start`]. `Default` holds every default.
#[derive(Clone, Debug)]
pub struct EngineOptions {
    /// `None` = the machine's count. Sizes V8's thread pool and the per-prefix ceiling.
    pub cores: Option<NonZeroUsize>,
    /// Called from a dying process on a fatal V8 error; `None` = V8 prints its own.
    pub on_fatal: Option<sandbox::FatalHook>,
    /// The mark the warm registry sheds against (this process's RSS). `None`
    /// derives 80% of (container limit − host reserve), at least 64 MB; `Some(0)` is refused.
    pub warm_budget_bytes: Option<u64>,
    /// The isolate admission line.
    pub admission_line: AdmissionLine,
    /// What the container limit owes the host before [`AdmissionLine::Auto`] is drawn.
    pub host_reserve_bytes: u64,
    /// Idle seconds before an instance settles its heap once; 0 = off.
    pub idle_settle_secs: u64,
    /// Hold one idle isolate for the process's life, so V8's shared read-only
    /// heap is not rebuilt when the last run isolate dies.
    pub keep_read_only_heap: bool,
    /// Fresh runs (one-offs, new instances, calls joining or reusing an
    /// instance) that may wait for their first turn on a core before new ones
    /// get `ERR_CAPACITY_CPU`. `None` = [`sandbox::MAX_WAITING`] (1024).
    pub max_waiting: Option<NonZeroUsize>,
    /// Asked for every fresh run after the engine's own lines; `None` = none.
    pub admission: Option<Arc<dyn Admission>>,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            cores: None,
            on_fatal: None,
            warm_budget_bytes: None,
            admission_line: AdmissionLine::Auto,
            host_reserve_bytes: container::DEFAULT_HOST_RESERVE_BYTES,
            idle_settle_secs: 0,
            keep_read_only_heap: true,
            max_waiting: None,
            admission: None,
        }
    }
}

/// Where isolate admission stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionLine {
    /// 90% of (container limit - host reserve); off when no limit is readable.
    Auto,
    /// No line.
    Off,
    /// This many bytes.
    Bytes(u64),
}

/// Why [`Engine::preload`] or [`Preloaded::start`] refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StartError {
    /// `start` already ran in this process, or V8 was started before it.
    AlreadyStarted,
    /// This process's resident memory is not readable, with or without a
    /// warm budget; also when no memory total is readable to derive one.
    NoMemoryMeter,
    /// `warm_budget_bytes` is `Some(0)`.
    NoWarmBudget,
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::AlreadyStarted => "the engine was already started in this process",
            Self::NoMemoryMeter => {
                "cannot read this process's resident memory (/proc/self/statm). Mount /proc."
            }
            Self::NoWarmBudget => {
                "a warm budget of 0 bytes is refused; leave it unset to derive one"
            }
        })
    }
}

impl std::error::Error for StartError {}

/// The memory lines an engine runs under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capacity {
    /// The container's memory limit, `min(cgroup limit, host total)`; `None` when unreadable.
    pub container_limit_bytes: Option<u64>,
    /// Where the limit was read from ("cgroup v2", "cgroup v1", "host total").
    pub limit_source: Option<&'static str>,
    pub host_reserve_bytes: u64,
    /// 0 = no line.
    pub admission_line_bytes: u64,
}

/// One stored prefix, as [`Engine::list_prefixes`] reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrefixInfo {
    pub id: String,
    pub hash: [u8; 16],
    pub heap: types::HeapLimits,
    pub broken: bool,
}

/// One per process. A prefix prepared through any caller is visible to all
/// of them, so the host pool can route any run to any connection. A caller
/// starts its runs from one thread.
pub struct Engine {
    prefixes: Mutex<HashMap<String, PrefixEntry>>,
    /// Numeric prefix aliases for the crash line; ids come from the host.
    next_alias: AtomicU64,
    /// Every prefix run is served by a resident instance from here; one-off
    /// runs share its slot accounting.
    warm: warm::WarmRegistry,
    admission_line_bytes: u64,
    /// The core loops one-off runs take turns on; the process's own unless a
    /// test set others.
    loops: OnceLock<Arc<sandbox::Loops>>,
}

/// What [`Engine::preload`] read; [`Preloaded::start`] starts the engine.
#[derive(Debug)]
pub struct Preloaded {
    options: EngineOptions,
    warm_budget_bytes: u64,
}

impl Engine {
    /// [`Engine::preload`], then [`Preloaded::start`]; fails as `preload` does.
    pub fn start(options: EngineOptions) -> Result<Engine, StartError> {
        Self::preload(options)?.start()
    }

    /// Reads the RSS file, the container limit, the host total and the core count, and starts
    /// no thread: a caller can lock the filesystem before [`Preloaded::start`].
    /// Fails with [`StartError::NoMemoryMeter`] without a readable RSS, whatever
    /// the budget, and with [`StartError::NoWarmBudget`] for `Some(0)`.
    pub fn preload(options: EngineOptions) -> Result<Preloaded, StartError> {
        // No readable RSS means no memory lines (DESIGN.md §13.2.1).
        // On Linux, a successful read keeps the statm fd open.
        if crate::rss::process_rss_bytes().is_none() {
            return Err(StartError::NoMemoryMeter);
        }
        if options.warm_budget_bytes == Some(0) {
            return Err(StartError::NoWarmBudget);
        }
        // Read the core count and the limit (both cached) before a file lock hides them.
        sandbox::core_count();
        let warm_budget_bytes = match (options.warm_budget_bytes, container::limit_bytes()) {
            (Some(n), _) => n,
            // No limit and no machine total: on Linux, no readable /proc/meminfo.
            (None, None) => return Err(StartError::NoMemoryMeter),
            (None, Some(limit)) => {
                let reserve = options.host_reserve_bytes;
                let (bytes, floored) = container::default_budget_bytes(limit, reserve);
                if floored {
                    crate::log!(
                        "[iso4-v8] memory limit ({} MB) leaves no room for a warm budget after \
                         the {} MB host reserve; flooring the budget at 64 MB (expect aggressive eviction)",
                        limit / (1024 * 1024),
                        reserve / (1024 * 1024)
                    );
                }
                bytes
            }
        };
        Ok(Preloaded {
            options,
            warm_budget_bytes,
        })
    }
}

impl Preloaded {
    /// Once per process: stores the settings, starts V8, parks the keeper
    /// isolate, runs the blob probe and seeds the slot allowance.
    pub fn start(self) -> Result<Engine, StartError> {
        let options = self.options;
        let budget = self.warm_budget_bytes;

        // Decided inside V8's one start, so a lazy start on another thread
        // cannot slip in between.
        let started = sandbox::init_platform_with(|| {
            if let Some(hook) = options.on_fatal {
                sandbox::set_fatal_hook(hook);
            }
            if let Some(n) = options.cores {
                sandbox::set_cores(n);
            }
            if let Some(n) = options.max_waiting {
                sandbox::set_max_waiting(n);
            }
            container::set_host_reserve_bytes(options.host_reserve_bytes);
            sandbox::set_idle_settle_secs(options.idle_settle_secs);
        });
        if !started {
            return Err(StartError::AlreadyStarted);
        }
        // A bare isolate parked for the process's life: V8 frees the shared
        // read-only heap with the last isolate (DESIGN.md §11.6). Never dropped.
        if options.keep_read_only_heap {
            let (keeper_ready, keeper_up) = std::sync::mpsc::channel::<()>();
            std::thread::Builder::new()
                .name("iso4-keeper".to_string())
                .spawn(move || {
                    let _keeper = ::v8::Isolate::new(crate::snapshot::create_params());
                    keeper_ready.send(()).ok();
                    loop {
                        std::thread::park();
                    }
                })
                .expect("spawn keeper thread");
            keeper_up.recv().expect("keeper isolate created");
        }
        // The handshake then compares bytes: no isolate per connection.
        crate::blob::probe();
        // Cold start: one run per core until a completed run reports its shape.
        warm::seed_slot_allowance(sandbox::core_count());

        let line = match options.admission_line {
            AdmissionLine::Auto => container::admission_line_bytes(),
            AdmissionLine::Off => 0,
            AdmissionLine::Bytes(n) => n,
        };
        let mut engine = Engine::new(budget, line);
        if options.admission_line == AdmissionLine::Auto {
            engine.warm = engine.warm.with_derived_line();
        }
        engine.warm = engine.warm.with_admission(options.admission);
        // The loop threads start after V8, as the Locker requires. A failed
        // start is retried by the next run, which is refused if it fails again.
        match sandbox::core_loops() {
            Ok(loops) => {
                engine.loops.set(loops).ok();
            }
            Err(e) => crate::log!("[iso4-v8] {e}"),
        }
        Ok(engine)
    }
}

impl Engine {
    /// [`Engine::new`] on its own loops (tests).
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_loops(
        warm_budget_bytes: u64,
        hard_line_bytes: u64,
        loops: Arc<sandbox::Loops>,
    ) -> Self {
        let engine = Self::new(warm_budget_bytes, hard_line_bytes);
        engine.loops.set(loops).ok();
        engine
    }

    /// The core loops, started on first use; a failed start refuses the run.
    fn loops(&self) -> Result<&Arc<sandbox::Loops>, Refusal> {
        if let Some(loops) = self.loops.get() {
            return Ok(loops);
        }
        let loops = sandbox::core_loops().map_err(|e| {
            crate::log!("[iso4-v8] {e}");
            Refusal::Internal(e)
        })?;
        Ok(self.loops.get_or_init(|| loops))
    }

    /// For tests that start V8 lazily (`testing::engine`).
    pub(crate) fn new(warm_budget_bytes: u64, hard_line_bytes: u64) -> Self {
        Self {
            prefixes: Mutex::new(HashMap::new()),
            next_alias: AtomicU64::new(0),
            warm: warm::WarmRegistry::new(warm_budget_bytes, hard_line_bytes),
            admission_line_bytes: hard_line_bytes,
            loops: OnceLock::new(),
        }
    }

    /// The loop threads in a turn now, for a hang check: a turn older than its
    /// `wall_cap` plus a margin is stuck. Idle threads are not listed.
    /// For the server crate; not a stable API.
    #[doc(hidden)]
    pub fn turn_stamps(&self) -> Vec<sandbox::TurnStamp> {
        self.loops.get().map_or_else(Vec::new, |l| l.turn_stamps())
    }

    /// Memory, isolates and runs now. It waits on no loop thread's turn.
    /// For the server crate; not a stable API.
    #[doc(hidden)]
    pub fn load(&self) -> warm::ChildLoad {
        self.warm.load()
    }

    /// The runs in flight, background work included.
    /// For the server crate; not a stable API.
    #[doc(hidden)]
    pub fn running(&self) -> usize {
        self.warm.running()
    }

    /// The container limit, host reserve and admission line in force.
    pub fn capacity(&self) -> Capacity {
        let limit = container::limit_info();
        Capacity {
            container_limit_bytes: limit.map(|(bytes, _)| bytes),
            limit_source: limit.map(|(_, source)| source),
            host_reserve_bytes: container::host_reserve_bytes(),
            admission_line_bytes: self.admission_line_bytes,
        }
    }

    /// Runs the host may keep in flight now; 0 = no opinion yet. Process-wide:
    /// one engine per process.
    pub fn slot_allowance(&self) -> u32 {
        warm::slot_allowance()
    }

    /// Answer a run refused before it started: one bare failure on the caller's
    /// link. Touches no route, so a refused duplicate id leaves the live run alone.
    pub fn refuse(&self, caller: &Caller, run_id: u32, refusal: Refusal) {
        let completion =
            types::RunCompletion::Failure(types::RunFailurePayload::bare(refusal.to_payload()));
        sandbox::send_completion(&*caller.link, run_id, Outbound::Result { completion });
    }

    /// Store a prefix under the host's `prefix_id`. Nothing is evaluated: a
    /// broken prefix fails its first run instead. `heap` applies to every
    /// run; every run must carry `hash`. A held id with the same hash and
    /// heap is the same prefix; otherwise `PrefixIdTaken`.
    #[allow(
        clippy::too_many_arguments,
        reason = "the prefix's parts, as the wire carries them"
    )]
    pub fn prepare(
        &self,
        prefix_id: String,
        code: String,
        filename: Option<String>,
        heap: types::HeapLimits,
        globals: Vec<types::HostGlobalDef>,
        imports: Vec<types::ImportBinding>,
        hash: [u8; 16],
    ) -> Result<(), sandbox::RunError> {
        // Only bridge stubs are rebindable per run; value globals and shim
        // wrappers are replayed from the stored defs.
        let declared_globals: Vec<String> = globals
            .iter()
            .filter_map(|g| g.bridge_stub_name().map(str::to_string))
            .collect();
        let mut store = self.prefixes.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(held) = store.get(&prefix_id) {
            let (held_hash, held_heap, broken) = match held {
                PrefixEntry::Ready(data) => (data.hash, data.heap, false),
                PrefixEntry::Broken { hash, heap, .. } => (*hash, *heap, true),
            };
            let taken = if held_hash != hash {
                Some(format!("prefix id \"{prefix_id}\" is held with other code"))
            } else if held_heap != heap {
                let limits = |h: types::HeapLimits| {
                    let mut s = format!("memoryMb {}", h.soft_memory_mb);
                    if held_heap.hard_memory_mb != heap.hard_memory_mb {
                        s += &format!(", hardMemoryMb {}", h.hard_memory_mb);
                    }
                    s
                };
                Some(format!(
                    "prefix id \"{prefix_id}\" is held with other memory limits (held: {}, asked: {})",
                    limits(held_heap),
                    limits(heap),
                ))
            } else {
                None
            };
            match taken {
                Some(message) => {
                    drop(store);
                    crate::log!(
                        "[iso4-v8] Precompile — ERR_PREFIX_ID_TAKEN: prefix_id={prefix_id:?}"
                    );
                    return Err(sandbox::RunError::PrefixIdTaken(message));
                }
                None if !broken => {
                    drop(store);
                    crate::log!("[iso4-v8] prefix already held — prefix_id={prefix_id:?}");
                    return Ok(());
                }
                // A broken prefix with the same code gets a fresh attempt under a new alias.
                None => {}
            }
        }
        let alias = self.next_alias.fetch_add(1, Ordering::Relaxed);
        crate::log!(
            "[iso4-v8] prefix stored — prefix_id={prefix_id:?} alias={alias} \
             ({} source bytes, {} declared globals, {} declared imports)",
            code.len(),
            declared_globals.len(),
            imports.len(),
        );
        store.insert(
            prefix_id,
            PrefixEntry::Ready(Arc::new(PrefixData {
                id: alias,
                code,
                filename,
                hash,
                heap,
                globals,
                declared_globals,
                declared_imports: imports,
                code_cache: OnceLock::new(),
            })),
        );
        Ok(())
    }

    /// Forget a prefix and drop its idle instances. Busy instances finish
    /// their runs and are dropped instead of pooled; returns how many, and
    /// the runs on them.
    pub fn dispose_prefix(&self, prefix_id: &str) -> (usize, usize) {
        // The store lock spans the warm dispose so it is atomic with a
        // concurrent release's aliveness check (lock order prefixes → warm).
        let (existed, busy) = {
            let mut store = self.prefixes.lock().unwrap_or_else(|p| p.into_inner());
            let existed = store.remove(prefix_id).is_some();
            (existed, self.warm.dispose_prefix(prefix_id))
        };
        crate::log!(
            "[iso4-v8] DisposePrefix prefix_id={prefix_id:?} (existed={existed}, busy={busy:?})"
        );
        busy
    }

    /// Forget `prefix_id` if it holds `hash`, as `dispose_prefix` does:
    /// calls already admitted finish, later ones get `ERR_PREFIX_UNKNOWN`.
    /// Returns whether it did.
    pub fn revoke_prefix(&self, prefix_id: &str, hash: &[u8; 16]) -> bool {
        let mut store = self.prefixes.lock().unwrap_or_else(|p| p.into_inner());
        let held = match store.get(prefix_id) {
            Some(PrefixEntry::Ready(data)) => data.hash == *hash,
            Some(PrefixEntry::Broken { hash: h, .. }) => h == hash,
            None => false,
        };
        if held {
            store.remove(prefix_id);
            self.warm.dispose_prefix(prefix_id);
        }
        held
    }

    pub fn stats(&self) -> warm::RegistryStats {
        self.warm.stats()
    }

    /// Every stored prefix, sorted by id: a copy taken under the store lock.
    pub fn list_prefixes(&self) -> Vec<PrefixInfo> {
        let mut list: Vec<PrefixInfo> = {
            let store = self.prefixes.lock().unwrap_or_else(|p| p.into_inner());
            store
                .iter()
                .map(|(id, entry)| {
                    let (hash, heap, broken) = match entry {
                        PrefixEntry::Ready(data) => (data.hash, data.heap, false),
                        PrefixEntry::Broken { hash, heap, .. } => (*hash, *heap, true),
                    };
                    PrefixInfo {
                        id: id.clone(),
                        hash,
                        heap,
                        broken,
                    }
                })
                .collect()
        };
        list.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        list
    }

    /// A one-off run: a fresh isolate taking turns on the core loops. The
    /// answer goes out on the caller's link.
    pub fn run(
        self: &Arc<Self>,
        req: types::RunRequest,
        caller: &Caller,
        register: &mut dyn FnMut(RunHandle),
    ) -> Result<(), Refusal> {
        trace!(
            "[iso4-v8] Run {} received ({} code bytes, {} globals, call={})",
            req.run_id,
            req.code.len(),
            req.globals.len(),
            req.call
                .as_ref()
                .map(|c| c.export_path.as_str())
                .unwrap_or("-"),
        );
        let run_id = req.run_id;
        let ticket = self.loops()?.reserve().map_err(Refusal::CapacityCpu)?;
        let run_cap_bytes = u64::from(req.heap.hard_memory_mb) * 1024 * 1024;
        let starting = self.warm.reserve_oneoff(run_cap_bytes)?;

        let token = sandbox::alloc_run_token();
        let ctl = sandbox::CtlSlot::default();
        let (events_tx, events) = sandbox::oneoff_channel();
        register(RunHandle {
            token,
            run_id,
            events: Events::Oneoff(events_tx),
            ctl: Arc::clone(&ctl),
            heap: req.heap,
        });

        let engine = Arc::clone(self);
        let link = Arc::clone(&caller.link);
        let on_done: sandbox::OnDone = Box::new(move |result, memory_bytes, torn_down| {
            match &result {
                Ok(output) => {
                    trace!("[iso4-v8] run succeeded in {:.3}ms", output.duration_ms)
                }
                Err(failure) => trace!(
                    "[iso4-v8] run failed in {:.3}ms: {:?}",
                    failure.duration_ms,
                    failure.error
                ),
            }
            let (wall_time_ms, cpu_time_ms) = match &result {
                Ok(output) => (output.wall_time_ms, output.cpu_time_ms),
                Err(failure) => (failure.wall_time_ms, failure.cpu_time_ms),
            };
            let failed = result.is_err();
            let release = move || {
                engine
                    .warm
                    .release_oneoff(run_cap_bytes, failed, wall_time_ms, cpu_time_ms)
            };
            let msg = Some(sandbox::completion_message(&result, memory_bytes, false));
            if torn_down {
                sandbox::finish_run(Some(&*link), run_id, msg, release);
                return None;
            }
            // The memory reservation stays until the isolate is gone.
            sandbox::finish_run(Some(&*link), run_id, msg, || {});
            Some(Box::new(release) as sandbox::OnFreed)
        });
        ticket.submit(
            sandbox::OneoffRun::new(
                req.code,
                req.filename.unwrap_or_else(|| "<iso4>".to_string()),
                sandbox::Limits::new(&req.limits, req.heap),
                req.globals,
                req.imports,
                sandbox::RunIo::Channel {
                    events,
                    link: Arc::clone(&caller.link),
                },
                token,
                Arc::clone(&caller.call_ids),
                req.call,
                Some(ctl),
                Arc::clone(&caller.observer),
                Some(sandbox::EpilogueSpec {
                    run_id,
                    report_memory: true,
                }),
                Some(caller.brand_key.clone()),
                on_done,
            )
            .with_starting(starting),
        );
        Ok(())
    }

    /// A call into a prepared prefix, served by a warm instance: reused
    /// idle, joined busy, or spawned. The answer goes out on the caller's
    /// link once the instance is back in the registry.
    pub fn prefix_run(
        self: &Arc<Self>,
        req: types::PrefixRunRequest,
        caller: &Caller,
        register: &mut dyn FnMut(RunHandle),
    ) -> Result<(), Refusal> {
        let run_id = req.run_id;

        // An `Arc` handle: the store lock is held for one refcount bump.
        let entry = self
            .prefixes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&req.prefix_id)
            .and_then(|entry| match entry {
                PrefixEntry::Ready(data) => Some(Ok(Arc::clone(data))),
                PrefixEntry::Broken { hash, cause, .. } if *hash == req.hash => {
                    Some(Err(Arc::clone(cause)))
                }
                PrefixEntry::Broken { .. } => None,
            });
        let prefix_data =
            match entry {
                Some(Ok(data)) if data.hash == req.hash => data,
                Some(Err(cause)) => {
                    crate::log!(
                    "[iso4-v8] PrefixRun {run_id} — ERR_PREFIX_BROKEN: prefix_id={:?} cold start \
                     failed with {}: {}",
                    req.prefix_id, cause.code, cause.message
                );
                    return Err(Refusal::PrefixBroken {
                        prefix_id: req.prefix_id,
                        cause,
                    });
                }
                Some(Ok(_)) | None => {
                    crate::log!(
                        "[iso4-v8] PrefixRun {} — prefix_id={:?} not found with this hash",
                        run_id,
                        req.prefix_id
                    );
                    return Err(Refusal::PrefixUnknown(req.prefix_id));
                }
            };

        // Globals first, then import rebinds; the TS client runs the same
        // checks before sending.
        let violation = validate_global_rebinds(
            &req.globals,
            &prefix_data.declared_globals,
            &prefix_data.globals,
        )
        .err()
        .or_else(|| {
            validate_import_rebinds(&req.import_rebinds, &prefix_data.declared_imports).err()
        });
        if let Some(error) = violation {
            let payload = error.to_payload();
            crate::log!(
                "[iso4-v8] PrefixRun {run_id} — {}: {}",
                payload.code,
                payload.message
            );
            return Err(Refusal::Binding(error));
        }

        trace!(
            "[iso4-v8] PrefixRun {} (prefix_id={:?}, {} globals, {} imports, call={})",
            run_id,
            req.prefix_id,
            req.globals.len(),
            prefix_data.declared_imports.len(),
            req.call.export_path,
        );

        let token = sandbox::alloc_run_token();
        let ctl = sandbox::CtlSlot::default();

        // Cold = shedding with no instance; Refused = the admission line, or a
        // join at the budget; Denied = the frontend's check.
        let loops = self.loops()?;
        // The CPU line first: the job holds this place until its first turn,
        // whether it spawns, joins or reuses; a later refusal drops it.
        let ticket = std::cell::Cell::new(Some(loops.reserve().map_err(Refusal::CapacityCpu)?));
        let place = std::cell::Cell::new(None);
        let join = || match ticket.take() {
            Some(ticket) => {
                place.set(Some(ticket));
                true
            }
            None => false,
        };
        let spawn = || {
            if !join() {
                return None;
            }
            Some(warm::spawn_instance(
                loops,
                Arc::clone(&prefix_data),
                prefix_data.heap.hard_memory_mb,
                caller.brand_key.clone(),
            ))
        };
        let caps = warm::HeapCaps {
            soft_bytes: u64::from(prefix_data.heap.soft_memory_mb) * 1024 * 1024,
            hard_bytes: u64::from(prefix_data.heap.hard_memory_mb) * 1024 * 1024,
        };
        enum Taken {
            Pooled(warm::AttachedInstance),
            Cold(warm::InstanceHandle),
        }
        let taken = match self.warm.acquire(
            &req.prefix_id,
            prefix_data.id,
            caps,
            loops.core_free(),
            &spawn,
            &join,
        ) {
            warm::Acquired::Attached(att) => Taken::Pooled(att),
            warm::Acquired::Cold(handle) => Taken::Cold(handle),
            warm::Acquired::Refused(refusal) => return Err(Refusal::Capacity(refusal)),
            warm::Acquired::Denied(refusal) => return Err(refusal),
            // The place was reserved above; `join` hands it over once.
            warm::Acquired::RefusedCpu => {
                return Err(Refusal::Internal("no first-turn place to hand over".into()))
            }
        };
        let msgs_tx = match &taken {
            Taken::Pooled(att) => att.sender(),
            Taken::Cold(handle) => handle.sender(),
        };

        // The job goes out below on this same channel before the frontend
        // can deliver anything: FIFO puts the job first.
        register(RunHandle {
            token,
            run_id,
            events: Events::Instance(msgs_tx.clone()),
            ctl: Arc::clone(&ctl),
            heap: prefix_data.heap,
        });

        // Runs on the instance's loop thread before the completion goes out, so the
        // host's next run on this prefix finds the instance back in the
        // pool. An instance of a since-disposed prefix is dropped, not
        // pooled (lock order prefixes → warm).
        let release: sandbox::ReleaseHook = {
            let engine = Arc::clone(self);
            let prefix_id = req.prefix_id.clone();
            // A reused id may hold a newer prefix by now: act only on this one.
            let alias = prefix_data.id;
            Box::new(move |outcome: sandbox::CallOutcome| {
                // A deterministic cold-start failure marks the prefix broken;
                // a prefix disposed meanwhile stays gone.
                if outcome.prefix_failed {
                    if let Err(failure) = &outcome.result {
                        let mut store = engine.prefixes.lock().unwrap_or_else(|p| p.into_inner());
                        if let Some(PrefixEntry::Ready(data)) =
                            store.get(&prefix_id).filter(|e| is_alias(e, alias))
                        {
                            let (hash, heap) = (data.hash, data.heap);
                            // Stored for the prefix's lifetime: clamp like the
                            // wire does and drop the fields blob it never carries.
                            let raw = failure.error.to_payload();
                            let cause = types::RunErrorPayload {
                                message: errors::clamp_error_text(&raw.message).into_owned(),
                                stack: raw
                                    .stack
                                    .as_deref()
                                    .map(|s| errors::clamp_error_text(s).into_owned()),
                                fields: None,
                                ..raw
                            };
                            crate::log!(
                                "[iso4-v8] prefix_id={prefix_id:?} marked broken: cold start \
                                 failed with {}: {}",
                                cause.code,
                                cause.message
                            );
                            store.insert(
                                prefix_id.clone(),
                                PrefixEntry::Broken {
                                    hash,
                                    heap,
                                    cause: Arc::new(cause),
                                },
                            );
                            // Healthy instances of a broken prefix never serve
                            // again; drop them like a dispose does.
                            engine.warm.dispose_prefix(&prefix_id);
                        }
                    }
                }
                let (wall_time_ms, cpu_time_ms) = match &outcome.result {
                    Ok(output) => (output.wall_time_ms, output.cpu_time_ms),
                    Err(failure) => (failure.wall_time_ms, failure.cpu_time_ms),
                };
                let sampled = outcome.started && !outcome.swept;
                match taken {
                    Taken::Pooled(att) => {
                        let store = engine.prefixes.lock().unwrap_or_else(|p| p.into_inner());
                        let prefix_alive =
                            store.get(&prefix_id).is_some_and(|e| is_alias(e, alias));
                        engine.warm.release_with(
                            &prefix_id,
                            att.id,
                            outcome.tainted,
                            sampled.then_some((outcome.memory_bytes, wall_time_ms, cpu_time_ms)),
                            prefix_alive,
                        );
                    }
                    Taken::Cold(handle) => {
                        // Never pooled: dropping the handle disposes the
                        // instance; give back the one-off slot.
                        drop(handle);
                        engine.warm.release_oneoff(
                            caps.hard_bytes,
                            outcome.tainted || !sampled,
                            wall_time_ms,
                            cpu_time_ms,
                        );
                    }
                }
                match &outcome.result {
                    Ok(output) => trace!(
                        "[iso4-v8] PrefixRun {} succeeded in {:.3}ms",
                        run_id,
                        output.duration_ms
                    ),
                    Err(failure) => trace!(
                        "[iso4-v8] PrefixRun {} failed in {:.3}ms: {:?}",
                        run_id,
                        failure.duration_ms,
                        failure.error
                    ),
                }
            })
        };

        let job = Box::new(sandbox::CallJob {
            token,
            limits: sandbox::Limits::new(&req.limits, prefix_data.heap),
            globals: req.globals,
            io: sandbox::RunIo::Instance {
                link: Arc::clone(&caller.link),
            },
            observer: Arc::clone(&caller.observer),
            call_id_counter: Arc::clone(&caller.call_ids),
            call: req.call,
            epilogue: Some(sandbox::EpilogueSpec {
                run_id,
                report_memory: true,
            }),
            release: Some(release),
            announced: false,
            ctl_slot: Some(ctl),
            place: place.take(),
        });

        let msg = sandbox::RoutedEvent::new(token, sandbox::RunEvent::Job(job));
        if let Err(e) = msgs_tx.send(msg) {
            // The instance ended before accepting the job: finish it here,
            // which releases and answers on the caller's link.
            crate::log!("[iso4-v8] PrefixRun {run_id} — instance gone before dispatch");
            if let sandbox::RunEvent::Job(mut job) = e.0.event {
                let link = job.io.link();
                sandbox::finish_job(&mut job, link, sandbox::dead_instance_outcome());
            }
        }
        Ok(())
    }
}

/// The store entry is the live prefix with this alias.
fn is_alias(entry: &PrefixEntry, alias: u64) -> bool {
    matches!(entry, PrefixEntry::Ready(data) if data.id == alias)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::{channel_link, Addr, HostLink, Inbound, LinkError, NoopObserver};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn the_keeper_isolate_is_on_by_default() {
        assert!(EngineOptions::default().keep_read_only_heap);
    }

    #[test]
    fn a_zero_budget_is_refused_before_anything_starts() {
        let options = EngineOptions {
            warm_budget_bytes: Some(0),
            ..EngineOptions::default()
        };
        assert_eq!(
            Engine::preload(options).err(),
            Some(StartError::NoWarmBudget)
        );
    }

    #[test]
    fn an_unset_budget_is_derived_from_the_limit() {
        let preloaded = Engine::preload(EngineOptions::default()).expect("preload");
        let (limit, _) = container::limit_info().expect("a readable limit");
        let reserve = EngineOptions::default().host_reserve_bytes;
        let derived = container::default_budget_bytes(limit, reserve).0;
        assert_eq!(preloaded.warm_budget_bytes, derived);
    }

    #[test]
    fn no_memory_meter_names_the_file_and_the_fix() {
        assert_eq!(
            StartError::NoMemoryMeter.to_string(),
            "cannot read this process's resident memory (/proc/self/statm). Mount /proc."
        );
    }

    #[test]
    fn refuse_sends_one_bare_failure_with_the_refusals_code() {
        let engine = Engine::new(0, 0);
        let (link, host) = channel_link();
        let caller = Caller {
            link,
            observer: Arc::new(NoopObserver),
            call_ids: Arc::new(AtomicU32::new(0)),
            brand_key: String::new(),
        };
        engine.refuse(&caller, 7, Refusal::PrefixUnknown("p1".to_string()));
        let (to, msg) = host.try_recv().expect("one answer");
        assert_eq!(to, Addr::Run(7));
        match msg {
            Outbound::Result {
                completion: types::RunCompletion::Failure(failure),
            } => {
                assert_eq!(failure.error.code, "ERR_PREFIX_UNKNOWN");
                assert!(failure.stdout.is_empty() && failure.bridge_calls.is_empty());
            }
            other => panic!("expected a failure Result, got {other:?}"),
        }
        assert!(host.try_recv().is_err(), "exactly one answer");
    }

    /// Notes what a run tells its link, in order.
    struct NotingLink(crossbeam_channel::Sender<&'static str>);

    impl HostLink for NotingLink {
        fn send(&self, _to: Addr, msg: Outbound) -> Result<(), LinkError> {
            let _ = self.0.send(match msg {
                Outbound::Started => "Started",
                Outbound::Result { .. } => "Result",
                Outbound::RunComplete { .. } => "RunComplete",
                Outbound::BridgeCall { .. } => "BridgeCall",
                _ => "other",
            });
            Ok(())
        }

        fn finished(&self, _to: Addr) {
            let _ = self.0.send("finished");
        }

        fn answered(&self, _to: Addr) {
            let _ = self.0.send("answered");
        }
    }

    #[test]
    fn a_run_is_answered_once_after_its_completion() {
        crate::v8::init_platform();
        let engine = Arc::new(Engine::new(0, 0));
        let (tx, notes) = crossbeam_channel::unbounded();
        let caller = Caller {
            link: Arc::new(NotingLink(tx)),
            observer: Arc::new(NoopObserver),
            call_ids: Arc::new(AtomicU32::new(0)),
            brand_key: String::new(),
        };
        let heard = |wanted: &[&str]| {
            for want in wanted {
                let note = notes.recv_timeout(std::time::Duration::from_secs(30));
                assert_eq!(note.expect("a note"), *want);
            }
        };
        let code = "export const f = () => 1; \
                    export const g = () => { waitUntil(new Promise((r) => setTimeout(r, 20))); return 1 }; \
                    export const h = () => tool()";
        let prepared = engine.prepare(
            "p".to_string(),
            code.to_string(),
            None,
            types::HeapLimits::default(),
            vec![types::HostGlobalDef::bridge("tool")],
            Vec::new(),
            [0; 16],
        );
        prepared.expect("stored");
        let mut calls = 0;
        let mut call = |export: &str| {
            calls += 1;
            let req = types::PrefixRunRequest {
                run_id: calls,
                prefix_id: "p".to_string(),
                hash: [0; 16],
                limits: types::RunLimits::default(),
                globals: vec![types::HostGlobalDef::bridge("tool")],
                import_rebinds: Vec::new(),
                call: types::CallSpec {
                    export_path: export.to_string(),
                    args_blob: crate::testval::to_blob(&crate::testval::TestValue::Array(
                        Vec::new(),
                    )),
                },
            };
            let mut handle = None;
            engine
                .prefix_run(req, &caller, &mut |h| handle = Some(h))
                .expect("admitted");
            handle.expect("registered")
        };
        call("f");
        heard(&["Started", "finished", "Result", "answered"]);
        call("g");
        heard(&["Started", "Result", "finished", "RunComplete", "answered"]);
        let parked = call("h");
        heard(&["Started", "BridgeCall"]);
        parked.deliver(Inbound::ConnectionLost { detail: None });
        heard(&["finished", "Result", "answered"]);

        for lost in [false, true] {
            let req = types::RunRequest {
                run_id: 9,
                code: if lost {
                    "await tool()"
                } else {
                    "export default 1"
                }
                .to_string(),
                filename: None,
                heap: types::HeapLimits::default(),
                limits: types::RunLimits::default(),
                globals: vec![types::HostGlobalDef::bridge("tool")],
                imports: Vec::new(),
                call: None,
            };
            let mut handle = None;
            engine
                .run(req, &caller, &mut |h| handle = Some(h))
                .expect("admitted");
            heard(&["Started"]);
            if lost {
                heard(&["BridgeCall"]);
                let handle = handle.expect("registered");
                handle.deliver(Inbound::ConnectionLost { detail: None });
            }
            heard(&["finished", "Result", "answered"]);
        }
        // The engine still holds the link while a run is taken down.
        drop((parked, caller));
        assert_eq!(
            notes.recv_timeout(std::time::Duration::from_secs(30)),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected),
            "nothing follows"
        );
    }

    #[test]
    fn a_prefix_run_uses_the_cap_set_at_prepare() {
        crate::v8::init_platform();
        let engine = Arc::new(Engine::new(0, 0));
        let (link, host) = channel_link();
        let caller = Caller {
            link,
            observer: Arc::new(NoopObserver),
            call_ids: Arc::new(AtomicU32::new(0)),
            brand_key: String::new(),
        };
        let heap = types::HeapLimits {
            soft_memory_mb: 0,
            hard_memory_mb: 32,
        };
        // `grow` keeps ~64 MB: fits the default cap, not this one.
        let prefix_id = "grow".to_string();
        engine.prepare(
            prefix_id.clone(),
            "export function grow() { const a = []; for (let i = 0; i < 64; i++) a.push(new Array(1 << 17).fill(i)); return a.length }"
                .to_string(),
            None,
            heap,
            Vec::new(),
            Vec::new(),
            [0; 16],
        )
        .expect("stored");
        let req = types::PrefixRunRequest {
            run_id: 1,
            prefix_id,
            hash: [0; 16],
            limits: types::RunLimits::default(),
            globals: Vec::new(),
            import_rebinds: Vec::new(),
            call: types::CallSpec {
                export_path: "grow".to_string(),
                args_blob: crate::testval::to_blob(&crate::testval::TestValue::Array(Vec::new())),
            },
        };
        let mut handle = None;
        engine
            .prefix_run(req, &caller, &mut |h| handle = Some(h))
            .expect("prefix_run refused");
        assert_eq!(handle.expect("registered").heap, heap);
        let (_, msg) = host
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("a result");
        match msg {
            Outbound::Result {
                completion: types::RunCompletion::Failure(failure),
            } => assert_eq!(failure.error.code, "ERR_MEMORY_LIMIT"),
            other => panic!("expected ERR_MEMORY_LIMIT, got {other:?}"),
        }
    }

    #[test]
    fn a_prefix_run_with_another_hash_or_id_is_unknown() {
        let engine = Arc::new(Engine::new(0, 0));
        let (link, _host) = channel_link();
        let caller = Caller {
            link,
            observer: Arc::new(NoopObserver),
            call_ids: Arc::new(AtomicU32::new(0)),
            brand_key: String::new(),
        };
        let prefix_id = "f".to_string();
        engine
            .prepare(
                prefix_id.clone(),
                "export const f = () => 1".to_string(),
                None,
                types::HeapLimits::default(),
                Vec::new(),
                Vec::new(),
                [1; 16],
            )
            .expect("stored");
        for (prefix_id, hash) in [(prefix_id, [2; 16]), ("nope".to_string(), [1; 16])] {
            let req = types::PrefixRunRequest {
                run_id: 1,
                prefix_id: prefix_id.clone(),
                hash,
                limits: types::RunLimits::default(),
                globals: Vec::new(),
                import_rebinds: Vec::new(),
                call: types::CallSpec {
                    export_path: "f".to_string(),
                    args_blob: Vec::new(),
                },
            };
            match engine.prefix_run(req, &caller, &mut |_| panic!("must not register")) {
                Err(Refusal::PrefixUnknown(id)) => assert_eq!(id, prefix_id),
                other => panic!("expected PrefixUnknown, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_broken_prefix_with_another_hash_is_unknown() {
        let engine = Arc::new(Engine::new(0, 0));
        let (link, _host) = channel_link();
        let caller = Caller {
            link,
            observer: Arc::new(NoopObserver),
            call_ids: Arc::new(AtomicU32::new(0)),
            brand_key: String::new(),
        };
        let cause = Refusal::Internal("cold start".to_string()).to_payload();
        engine.prefixes.lock().unwrap().insert(
            "p".to_string(),
            PrefixEntry::Broken {
                hash: [1; 16],
                heap: types::HeapLimits::default(),
                cause: Arc::new(cause),
            },
        );
        let req = |hash| types::PrefixRunRequest {
            run_id: 1,
            prefix_id: "p".to_string(),
            hash,
            limits: types::RunLimits::default(),
            globals: Vec::new(),
            import_rebinds: Vec::new(),
            call: types::CallSpec {
                export_path: "f".to_string(),
                args_blob: Vec::new(),
            },
        };
        let mut no_register = |_| panic!("must not register");
        match engine.prefix_run(req([2; 16]), &caller, &mut no_register) {
            Err(Refusal::PrefixUnknown(id)) => assert_eq!(id, "p"),
            other => panic!("expected PrefixUnknown, got {other:?}"),
        }
        match engine.prefix_run(req([1; 16]), &caller, &mut no_register) {
            Err(Refusal::PrefixBroken { prefix_id, .. }) => assert_eq!(prefix_id, "p"),
            other => panic!("expected PrefixBroken, got {other:?}"),
        }
    }

    fn store(
        engine: &Engine,
        id: &str,
        code: &str,
        heap: types::HeapLimits,
        hash: [u8; 16],
    ) -> Result<(), sandbox::RunError> {
        engine.prepare(
            id.to_string(),
            code.to_string(),
            None,
            heap,
            Vec::new(),
            Vec::new(),
            hash,
        )
    }

    fn alias_of(engine: &Engine, id: &str) -> u64 {
        match engine.prefixes.lock().unwrap().get(id) {
            Some(PrefixEntry::Ready(data)) => data.id,
            _ => panic!("no ready prefix {id}"),
        }
    }

    #[test]
    fn a_held_id_with_the_same_hash_and_heap_is_the_same_prefix() {
        let engine = Engine::new(0, 0);
        let heap = types::HeapLimits::default();
        store(&engine, "p", "export const a = 1", heap, [1; 16]).unwrap();
        let alias = alias_of(&engine, "p");
        store(&engine, "p", "export const a = 1", heap, [1; 16]).unwrap();
        assert_eq!(alias_of(&engine, "p"), alias, "nothing stored again");
    }

    #[test]
    fn a_held_id_with_other_code_or_heap_is_taken() {
        let engine = Engine::new(0, 0);
        let heap = |soft, hard| types::HeapLimits {
            soft_memory_mb: soft,
            hard_memory_mb: hard,
        };
        store(&engine, "p", "export const a = 1", heap(64, 87), [1; 16]).unwrap();
        let taken = |result: Result<(), sandbox::RunError>| match result {
            Err(e) => {
                assert_eq!(e.code(), "ERR_PREFIX_ID_TAKEN");
                e.message()
            }
            Ok(()) => panic!("expected ERR_PREFIX_ID_TAKEN"),
        };
        assert_eq!(
            taken(store(
                &engine,
                "p",
                "export const a = 2",
                heap(64, 87),
                [2; 16]
            )),
            "prefix id \"p\" is held with other code"
        );
        assert_eq!(
            taken(store(&engine, "p", "export const a = 1", heap(128, 87), [1; 16])),
            "prefix id \"p\" is held with other memory limits (held: memoryMb 64, asked: memoryMb 128)"
        );
        assert_eq!(
            taken(store(&engine, "p", "export const a = 1", heap(128, 160), [1; 16])),
            "prefix id \"p\" is held with other memory limits (held: memoryMb 64, hardMemoryMb 87, asked: memoryMb 128, hardMemoryMb 160)"
        );
        assert_eq!(alias_of(&engine, "p"), 0, "the held prefix stays");
    }

    #[test]
    fn a_disposed_id_takes_other_code() {
        let engine = Engine::new(0, 0);
        let heap = types::HeapLimits::default();
        store(&engine, "p", "export const a = 1", heap, [1; 16]).unwrap();
        engine.dispose_prefix("p");
        store(&engine, "p", "export const a = 2", heap, [2; 16]).unwrap();
        assert_eq!(alias_of(&engine, "p"), 1, "a new prefix under the old id");
    }

    #[test]
    fn a_broken_id_with_the_same_code_and_heap_is_rebuilt() {
        let engine = Engine::new(0, 0);
        let heap = types::HeapLimits::default();
        let other_heap = types::HeapLimits {
            soft_memory_mb: 64,
            hard_memory_mb: 87,
        };
        let cause = Refusal::Internal("cold start".to_string()).to_payload();
        let broken = || PrefixEntry::Broken {
            hash: [1; 16],
            heap,
            cause: Arc::new(cause.clone()),
        };
        engine
            .prefixes
            .lock()
            .unwrap()
            .insert("p".to_string(), broken());
        // Other code or other heap lines stay taken, broken or not.
        let other = store(&engine, "p", "export const a = 2", heap, [2; 16]);
        assert!(matches!(other, Err(sandbox::RunError::PrefixIdTaken(_))));
        let other = store(&engine, "p", "export const a = 1", other_heap, [1; 16]);
        assert!(matches!(other, Err(sandbox::RunError::PrefixIdTaken(_))));
        assert!(matches!(
            engine.prefixes.lock().unwrap().get("p"),
            Some(PrefixEntry::Broken { .. })
        ));
        store(&engine, "p", "export const a = 1", heap, [1; 16]).unwrap();
        let alias = alias_of(&engine, "p");
        store(&engine, "p", "export const a = 1", heap, [1; 16]).unwrap();
        assert_eq!(
            alias_of(&engine, "p"),
            alias,
            "a ready prefix is not rebuilt"
        );
    }

    #[test]
    fn a_broken_prefix_is_revoked_only_with_its_hash() {
        let engine = Engine::new(0, 0);
        let hash: [u8; 16] = std::array::from_fn(|i| i as u8);
        let cause = Refusal::Internal("cold start".to_string()).to_payload();
        engine.prefixes.lock().unwrap().insert(
            "p".to_string(),
            PrefixEntry::Broken {
                hash,
                heap: types::HeapLimits::default(),
                cause: Arc::new(cause),
            },
        );
        for at in 0..hash.len() {
            let mut other = hash;
            other[at] ^= 1;
            assert!(!engine.revoke_prefix("p", &other), "byte {at} differs");
            assert_eq!(engine.list_prefixes().len(), 1);
        }
        assert!(engine.revoke_prefix("p", &hash));
        assert!(engine.list_prefixes().is_empty());
    }

    #[test]
    fn list_prefixes_reports_the_store_sorted_by_id() {
        let engine = Engine::new(0, 0);
        assert!(engine.list_prefixes().is_empty());

        let heap = |soft, hard| types::HeapLimits {
            soft_memory_mb: soft,
            hard_memory_mb: hard,
        };
        store(&engine, "b", "export const b = 1", heap(64, 87), [2; 16]).unwrap();
        store(&engine, "a", "export const a = 1", heap(0, 32), [1; 16]).unwrap();
        let cause = Refusal::Internal("cold start".to_string()).to_payload();
        engine.prefixes.lock().unwrap().insert(
            "c".to_string(),
            PrefixEntry::Broken {
                hash: [3; 16],
                heap: heap(128, 160),
                cause: Arc::new(cause),
            },
        );
        let info = |id: &str, hash, heap, broken| PrefixInfo {
            id: id.to_string(),
            hash,
            heap,
            broken,
        };
        assert_eq!(
            engine.list_prefixes(),
            [
                info("a", [1; 16], heap(0, 32), false),
                info("b", [2; 16], heap(64, 87), false),
                info("c", [3; 16], heap(128, 160), true),
            ]
        );

        engine.dispose_prefix("b");
        let ids: Vec<String> = engine.list_prefixes().into_iter().map(|p| p.id).collect();
        assert_eq!(ids, ["a", "c"]);
    }

    // ── ERR_CAPACITY_CPU for prefix runs ───────────────────────────────────

    type Host = crossbeam_channel::Receiver<(Addr, Outbound)>;

    fn new_caller() -> (Caller, Host) {
        let (link, host) = channel_link();
        let caller = Caller {
            link,
            observer: Arc::new(NoopObserver),
            call_ids: Arc::new(AtomicU32::new(0)),
            brand_key: String::new(),
        };
        (caller, host)
    }

    fn recv(host: &Host) -> Outbound {
        host.recv_timeout(std::time::Duration::from_secs(30))
            .expect("a message")
            .1
    }

    fn call_id(host: &Host) -> u32 {
        match recv(host) {
            Outbound::BridgeCall { call_id, .. } => call_id,
            other => panic!("expected a BridgeCall, got {other:?}"),
        }
    }

    /// The error code of a failed Result, or `None` for a success.
    fn result_code(host: &Host) -> Option<String> {
        match recv(host) {
            Outbound::Result {
                completion: types::RunCompletion::Failure(f),
            } => Some(f.error.code),
            Outbound::Result { .. } => None,
            other => panic!("expected a Result, got {other:?}"),
        }
    }

    fn one_off(engine: &Arc<Engine>, run_id: u32, code: &str, cpu_time_ms: u32) -> Host {
        let (caller, host) = new_caller();
        one_off_from(engine, &caller, run_id, code, cpu_time_ms);
        host
    }

    fn one_off_from(
        engine: &Arc<Engine>,
        caller: &Caller,
        run_id: u32,
        code: &str,
        cpu_time_ms: u32,
    ) {
        engine
            .run(
                types::RunRequest {
                    run_id,
                    code: code.to_string(),
                    filename: None,
                    heap: types::HeapLimits::default(),
                    limits: types::RunLimits {
                        cpu_time_ms,
                        wall_time_ms: 20_000,
                        ..Default::default()
                    },
                    globals: vec![types::HostGlobalDef::bridge("tool")],
                    imports: Vec::new(),
                    call: None,
                },
                caller,
                &mut |_| {},
            )
            .expect("the one-off is admitted");
    }

    /// Holds the only core and the only first-turn place: a one-off that
    /// spins from its BridgeCall, and one queued behind it.
    fn fill_the_core(engine: &Arc<Engine>, run_id: u32) -> (Host, Host) {
        let hog = one_off(engine, run_id, "tool(); for (;;) {}", 400);
        call_id(&hog);
        let queued = one_off(engine, run_id + 1, "export default 1", 5_000);
        (hog, queued)
    }

    fn drain_the_core(hog: &Host, queued: &Host) {
        assert_eq!(result_code(hog).as_deref(), Some("ERR_CPU_TIMEOUT"));
        assert_eq!(result_code(queued), None);
    }

    fn prefix_call(engine: &Arc<Engine>, run_id: u32) -> Result<(RunHandle, Host), Refusal> {
        let (caller, host) = new_caller();
        let req = types::PrefixRunRequest {
            run_id,
            prefix_id: "p".to_string(),
            hash: [0; 16],
            limits: types::RunLimits::default(),
            globals: vec![types::HostGlobalDef::bridge("tool")],
            import_rebinds: Vec::new(),
            call: types::CallSpec {
                export_path: "wait".to_string(),
                args_blob: crate::testval::to_blob(&crate::testval::TestValue::Array(Vec::new())),
            },
        };
        let mut handle = None;
        engine.prefix_run(req, &caller, &mut |h| handle = Some(h))?;
        Ok((handle.expect("registered"), host))
    }

    fn answer(handle: &RunHandle, host: &Host) {
        let call_id = call_id(host);
        handle.deliver(Inbound::BridgeResponse {
            call_id,
            result: Ok(Some(crate::testval::to_blob(
                &crate::testval::TestValue::Number(1.0),
            ))),
        });
        assert_eq!(result_code(host), None);
    }

    #[test]
    fn every_fresh_prefix_run_waits_under_the_cap_until_its_first_turn() {
        crate::v8::init_platform();
        let engine = Arc::new(Engine::with_loops(
            0,
            0,
            sandbox::Loops::start(1, 1).expect("start core loops"),
        ));
        engine
            .prepare(
                "p".to_string(),
                "export async function wait() { return await tool() }".to_string(),
                None,
                types::HeapLimits::default(),
                vec![types::HostGlobalDef::bridge("tool")],
                Vec::new(),
                [0; 16],
            )
            .expect("stored");

        let (hog, queued) = fill_the_core(&engine, 1);
        assert!(matches!(
            prefix_call(&engine, 3),
            Err(Refusal::CapacityCpu(_))
        ));
        drain_the_core(&hog, &queued);

        // The first instance, parked on its host call.
        let (first, first_host) = prefix_call(&engine, 4).expect("a place is free");
        let first_call = call_id(&first_host);

        // A second call needs a place too, whether it joins or spawns.
        let (hog, queued) = fill_the_core(&engine, 5);
        assert!(matches!(
            prefix_call(&engine, 7),
            Err(Refusal::CapacityCpu(_))
        ));
        drain_the_core(&hog, &queued);
        let (second, second_host) = prefix_call(&engine, 8).expect("a place is free");
        let second_call = call_id(&second_host);
        // Its first turn began (it called the host), so its place is free again;
        // a returning turn needs none.
        let (hog, queued) = fill_the_core(&engine, 9);
        first.deliver(Inbound::BridgeResponse {
            call_id: first_call,
            result: Ok(Some(crate::testval::to_blob(
                &crate::testval::TestValue::Number(1.0),
            ))),
        });
        drain_the_core(&hog, &queued);
        assert_eq!(result_code(&first_host), None);
        second.deliver(Inbound::BridgeResponse {
            call_id: second_call,
            result: Ok(Some(crate::testval::to_blob(
                &crate::testval::TestValue::Number(1.0),
            ))),
        });
        assert_eq!(result_code(&second_host), None);

        // So does a reuse of an idle instance.
        let (hog, queued) = fill_the_core(&engine, 11);
        assert!(matches!(
            prefix_call(&engine, 13),
            Err(Refusal::CapacityCpu(_))
        ));
        drain_the_core(&hog, &queued);
        let (reused, reused_host) = prefix_call(&engine, 14).expect("a place is free");
        answer(&reused, &reused_host);
    }

    #[test]
    fn a_waiting_prefix_call_holds_its_place_until_it_is_aborted() {
        crate::v8::init_platform();
        let engine = Arc::new(Engine::with_loops(
            0,
            0,
            sandbox::Loops::start(1, 2).expect("start core loops"),
        ));
        engine
            .prepare(
                "p".to_string(),
                "export async function wait() { return await tool() }".to_string(),
                None,
                types::HeapLimits::default(),
                vec![types::HostGlobalDef::bridge("tool")],
                Vec::new(),
                [0; 16],
            )
            .expect("stored");
        let (hog, queued) = fill_the_core(&engine, 1);
        // The last place: the call's job holds it while the core is busy.
        let (waiting, waiting_host) = prefix_call(&engine, 3).expect("one place is free");
        assert!(matches!(
            prefix_call(&engine, 4),
            Err(Refusal::CapacityCpu(_))
        ));
        waiting.deliver(Inbound::Terminate {
            mode: types::TerminateMode::Soft,
        });
        assert_eq!(result_code(&waiting_host).as_deref(), Some("ERR_ABORTED"));
        // Freed with the answer, before the core is.
        let (next, next_host) = prefix_call(&engine, 5).expect("the abort freed its place");
        drain_the_core(&hog, &queued);
        answer(&next, &next_host);
    }

    #[test]
    fn a_reuse_waiting_for_the_core_holds_its_place() {
        crate::v8::init_platform();
        let engine = Arc::new(Engine::with_loops(
            0,
            0,
            sandbox::Loops::start(1, 2).expect("start core loops"),
        ));
        engine
            .prepare(
                "p".to_string(),
                "export async function wait() { return await tool() }".to_string(),
                None,
                types::HeapLimits::default(),
                vec![types::HostGlobalDef::bridge("tool")],
                Vec::new(),
                [0; 16],
            )
            .expect("stored");
        let (first, first_host) = prefix_call(&engine, 1).expect("a place is free");
        answer(&first, &first_host);
        let (hog, queued) = fill_the_core(&engine, 2);
        // The idle instance's reuse takes the last place and waits for the core.
        let (reused, reused_host) = prefix_call(&engine, 4).expect("one place is free");
        assert!(matches!(
            prefix_call(&engine, 5),
            Err(Refusal::CapacityCpu(_))
        ));
        drain_the_core(&hog, &queued);
        answer(&reused, &reused_host);
    }

    #[test]
    fn a_shed_prefix_call_holds_its_place_until_its_first_turn() {
        crate::v8::init_platform();
        // A 1-byte warm budget: the registry sheds, so calls run unpooled.
        let engine = Arc::new(Engine::with_loops(
            1,
            0,
            sandbox::Loops::start(1, 2).expect("start core loops"),
        ));
        engine
            .prepare(
                "p".to_string(),
                "export async function wait() { return await tool() }".to_string(),
                None,
                types::HeapLimits::default(),
                vec![types::HostGlobalDef::bridge("tool")],
                Vec::new(),
                [0; 16],
            )
            .expect("stored");
        let (hog, queued) = fill_the_core(&engine, 1);
        let (cold, cold_host) = prefix_call(&engine, 3).expect("one place is free");
        assert!(matches!(
            prefix_call(&engine, 4),
            Err(Refusal::CapacityCpu(_))
        ));
        drain_the_core(&hog, &queued);
        let cold_call = call_id(&cold_host);
        // Its first turn began, so the place is free again.
        let (hog, queued) = fill_the_core(&engine, 5);
        let (next, next_host) = prefix_call(&engine, 7).expect("the first turn freed its place");
        drain_the_core(&hog, &queued);
        cold.deliver(Inbound::BridgeResponse {
            call_id: cold_call,
            result: Ok(Some(crate::testval::to_blob(
                &crate::testval::TestValue::Number(1.0),
            ))),
        });
        assert_eq!(result_code(&cold_host), None);
        answer(&next, &next_host);
    }

    #[test]
    fn an_aborted_parked_one_off_holds_its_memory_reservation_until_its_teardown() {
        crate::v8::init_platform();
        let engine = Arc::new(Engine::with_loops(
            0,
            0,
            sandbox::Loops::start(1, 4).expect("start core loops"),
        ));
        let (caller, host) = new_caller();
        let mut handle = None;
        engine
            .run(
                types::RunRequest {
                    run_id: 1,
                    code: "export default await tool()".to_string(),
                    filename: None,
                    heap: types::HeapLimits::default(),
                    limits: types::RunLimits::default(),
                    globals: vec![types::HostGlobalDef::bridge("tool")],
                    imports: Vec::new(),
                    call: None,
                },
                &caller,
                &mut |h| handle = Some(h),
            )
            .expect("the one-off is admitted");
        call_id(&host);
        let hog = one_off(&engine, 2, "tool(); for (;;) {}", 400);
        call_id(&hog);
        handle.expect("registered").deliver(Inbound::Terminate {
            mode: types::TerminateMode::Soft,
        });
        assert_eq!(result_code(&host).as_deref(), Some("ERR_ABORTED"));
        assert_eq!(
            engine.stats().oneoff_running,
            2,
            "released before the teardown"
        );
        assert_eq!(result_code(&hog).as_deref(), Some("ERR_CPU_TIMEOUT"));
        let gone = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while engine.stats().oneoff_running > 0 {
            assert!(std::time::Instant::now() < gone, "never released");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    // ── The frontend's admission check ─────────────────────────────────────

    fn checked_engine(line: u64, waiting: usize) -> (Arc<Engine>, Arc<warm::RecordingAdmission>) {
        crate::v8::init_platform();
        let asks = Arc::new(warm::RecordingAdmission::default());
        let hook: Arc<dyn Admission> = asks.clone();
        let mut engine = Engine::with_loops(
            0,
            line,
            sandbox::Loops::start(1, waiting).expect("start core loops"),
        );
        engine.warm = engine.warm.with_admission(Some(hook));
        (Arc::new(engine), asks)
    }

    #[test]
    fn a_prefix_call_meets_the_cpu_line_before_the_memory_line_and_the_check() {
        // A line that admits the uncapped one-offs but not a 2 GB prefix.
        let rss = crate::rss::process_rss_bytes().expect("rss");
        let (engine, asks) = checked_engine(rss + 1024 * 1024 * 1024, 1);
        engine
            .prepare(
                "p".to_string(),
                "export async function wait() { return await tool() }".to_string(),
                None,
                types::HeapLimits {
                    soft_memory_mb: 0,
                    hard_memory_mb: 2048,
                },
                vec![types::HostGlobalDef::bridge("tool")],
                Vec::new(),
                [0; 16],
            )
            .expect("stored");
        let (hog, queued) = fill_the_core(&engine, 1);
        asks.seen.lock().unwrap().clear();
        assert!(matches!(
            prefix_call(&engine, 3),
            Err(Refusal::CapacityCpu(_))
        ));
        drain_the_core(&hog, &queued);
        assert!(matches!(prefix_call(&engine, 4), Err(Refusal::Capacity(_))));
        assert!(
            asks.kinds().is_empty(),
            "both lines refuse before the check"
        );
    }

    #[test]
    fn a_new_isolate_counts_as_starting_until_its_first_turn() {
        let (engine, asks) = checked_engine(0, 3);
        engine
            .prepare(
                "p".to_string(),
                "export async function wait() { return await tool() }".to_string(),
                None,
                types::HeapLimits {
                    soft_memory_mb: 0,
                    hard_memory_mb: 64,
                },
                vec![types::HostGlobalDef::bridge("tool")],
                Vec::new(),
                [0; 16],
            )
            .expect("stored");
        // The hog holds the core in its first turn; the spawn waits behind it.
        let hog = one_off(&engine, 1, "tool(); for (;;) {}", 400);
        call_id(&hog);
        let (call, call_host) = prefix_call(&engine, 2).expect("admitted");
        let queued = one_off(&engine, 3, "export default 1", 5_000);
        assert_eq!(result_code(&hog).as_deref(), Some("ERR_CPU_TIMEOUT"));
        assert_eq!(result_code(&queued), None);
        let call_id = call_id(&call_host);
        // Every isolate above is created: nothing is starting.
        let last = one_off(&engine, 4, "export default 1", 5_000);
        assert_eq!(result_code(&last), None);
        let seen = asks.seen.lock().unwrap().clone();
        let kinds: Vec<AskKind> = seen.iter().map(|a| a.kind).collect();
        assert_eq!(
            kinds,
            [
                AskKind::OneOff,
                AskKind::Spawn,
                AskKind::OneOff,
                AskKind::OneOff
            ]
        );
        let mb64 = 64 * 1024 * 1024;
        assert_eq!(seen[1].cap_bytes, mb64);
        // The hog spins in its first turn: the queued one-off sees its cap
        // and the waiting spawn's.
        assert_eq!(seen[2].starting_bytes, seen[0].cap_bytes + mb64);
        assert_eq!(seen[3].starting_bytes, 0);
        call.deliver(Inbound::BridgeResponse {
            call_id,
            result: Ok(Some(crate::testval::to_blob(
                &crate::testval::TestValue::Number(1.0),
            ))),
        });
        assert_eq!(result_code(&call_host), None);
    }

    #[test]
    fn an_aborted_queued_spawn_stops_counting_as_starting() {
        let (engine, asks) = checked_engine(0, 2);
        engine
            .prepare(
                "p".to_string(),
                "export async function wait() { return await tool() }".to_string(),
                None,
                types::HeapLimits {
                    soft_memory_mb: 0,
                    hard_memory_mb: 64,
                },
                vec![types::HostGlobalDef::bridge("tool")],
                Vec::new(),
                [0; 16],
            )
            .expect("stored");
        let hog = one_off(&engine, 1, "tool(); for (;;) {}", 400);
        call_id(&hog);
        let (aborted, aborted_host) = prefix_call(&engine, 2).expect("admitted");
        aborted.deliver(Inbound::Terminate {
            mode: types::TerminateMode::Soft,
        });
        assert_eq!(result_code(&aborted_host).as_deref(), Some("ERR_ABORTED"));
        // Its instance has no isolate: the next call starts one, and is asked so.
        let (next, next_host) = prefix_call(&engine, 3).expect("admitted");
        let seen = asks.seen.lock().unwrap().clone();
        assert_eq!(seen[2].kind, AskKind::Spawn);
        assert_eq!(seen[2].starting_bytes, seen[0].cap_bytes, "only the hog");
        assert_eq!(result_code(&hog).as_deref(), Some("ERR_CPU_TIMEOUT"));
        answer(&next, &next_host);
        assert_eq!(engine.warm.stats().warm_idle, 1);
    }

    // ── Runs set aside while their Started waits ───────────────────────────

    /// Keeps every `Started` queued until `out` is told; other messages go through.
    struct JamLink {
        host: crossbeam_channel::Sender<(Addr, Outbound)>,
        jammed: AtomicBool,
        queued: Mutex<Vec<u32>>,
        withdrawn: Mutex<Vec<u32>>,
    }

    impl crate::link::HostLink for JamLink {
        fn send(&self, to: Addr, msg: Outbound) -> Result<(), crate::link::LinkError> {
            let Addr::Run(run_id) = to;
            if matches!(msg, Outbound::Started) {
                if self.jammed.load(Ordering::SeqCst) {
                    self.queued.lock().unwrap().push(run_id);
                    return Err(crate::link::LinkError::Queued);
                }
                return Ok(());
            }
            self.host.send((to, msg)).ok();
            Ok(())
        }

        fn withdraw_started(&self, to: Addr) {
            let Addr::Run(run_id) = to;
            self.withdrawn.lock().unwrap().push(run_id);
        }
    }

    fn jam_link() -> (Arc<JamLink>, Host, Caller) {
        let (tx, host) = crossbeam_channel::unbounded();
        let link = Arc::new(JamLink {
            host: tx,
            jammed: AtomicBool::new(true),
            queued: Mutex::default(),
            withdrawn: Mutex::default(),
        });
        let caller = Caller {
            link: Arc::clone(&link) as Arc<dyn crate::link::HostLink>,
            observer: Arc::new(NoopObserver),
            call_ids: Arc::new(AtomicU32::new(0)),
            brand_key: String::new(),
        };
        (link, host, caller)
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Kind {
        OneOff,
        Warm,
        Cold,
    }

    const KINDS: [Kind; 3] = [Kind::OneOff, Kind::Warm, Kind::Cold];

    /// Run 1 of `kind`, set aside on an engine with one core and `waiting` places.
    struct SetAside {
        engine: Arc<Engine>,
        asks: Arc<warm::RecordingAdmission>,
        link: Arc<JamLink>,
        host: Host,
        handle: RunHandle,
    }

    fn wait_for(what: &str, ready: impl Fn() -> bool) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !ready() {
            assert!(std::time::Instant::now() < end, "never: {what}");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    fn set_aside(kind: Kind, waiting: usize) -> SetAside {
        let (engine, asks) = checked_engine(0, waiting);
        let heap = types::HeapLimits {
            soft_memory_mb: 0,
            hard_memory_mb: 64,
        };
        engine
            .prepare(
                "p".to_string(),
                "export async function wait() { return await tool() }
                 export async function spin() { await tool(); for (;;) {} }"
                    .to_string(),
                None,
                heap,
                vec![types::HostGlobalDef::bridge("tool")],
                Vec::new(),
                [0; 16],
            )
            .expect("stored");
        if kind == Kind::Warm {
            let (first, first_host) = prefix_call(&engine, 90).expect("a place is free");
            answer(&first, &first_host);
        }
        asks.seen.lock().unwrap().clear();
        let (link, host, caller) = jam_link();
        let mut handle = None;
        let mut register = |h| handle = Some(h);
        if kind == Kind::OneOff {
            let req = types::RunRequest {
                run_id: 1,
                code: "export default await tool()".to_string(),
                filename: None,
                heap,
                limits: types::RunLimits::default(),
                globals: vec![types::HostGlobalDef::bridge("tool")],
                imports: Vec::new(),
                call: None,
            };
            engine.run(req, &caller, &mut register).expect("admitted");
        } else {
            engine
                .prefix_run(call_request(1, "wait", 5_000), &caller, &mut register)
                .expect("admitted");
        }
        wait_for("queued", || *link.queued.lock().unwrap() == [1]);
        wait_for("off the core", || engine.turn_stamps().is_empty());
        SetAside {
            engine,
            asks,
            link,
            host,
            handle: handle.expect("registered"),
        }
    }

    fn call_request(run_id: u32, export: &str, cpu_time_ms: u32) -> types::PrefixRunRequest {
        types::PrefixRunRequest {
            run_id,
            prefix_id: "p".to_string(),
            hash: [0; 16],
            limits: types::RunLimits {
                cpu_time_ms,
                ..Default::default()
            },
            globals: vec![types::HostGlobalDef::bridge("tool")],
            import_rebinds: Vec::new(),
            call: types::CallSpec {
                export_path: export.to_string(),
                args_blob: crate::testval::to_blob(&crate::testval::TestValue::Array(Vec::new())),
            },
        }
    }

    /// Answers `tool` for the run of `handle`, which then ends well.
    fn finish(handle: &RunHandle, host: &Host) {
        let call_id = call_id(host);
        handle.deliver(Inbound::BridgeResponse {
            call_id,
            result: Ok(Some(crate::testval::to_blob(
                &crate::testval::TestValue::Number(1.0),
            ))),
        });
        assert_eq!(result_code(host), None);
    }

    /// Ends the threads of a test's own core once all its runs have ended.
    fn stop_core(engine: &Engine) {
        engine.loops.get().expect("its own loops").stop_idle();
    }

    impl SetAside {
        fn running(&self) -> usize {
            let stats = self.engine.stats();
            stats.oneoff_running + stats.warm_busy
        }

        /// The run ended without its code: its message was taken back, and
        /// its place, its memory and its instance are free.
        fn assert_given_back(&self, kind: Kind) {
            assert_eq!(*self.link.withdrawn.lock().unwrap(), [1], "{kind:?}");
            wait_for("released", || self.running() == 0);
            self.asks.seen.lock().unwrap().clear();
            let next = one_off(&self.engine, 50, "export default 1", 5_000);
            assert_eq!(result_code(&next), None);
            assert_eq!(self.asks.seen.lock().unwrap()[0].starting_bytes, 0);
            let (next, next_host) = prefix_call(&self.engine, 51).expect("a place is free");
            answer(&next, &next_host);
        }
    }

    #[test]
    fn a_run_set_aside_is_no_turn_and_keeps_its_place_and_memory() {
        for kind in KINDS {
            let run = set_aside(kind, 1);
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(run.engine.turn_stamps().is_empty(), "{kind:?}: a turn");
            assert_eq!(run.running(), 1, "{kind:?}");
            assert!(
                matches!(prefix_call(&run.engine, 2), Err(Refusal::CapacityCpu(_))),
                "{kind:?}: its place was free"
            );
            assert!(run.host.is_empty(), "{kind:?}: no code ran");
            run.handle.deliver(Inbound::StartedOut);
            let call_id = call_id(&run.host);
            // Its code started: the place is free, the memory is still its own.
            assert_eq!(run.running(), 1, "{kind:?}");
            let other = one_off(&run.engine, 3, "export default 1", 5_000);
            assert_eq!(result_code(&other), None);
            run.handle.deliver(Inbound::BridgeResponse {
                call_id,
                result: Ok(Some(crate::testval::to_blob(
                    &crate::testval::TestValue::Number(1.0),
                ))),
            });
            assert_eq!(result_code(&run.host), None, "{kind:?}");
            assert!(run.link.withdrawn.lock().unwrap().is_empty());
            assert_eq!(run.link.queued.lock().unwrap().len(), 1, "said once");
            stop_core(&run.engine);
        }
    }

    #[test]
    fn another_event_does_not_start_a_run_set_aside() {
        for kind in KINDS {
            let run = set_aside(kind, 2);
            run.handle.deliver(Inbound::StreamEnd {
                stream_id: 1,
                error: None,
            });
            // One core serves by arrival: this one ends after the event is served.
            let behind = one_off(&run.engine, 2, "export default 1", 5_000);
            assert_eq!(result_code(&behind), None);
            wait_for("off the core", || run.engine.turn_stamps().is_empty());
            assert!(run.host.is_empty(), "{kind:?}: started by another event");
            run.handle.deliver(Inbound::StartedOut);
            finish(&run.handle, &run.host);
            stop_core(&run.engine);
        }
    }

    /// Holds the core in every `Started` until told to go on.
    struct StepLink {
        inner: Arc<JamLink>,
        asked: crossbeam_channel::Sender<u32>,
        go_on: crossbeam_channel::Receiver<()>,
    }

    impl crate::link::HostLink for StepLink {
        fn send(&self, to: Addr, msg: Outbound) -> Result<(), crate::link::LinkError> {
            if matches!(msg, Outbound::Started) {
                let Addr::Run(run_id) = to;
                self.asked.send(run_id).ok();
                self.go_on.recv().ok();
            }
            self.inner.send(to, msg)
        }
    }

    #[test]
    fn one_offs_set_aside_pass_the_waiting_cap_by_one_per_core_and_keep_their_memory() {
        let (engine, asks) = checked_engine(0, 2);
        let (inner, host, caller) = jam_link();
        let (asked_tx, asked) = crossbeam_channel::unbounded();
        let (go_on, go_on_rx) = crossbeam_channel::unbounded();
        let caller = Caller {
            link: Arc::new(StepLink {
                inner: Arc::clone(&inner),
                asked: asked_tx,
                go_on: go_on_rx,
            }),
            ..caller
        };
        let registered = std::cell::RefCell::new(Vec::new());
        let admit = |run_id| {
            let req = types::RunRequest {
                run_id,
                code: "export default await tool()".to_string(),
                filename: None,
                heap: types::HeapLimits {
                    soft_memory_mb: 0,
                    hard_memory_mb: 64,
                },
                limits: types::RunLimits::default(),
                globals: vec![types::HostGlobalDef::bridge("tool")],
                imports: Vec::new(),
                call: None,
            };
            engine.run(req, &caller, &mut |handle| {
                registered.borrow_mut().push(handle)
            })
        };
        let wait = std::time::Duration::from_secs(30);
        let full = |refused| matches!(refused, Err(Refusal::CapacityCpu(_)));
        // The first gave its place up for its turn: two more fit.
        admit(1).expect("a place is free");
        assert_eq!(asked.recv_timeout(wait), Ok(1));
        admit(2).expect("the first's place");
        admit(3).expect("the second place");
        assert!(full(admit(4)));
        // It takes a place back: three wait, and a turn makes no room.
        for next in [2, 3] {
            go_on.send(()).unwrap();
            assert_eq!(asked.recv_timeout(wait), Ok(next));
            assert!(full(admit(4)), "beside {next}");
        }
        go_on.send(()).unwrap();
        wait_for("off the core", || engine.turn_stamps().is_empty());
        assert!(full(admit(4)));
        assert_eq!(engine.stats().oneoff_running, 3);
        // One place is free after two of the three have begun. The third's
        // memory still counts as starting.
        let deliver = |run_id: u32, msg| {
            // Run 4 was never admitted.
            let nth = [1, 2, 3, 5].iter().position(|id| *id == run_id);
            registered.borrow()[nth.expect("admitted")].deliver(msg);
        };
        let called = || match host.recv_timeout(wait).expect("it calls tool") {
            (Addr::Run(run_id), Outbound::BridgeCall { call_id, .. }) => (run_id, call_id),
            (_, other) => panic!("expected a BridgeCall, got {other:?}"),
        };
        deliver(1, Inbound::StartedOut);
        deliver(2, Inbound::StartedOut);
        let mut calls = vec![called(), called()];
        wait_for("both parked", || engine.turn_stamps().is_empty());
        asks.seen.lock().unwrap().clear();
        admit(5).expect("a free place");
        assert_eq!(
            asks.seen.lock().unwrap()[0].starting_bytes,
            64 * 1024 * 1024
        );
        go_on.send(()).unwrap();
        assert_eq!(engine.stats().oneoff_running, 4);
        wait_for("the fifth queued", || {
            inner.queued.lock().unwrap().len() == 4
        });
        deliver(3, Inbound::StartedOut);
        deliver(5, Inbound::StartedOut);
        calls.extend([called(), called()]);
        for (run_id, call_id) in calls {
            deliver(
                run_id,
                Inbound::BridgeResponse {
                    call_id,
                    result: Ok(None),
                },
            );
            assert_eq!(result_code(&host), None);
        }
        stop_core(&engine);
    }

    #[test]
    fn a_new_isolate_set_aside_still_counts_as_starting() {
        for kind in [Kind::OneOff, Kind::Cold] {
            let run = set_aside(kind, 2);
            let next = one_off(&run.engine, 2, "export default 1", 5_000);
            assert_eq!(result_code(&next), None);
            let seen = run.asks.seen.lock().unwrap().clone();
            assert_eq!(seen[1].starting_bytes, 64 * 1024 * 1024, "{kind:?}");
            run.handle.deliver(Inbound::StartedOut);
            finish(&run.handle, &run.host);
            stop_core(&run.engine);
        }
    }

    #[test]
    fn an_abort_or_a_lost_connection_ends_a_run_set_aside_and_gives_all_back() {
        let stop = |mode| Inbound::Terminate { mode };
        for kind in KINDS {
            for (end, code) in [
                (stop(types::TerminateMode::Soft), "ERR_ABORTED"),
                (stop(types::TerminateMode::Hard), "ERR_ABORTED"),
                (Inbound::ConnectionLost { detail: None }, "ERR_INTERNAL"),
            ] {
                let run = set_aside(kind, 1);
                run.handle.deliver(end);
                assert_eq!(result_code(&run.host).as_deref(), Some(code), "{kind:?}");
                run.assert_given_back(kind);
                // Late, its run is over.
                run.handle.deliver(Inbound::StartedOut);
                let (next, next_host) = prefix_call(&run.engine, 60).expect("a free place");
                answer(&next, &next_host);
                assert!(run.host.is_empty(), "{kind:?}: a second answer");
                stop_core(&run.engine);
            }
        }
    }

    #[test]
    fn an_abort_behind_the_news_that_started_is_out_still_ends_the_run() {
        for kind in KINDS {
            let run = set_aside(kind, 2);
            // Another run holds the core until both messages wait.
            let (inner, other, caller) = jam_link();
            inner.jammed.store(false, Ordering::SeqCst);
            let (asked_tx, asked) = crossbeam_channel::unbounded();
            let (go_on, go_on_rx) = crossbeam_channel::unbounded();
            let caller = Caller {
                link: Arc::new(StepLink {
                    inner,
                    asked: asked_tx,
                    go_on: go_on_rx,
                }),
                ..caller
            };
            one_off_from(&run.engine, &caller, 2, "export default 1", 5_000);
            let wait = std::time::Duration::from_secs(30);
            assert_eq!(asked.recv_timeout(wait), Ok(2), "it holds the core");
            run.handle.deliver(Inbound::StartedOut);
            run.handle.deliver(Inbound::Terminate {
                mode: types::TerminateMode::Soft,
            });
            go_on.send(()).unwrap();
            assert_eq!(result_code(&run.host).as_deref(), Some("ERR_ABORTED"));
            assert_eq!(result_code(&other), None);
            run.assert_given_back(kind);
            stop_core(&run.engine);
        }
    }

    /// Run 2, a call to `spin`, parked on the instance run 1 is set aside on.
    fn spinner(run: &SetAside) -> (RunHandle, Host, u32) {
        let (caller, host) = new_caller();
        let mut handle = None;
        run.engine
            .prefix_run(call_request(2, "spin", 100), &caller, &mut |h| {
                handle = Some(h);
            })
            .expect("a second place");
        let call = call_id(&host);
        assert_eq!(run.engine.stats().warm_busy, 1, "one shared instance");
        (handle.expect("registered"), host, call)
    }

    #[test]
    fn the_death_of_its_instance_ends_a_run_set_aside_and_gives_all_back() {
        for kind in [Kind::Warm, Kind::Cold] {
            let run = set_aside(kind, 2);
            // The other call works on the same instance meanwhile, and kills it.
            let (other, other_host, call_id) = spinner(&run);
            other.deliver(Inbound::BridgeResponse {
                call_id,
                result: Ok(None),
            });
            assert_eq!(
                result_code(&other_host).as_deref(),
                Some("ERR_CPU_TIMEOUT"),
                "{kind:?}"
            );
            assert_eq!(
                result_code(&run.host).as_deref(),
                Some("ERR_INSTANCE_RESET"),
                "{kind:?}"
            );
            run.assert_given_back(kind);
        }
    }

    #[test]
    fn a_failed_cold_start_ends_a_run_set_aside_on_that_instance() {
        let (engine, _) = checked_engine(0, 2);
        engine
            .prepare(
                "p".to_string(),
                "throw new Error('x')".to_string(),
                None,
                types::HeapLimits::default(),
                vec![types::HostGlobalDef::bridge("tool")],
                Vec::new(),
                [0; 16],
            )
            .expect("stored");
        let (link, host, caller) = jam_link();
        engine
            .prefix_run(call_request(1, "wait", 5_000), &caller, &mut |_| {})
            .expect("admitted");
        wait_for("queued", || *link.queued.lock().unwrap() == [1]);
        let (_, other) = prefix_call(&engine, 2).expect("admitted");
        assert_eq!(result_code(&other).as_deref(), Some("ERR_USER_CODE"));
        assert_eq!(result_code(&host).as_deref(), Some("ERR_USER_CODE"));
        assert_eq!(*link.withdrawn.lock().unwrap(), [1]);
        wait_for("released", || engine.stats().warm_busy == 0);
    }

    #[test]
    fn a_dispose_or_revoke_leaves_a_run_set_aside_to_finish() {
        for (kind, revoke) in [
            (Kind::Warm, false),
            (Kind::Cold, false),
            (Kind::Warm, true),
            (Kind::Cold, true),
        ] {
            let run = set_aside(kind, 1);
            if revoke {
                assert!(run.engine.revoke_prefix("p", &[0; 16]), "{kind:?}");
            } else {
                assert_eq!(run.engine.dispose_prefix("p"), (1, 1), "{kind:?}");
            }
            assert!(run.host.is_empty());
            run.handle.deliver(Inbound::StartedOut);
            answer(&run.handle, &run.host);
            wait_for("dropped", || run.running() == 0);
            assert_eq!(run.engine.stats().warm_idle, 0, "{kind:?}: pooled");
        }
    }
}
