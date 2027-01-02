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
    ctl: Arc<OnceLock<sandbox::GuardCtl>>,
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
            if let Some(ctl) = self.ctl.get() {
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
    #[cfg(feature = "test-support")]
    after_revoke: Option<Box<dyn Fn() + Send + Sync>>,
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
            #[cfg(feature = "test-support")]
            after_revoke: None,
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

    /// Drops idle warm instances until those dropped held `target_bytes`, none is
    /// left, or `stop`, asked before each drop with nothing locked, says so. It
    /// waits on no loop thread's turn and for no instance's end.
    /// For the server crate; not a stable API.
    #[doc(hidden)]
    pub fn shed(&self, target_bytes: u64, stop: impl FnMut() -> bool) {
        self.warm.shed(target_bytes, stop);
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

    /// Observe retirement before the prefix store unlocks (session tests).
    #[cfg(feature = "test-support")]
    pub fn on_revoke(&mut self, observe: impl Fn() + Send + Sync + 'static) {
        self.after_revoke = Some(Box::new(observe));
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
            #[cfg(feature = "test-support")]
            if let Some(observe) = &self.after_revoke {
                observe();
            }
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
        let ctl = Arc::new(OnceLock::new());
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
        let on_done: sandbox::OnDone = Box::new(move |result, memory_bytes, end| {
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
            let failed = end.failed;
            let release = move || {
                engine
                    .warm
                    .release_oneoff(run_cap_bytes, failed, wall_time_ms, cpu_time_ms)
            };
            let msg = Some(sandbox::completion_message(&result, memory_bytes, false));
            if end.torn_down {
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
        let ctl = Arc::new(OnceLock::new());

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
        heard(&["finished", "Result", "answered"]);
        call("g");
        heard(&["Result", "finished", "RunComplete", "answered"]);
        let parked = call("h");
        heard(&["BridgeCall"]);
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

    fn recv_addressed(host: &Host) -> (Addr, Outbound) {
        host.recv_timeout(std::time::Duration::from_secs(30))
            .expect("a message")
    }

    fn recv(host: &Host) -> Outbound {
        recv_addressed(host).1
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
                &caller,
                &mut |_| {},
            )
            .expect("the one-off is admitted");
        host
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
    fn a_revoked_call_finishes_without_rejoining_a_reprepared_prefix() {
        crate::v8::init_platform();
        let engine = Arc::new(Engine::new(0, 0));
        let prepare = || {
            engine
                .prepare(
                    "p".to_string(),
                    "export const wait = () => tool()".to_string(),
                    None,
                    types::HeapLimits::default(),
                    vec![types::HostGlobalDef::bridge("tool")],
                    Vec::new(),
                    [0; 16],
                )
                .expect("stored");
        };
        prepare();
        let (old, host) = prefix_call(&engine, 1).expect("admitted");
        let call_id = call_id(&host);
        assert!(engine.revoke_prefix("p", &[0; 16]));
        assert!(!engine.revoke_prefix("p", &[0; 16]));
        prepare();
        old.deliver(Inbound::BridgeResponse {
            call_id,
            result: Ok(Some(crate::testval::to_blob(
                &crate::testval::TestValue::Number(1.0),
            ))),
        });
        assert_eq!(result_code(&host), None);
        assert_eq!(engine.stats().warm_idle, 0);
        let (new, host) = prefix_call(&engine, 2).expect("replacement still held");
        answer(&new, &host);
        assert_eq!(engine.stats().warm_idle, 1);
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

    // ── A run that ends itself after its Result ────────────────────────────

    use crate::testval::TestValue;

    /// Refuses the first Result, so the run holds it, and hands it to the
    /// test; passes on the rest.
    struct RefusesFirstResult {
        refused: crossbeam_channel::Sender<(Addr, Outbound)>,
        done: std::sync::atomic::AtomicBool,
        inner: Arc<dyn HostLink>,
    }

    impl HostLink for RefusesFirstResult {
        fn send(&self, to: Addr, msg: Outbound) -> Result<(), crate::link::LinkError> {
            if matches!(msg, Outbound::Result { .. }) && !self.done.swap(true, Ordering::SeqCst) {
                self.refused.send((to, msg)).unwrap();
                return Err(crate::link::LinkError::Closed("refused".to_string()));
            }
            self.inner.send(to, msg)
        }
    }

    /// The next message, which must be the success of run 1 that announces
    /// open `waitUntil` work and no open body.
    fn read_early_result(host: &Host) {
        match recv_addressed(host) {
            (
                Addr::Run(1),
                Outbound::Result {
                    completion:
                        types::RunCompletion::Success(types::RunSuccessPayload {
                            background_flags: 1,
                            ..
                        }),
                },
            ) => {}
            other => panic!("expected the early Result of run 1, got {other:?}"),
        }
    }

    /// The next message, which must be a call of run 1 to the host.
    fn read_call_of_run_1(host: &Host) -> u32 {
        match recv_addressed(host) {
            (Addr::Run(1), Outbound::BridgeCall { call_id, .. }) => call_id,
            other => panic!("expected a BridgeCall of run 1, got {other:?}"),
        }
    }

    fn descriptor_key() -> String {
        crate::webcodec::brand_key_for_token(&[0xab; crate::webcodec::DESCRIPTOR_TOKEN_LEN])
    }

    /// A run under a 32 MiB cap whose `waitUntil` work calls the host. It
    /// would keep a reply it can read, and never ends by itself.
    fn run_with_background(engine: &Arc<Engine>, warm: bool, caller: Caller) -> RunHandle {
        let heap = types::HeapLimits {
            soft_memory_mb: 0,
            hard_memory_mb: 32,
        };
        let work = "let kept\n\
             const work = () => tool().then((r) => { kept = r; return new Promise(() => {}) })\n";
        let globals = vec![types::HostGlobalDef::bridge("tool")];
        // Far longer than a computer stands still between two steps of a test.
        let limits = types::RunLimits {
            wall_time_ms: 600_000,
            grace_ms: 3_600_000,
            ..Default::default()
        };
        let mut handle = None;
        let mut register = |h| handle = Some(h);
        if warm {
            engine
                .prepare(
                    "p".to_string(),
                    format!("{work}export function f() {{ waitUntil(work()); return 1 }}"),
                    None,
                    heap,
                    globals.clone(),
                    Vec::new(),
                    [0; 16],
                )
                .expect("stored");
            let req = types::PrefixRunRequest {
                run_id: 1,
                prefix_id: "p".to_string(),
                hash: [0; 16],
                limits,
                globals,
                import_rebinds: Vec::new(),
                call: types::CallSpec {
                    export_path: "f".to_string(),
                    args_blob: crate::testval::to_blob(&TestValue::Array(Vec::new())),
                },
            };
            engine.prefix_run(req, &caller, &mut register)
        } else {
            let req = types::RunRequest {
                run_id: 1,
                code: format!("{work}waitUntil(work())\nexport default 1"),
                filename: None,
                heap,
                limits,
                globals,
                imports: Vec::new(),
                call: None,
            };
            engine.run(req, &caller, &mut register)
        }
        .expect("admitted");
        handle.expect("registered")
    }

    /// `events` end the run after its Result: a cancel for `open_body`, then
    /// one RunComplete naming `error`, nothing else. A one-off ended this way
    /// frees its place and is no clean completion.
    fn ends_background_work_only(
        error: &str,
        open_body: Option<u32>,
        events: impl Fn(u32) -> Vec<Inbound>,
    ) {
        crate::v8::init_platform();
        let [warm, one_off] = [true, false].map(|warm| {
            let engine = Arc::new(Engine::new(0, 0));
            let (mut caller, host) = new_caller();
            caller.brand_key = descriptor_key();
            let handle = run_with_background(&engine, warm, caller);
            let call_id = read_call_of_run_1(&host);
            read_early_result(&host);
            let running = engine.stats().oneoff_running;
            for event in events(call_id) {
                handle.deliver(event);
            }
            let mut sent = Vec::new();
            // The run drops its link once it is over.
            let end = loop {
                match host.recv_timeout(std::time::Duration::from_secs(30)) {
                    Ok((to, msg)) => {
                        assert_eq!(to, Addr::Run(1));
                        sent.push(match msg {
                            Outbound::RunComplete { report } => {
                                format!("RunComplete {:?} {:?}", report.status, report.error)
                            }
                            Outbound::StreamCancel { stream_id, .. } => {
                                format!("StreamCancel {stream_id}")
                            }
                            other => format!("{other:?}"),
                        });
                    }
                    Err(end) => break end,
                }
            };
            assert_eq!(
                end,
                crossbeam_channel::RecvTimeoutError::Disconnected,
                "warm: {warm}, {sent:?}"
            );
            // The one-off's isolate is gone, so its release is counted by now.
            let places = (running, engine.stats().oneoff_running);
            (sent, places, engine.warm.completions())
        });
        let mut expected: Vec<String> = open_body
            .map(|id| format!("StreamCancel {id}"))
            .into_iter()
            .collect();
        expected.push(format!(
            "RunComplete Truncated {:?}",
            Some(("Error", error))
        ));
        assert_eq!(
            (warm.0, one_off),
            (expected.clone(), (expected, (1, 0), 0)),
            "(warm, (one-off, its place before and after, its clean completions))"
        );
    }

    fn too_big() -> TestValue {
        TestValue::Bytes(vec![1; 40 << 20])
    }

    #[test]
    fn a_reply_over_the_cap_after_the_result_ends_background_work_only() {
        ends_background_work_only("Memory limit exceeded", None, |call_id| {
            vec![Inbound::BridgeResponse {
                call_id,
                result: Ok(Some(crate::testval::to_blob(&too_big()))),
            }]
        });
    }

    #[test]
    fn error_fields_over_the_cap_after_the_result_end_background_work_only() {
        ends_background_work_only("Memory limit exceeded", None, |call_id| {
            let fields = TestValue::Object(vec![("b".to_string(), too_big())]);
            vec![Inbound::BridgeResponse {
                call_id,
                result: Err(types::BridgeErrorPayload {
                    name: "Error".to_string(),
                    message: "big".to_string(),
                    fields: Some(crate::testval::to_blob(&fields)),
                }),
            }]
        });
    }

    #[test]
    fn excess_stream_credit_after_the_result_ends_background_work_only() {
        let error = "stream credit window violated by the host";
        ends_background_work_only(error, Some(1), |call_id| {
            let response = TestValue::Object(vec![
                (
                    descriptor_key(),
                    TestValue::Number(f64::from(crate::webcodec::TAG_RESPONSE)),
                ),
                ("status".to_string(), TestValue::Number(200.0)),
                ("statusText".to_string(), TestValue::String(String::new())),
                ("headers".to_string(), TestValue::Array(Vec::new())),
                ("body".to_string(), TestValue::Null),
                ("bodyStream".to_string(), TestValue::Number(1.0)),
            ]);
            let cap = types::STREAM_CREDIT_WINDOW_BYTES + types::STREAM_CHUNK_MAX_BYTES;
            vec![
                Inbound::BridgeResponse {
                    call_id,
                    result: Ok(Some(crate::testval::to_blob(&response))),
                },
                Inbound::StreamChunk {
                    stream_id: 1,
                    data: vec![0; cap as usize + 1],
                },
            ]
        });
    }

    #[test]
    fn a_reply_over_the_cap_fails_a_run_whose_result_is_held() {
        crate::v8::init_platform();
        for warm in [true, false] {
            let engine = Arc::new(Engine::new(0, 0));
            let (mut caller, host) = new_caller();
            let (refused, refusals) = crossbeam_channel::unbounded();
            caller.link = Arc::new(RefusesFirstResult {
                refused,
                done: false.into(),
                inner: caller.link,
            });
            let handle = run_with_background(&engine, warm, caller);
            let call_id = read_call_of_run_1(&host);
            read_early_result(&refusals);
            handle.deliver(Inbound::BridgeResponse {
                call_id,
                result: Ok(Some(crate::testval::to_blob(&too_big()))),
            });
            match recv_addressed(&host) {
                (
                    Addr::Run(1),
                    Outbound::Result {
                        completion: types::RunCompletion::Failure(f),
                    },
                ) => assert_eq!(f.error.code, "ERR_MEMORY_LIMIT", "warm: {warm}"),
                other => panic!("expected run 1 to fail, got {other:?}"),
            }
            // The run drops its link once it is over: no second answer came.
            assert_eq!(
                host.recv_timeout(std::time::Duration::from_secs(30)).err(),
                Some(crossbeam_channel::RecvTimeoutError::Disconnected),
                "warm: {warm}"
            );
        }
    }
}
