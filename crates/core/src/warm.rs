//! Warm instance registry: prefix id → pool of resident isolates.
//!
//! Every prepared prefix is served by warm instances. An instance is one
//! isolate with the prefix already evaluated, a unit on the core loops
//! (`v8::core_loops`): any loop thread locks it for one turn. Jobs,
//! token-tagged inbound frames (demux-routed) and the registry's Retire all
//! arrive on the handle's ONE ordered channel — a run's job always precedes
//! its frames — and any number of session runs can be suspended on
//! one instance at once. Session dispatch never blocks — a job's release
//! hook gives the instance back and its completion goes out on the run's
//! link; only the direct API (`InstanceHandle::call`, tests) waits for the
//! outcome.
//!
//! Capacity model (full rationale: DESIGN.md §13.2.1): metered
//! by this child's own RSS (`rss.rs`) against lines drawn from the
//! container limit minus the host reserve. Two lines: the warm budget
//! latches shedding (evict idle by `memory × idleTime^1.2`, stop pooling
//! new; release at 4/5), and the hard admission line (90% of limit −
//! reserve) refuses CREATING an isolate that could tip the container —
//! refused runs fail, never queue; uncapped runs are refused from the
//! budget mark. Joining an instance with runs needs RSS below the budget;
//! idle reuse is never gated. Every acquire/release samples RSS
//! and folds it through `policy.rs`.
//! Running instances are never evicted; no instance-count cap exists.
//!
//! Instances of one prefix share no state with each other; state inside one
//! instance survives between calls as a cache, never a guarantee — any
//! instance may be evicted at any moment (taint, scored eviction, dispose).
#![expect(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "not yet reworked: expect() still stands in for returned errors"
)]

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::engine::{Admission, Ask, AskKind, Refusal};
use crate::policy;
use crate::prefix::PrefixData;
use crate::rss;
use crate::v8 as sandbox;

/// A live warm instance as the registry sees it: its channel plus the
/// metadata eviction needs. Dropping the handle sends a Retire message; the
/// instance is disposed once its in-flight runs drain.
pub struct InstanceHandle {
    /// The instance's ONE channel: jobs and run-tagged events share it, so
    /// a run's job always precedes its frames (FIFO). The demux tags
    /// every routed event with the owning run's table token.
    msgs: sandbox::RunEventSender,
    /// When this instance last took or finished a call — placement's
    /// most-recently-used order and, once idle, the eviction score's idleTime.
    last_used: Instant,
    /// Memory bytes after the last call — the size factor of the eviction
    /// score. 0 until a call finishes, so an instance that never served
    /// scores nothing despite its ~1.7 MB.
    pub memory_bytes: u64,
    /// The instance's shared signals — the settled idle memory and retirement.
    load: Arc<sandbox::InstanceLoad>,
}

/// The two heap lines a run asks for, in bytes. An instance serves only runs
/// asking for the same pair.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct HeapCaps {
    /// The retirement line — see `policy::soft_strike`. `0` = none.
    pub soft_bytes: u64,
    /// The terminating V8 cap. `0` = uncapped.
    pub hard_bytes: u64,
}

/// What a run holds while attached to a pooled instance: the channel plus
/// the registry id `release` needs. The registry keeps the owning
/// [`InstanceHandle`]; several runs may hold attachments to one instance at
/// once (the loop interleaves them).
pub struct AttachedInstance {
    pub id: u64,
    msgs: sandbox::RunEventSender,
}

impl AttachedInstance {
    pub fn sender(&self) -> sandbox::RunEventSender {
        self.msgs.clone()
    }
}

impl InstanceHandle {
    /// Run one call on this instance and wait for the outcome; the job's
    /// own release hook is replaced. A gone instance reports an internal
    /// failure with `tainted: true`, so the caller evicts it like any other
    /// taint.
    #[cfg(test)]
    pub fn call(&self, mut job: sandbox::CallJob) -> sandbox::CallOutcome {
        let (tx, rx) = crossbeam_channel::bounded(1);
        job.release = Some(Box::new(move |outcome| {
            tx.send(outcome).ok();
        }));
        let msg = sandbox::RoutedEvent::new(0, sandbox::RunEvent::Job(Box::new(job)));
        if self.msgs.send(msg).is_err() {
            return sandbox::dead_instance_outcome();
        }
        rx.recv()
            .unwrap_or_else(|_| sandbox::dead_instance_outcome())
    }

    /// A clone of the instance's one sender, for the engine's dispatch path
    /// where the handle itself moves into the job's release hook before
    /// the job is sent, and for the handle of a run dispatched to this
    /// instance.
    pub fn sender(&self) -> sandbox::RunEventSender {
        self.msgs.clone()
    }

    /// Stats and Shed count settled bytes when available. Scoring always
    /// uses the last call's reading so it compares like with like.
    fn idle_memory_bytes(&self) -> u64 {
        match self.load.settled_memory_bytes() {
            0 => self.memory_bytes,
            settled => settled,
        }
    }
}

impl Drop for InstanceHandle {
    /// Retirement signal: the loop stops accepting work and exits once its
    /// in-flight runs drain. An explicit message rather than sender-count
    /// disconnect, so a leaked sender clone can never strand the instance.
    fn drop(&mut self) {
        // The body may wait for a core before it goes.
        self.load.clear_starting();
        self.msgs
            .send(sandbox::RoutedEvent::new(0, sandbox::RunEvent::Retire))
            .ok();
    }
}

/// Put one instance of `prefix` on `loops`. It holds no first-turn place;
/// the spawning call carries one. Isolate creation starts on the first
/// job's turn, under its own budget. That job receives any creation failure.
///
/// `brand_key` is the spawning session's descriptor brand key; it is per
/// sandbox (every connection of one host sends the same token), so installing
/// the spawner's key covers every later call routed to this instance.
pub fn spawn_instance(
    loops: &Arc<sandbox::Loops>,
    prefix: Arc<PrefixData>,
    hard_memory_mb: u32,
    brand_key: String,
) -> InstanceHandle {
    let load = Arc::new(sandbox::InstanceLoad::new());
    let unit_load = Arc::clone(&load);
    let msgs = loops.warm(move |events| {
        sandbox::WarmBody::new(events, prefix, hard_memory_mb, brand_key, unit_load)
    });
    InstanceHandle {
        msgs,
        last_used: Instant::now(),
        memory_bytes: 0,
        load,
    }
}

/// Test double: records every ask, refuses the kinds in `refuse`.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct RecordingAdmission {
    pub seen: Mutex<Vec<Ask>>,
    pub refuse: Mutex<Vec<AskKind>>,
}

#[cfg(test)]
impl Admission for RecordingAdmission {
    fn admit(&self, ask: &Ask) -> Result<(), Refusal> {
        self.seen.lock().unwrap().push(*ask);
        if self.refuse.lock().unwrap().contains(&ask.kind) {
            return Err(Refusal::Capacity(format!("no {:?}", ask.kind)));
        }
        Ok(())
    }
}

#[cfg(test)]
impl RecordingAdmission {
    pub(crate) fn kinds(&self) -> Vec<AskKind> {
        self.seen.lock().unwrap().iter().map(|a| a.kind).collect()
    }
}

/// What `acquire` hands the session thread.
pub enum Acquired {
    /// A pooled instance took the run — reused idle, joined busy, or
    /// freshly spawned, uniformly. Dispatch through it, then `release`
    /// with its id.
    Attached(AttachedInstance),
    /// Shedding with no live instance to join: fresh unpooled isolate for
    /// this call only. Run it, then DROP the handle and `release_oneoff`.
    Cold(InstanceHandle),
    /// The memory admission refuses a new isolate or a join, and nothing idle
    /// exists. Fail the run with `ERR_CAPACITY_MEMORY` carrying this
    /// message; no instance or run counter was taken.
    Refused(String),
    /// Every first-turn place on the core loops is taken, for a new instance
    /// or a reuse or join. Fail the run with `ERR_CAPACITY_CPU`; no instance
    /// or run state was taken (the arrival still counts toward demand).
    RefusedCpu,
    /// The frontend's [`Admission`] refused; nothing was taken.
    Denied(Refusal),
}

/// A point-in-time snapshot of the registry for `stats()`. Counts are
/// consistent with each other (taken under one lock), stale the moment the
/// lock drops — diagnostics, not synchronization.
pub struct RegistryStats {
    /// Running one-off isolates (`sandbox.run()`).
    pub oneoff_running: usize,
    /// Warm instances currently serving at least one run.
    pub warm_busy: usize,
    /// Runs in flight on warm instances (several may share one instance).
    pub warm_runs: usize,
    /// Idle warm instances ready for reuse.
    pub warm_idle: usize,
    /// Summed memory bytes of the idle instances (last-call or settled
    /// readings; busy instances' current memory is unknown mid-call).
    pub idle_memory_bytes: u64,
    /// Per-prefix `(prefix_id, idle, busy)` instance counts.
    pub per_prefix: Vec<(String, usize, usize)>,
    /// The warm budget this registry sheds against (0 = disabled);
    /// utilization is `rss_bytes / warm_budget_bytes`.
    pub warm_budget_bytes: u64,
    /// The runtime process's own RSS at snapshot time (0 when unreadable)
    /// — the signal both lines act on.
    pub rss_bytes: u64,
    /// The hard admission line (0 = no container limit readable).
    pub hard_line_bytes: u64,
    /// The shedding latch: the child's RSS reached the warm budget and has
    /// not yet fallen back to 4/5 of it.
    pub under_pressure: bool,
}

/// What a `StatsPush` reports of the registry; the counts agree with
/// [`RegistryStats`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildLoad {
    /// As `RegistryStats::rss_bytes`.
    pub rss_bytes: u64,
    /// As `RegistryStats::idle_memory_bytes`.
    pub idle_bytes: u64,
    /// The largest hard memory cap of these instances; an uncapped one adds nothing.
    pub max_cap_bytes: u64,
    /// Warm instances, idle or busy, and running one-offs, from admission on.
    pub instances: usize,
    /// Runs in flight: one-offs and calls on warm instances.
    pub running: usize,
    /// As `RegistryStats::under_pressure`.
    pub under_pressure: bool,
}

pub struct WarmRegistry {
    inner: Mutex<RegistryInner>,
    /// The warm budget in bytes (`--warm-budget-bytes`), the shedding mark.
    /// 0 disables the watermarks — nothing bounds warmth then except
    /// `dispose()`; the TS host never sends 0.
    warm_budget_bytes: u64,
    /// The hard admission line in bytes (90% of container limit − host
    /// reserve, `container::admission_line_bytes()`, or set by the
    /// embedder). 0 = disabled.
    hard_line_bytes: u64,
    /// The line was derived from the container limit, not set by the embedder.
    line_derived: bool,
    /// The frontend's check after the engine's lines.
    admission: Option<Arc<dyn Admission>>,
    /// Caps of admitted isolates not created yet, counted while a check is set.
    starting: Arc<AtomicU64>,
    /// Test seam: watermark tests inject a usage sample instead of reading
    /// the real meter (u64::MAX = unset). Never set outside tests.
    #[cfg(test)]
    usage_override: std::sync::atomic::AtomicU64,
}

/// A fading average: one number, old data decays out (α = 0.2).
#[derive(Default, Clone, Copy)]
struct Ewma {
    value: f64,
    seeded: bool,
}

impl Ewma {
    fn update(&mut self, sample: f64) {
        self.value = if self.seeded {
            self.value * 0.8 + sample * 0.2
        } else {
            sample
        };
        self.seeded = true;
    }

    fn get(&self) -> Option<f64> {
        self.seeded.then_some(self.value)
    }
}

/// The lowest sample seen, drifting up by [`DECAY_PER_SAMPLE`] when nothing
/// lower arrives. An average would feed the slot formula its own
/// back-pressure — both times inflate under load; the minimum is the
/// uncontended reading, and the drift lets a genuinely slower workload
/// re-baseline.
#[derive(Default, Clone, Copy)]
struct DecayingMin {
    value: f64,
    seeded: bool,
}

/// Per-sample upward drift of an unchallenged minimum (0.5%).
const DECAY_PER_SAMPLE: f64 = 1.005;

impl DecayingMin {
    fn update(&mut self, sample: f64) {
        if !self.seeded || sample <= self.value {
            self.value = sample;
            self.seeded = true;
            return;
        }
        self.value = (self.value * DECAY_PER_SAMPLE).min(sample);
    }

    fn get(&self) -> Option<f64> {
        self.seeded.then_some(self.value)
    }
}

/// Per-prefix demand statistics feeding the slot allowance and spawn admission. Lives on
/// the prefix entry — survives eviction, dies at dispose.
#[derive(Default)]
struct PrefixDemand {
    last_arrival: Option<Instant>,
    /// Mean inter-arrival gap (ms); rate = 1000 / this.
    interval_ms: Ewma,
    /// Uncontended wall and CPU per run (ms) — the slot formula's inputs.
    /// Minima, not averages: see [`DecayingMin`].
    wall_min: DecayingMin,
    cpu_min: DecayingMin,
    /// When a completed run last updated the minima — the staleness check
    /// that keeps a silent prefix out of the aggregate.
    last_sample: Option<Instant>,
    /// Mean measured memory (objects plus buffers) at release — the admission
    /// input for further instances of a recurring prefix (seeded with the run
    /// cap until real samples exist).
    memory_bytes: Ewma,
}

impl PrefixDemand {
    fn note_arrival(&mut self, now: Instant) {
        if let Some(last) = self.last_arrival {
            self.interval_ms.update((now - last).as_secs_f64() * 1000.0);
        }
        self.last_arrival = Some(now);
    }

    fn arrivals_per_sec(&self) -> f64 {
        match self.interval_ms.get() {
            Some(ms) if ms > 0.0 => 1000.0 / ms,
            _ => 0.0,
        }
    }

    /// Note a completed run's shape (callers exclude tainted outcomes: a
    /// terminated run's timings describe the termination).
    fn note_completion(&mut self, wall_ms: f64, cpu_ms: f64, now: Instant) {
        if wall_ms > 0.0 {
            self.wall_min.update(wall_ms);
        }
        if cpu_ms > 0.0 {
            self.cpu_min.update(cpu_ms);
        }
        self.last_sample = Some(now);
    }

    /// This prefix's contribution to the slot formula, or `None` when it has
    /// no usable sample or has been silent for [`DEMAND_STALE_AFTER`].
    fn slot_facts(&self, now: Instant) -> Option<policy::SlotFacts> {
        let last = self.last_sample?;
        if now.duration_since(last) > DEMAND_STALE_AFTER {
            return None;
        }
        Some(policy::SlotFacts {
            arrivals_per_sec: self.arrivals_per_sec(),
            wall_ms: self.wall_min.get()?,
            cpu_ms: self.cpu_min.get()?,
        })
    }
}

/// Silence after which a prefix stops counting towards the allowance — its
/// arrival EWMA does not decay, so it would hold a share forever.
const DEMAND_STALE_AFTER: Duration = Duration::from_secs(30);

/// Completed runs between recomputations, after early ones at 1, 2, 4, 8
/// and 16. A counter, not a timer: new information IS a completed run.
const RECOMPUTE_EVERY: u32 = 32;

/// Before completion [`RECOMPUTE_EVERY`], one recompute grows the allowance
/// at most this many times over; shrinking is never capped.
const EARLY_GROWTH_CAP: u32 = 50;

/// The allowance a recompute may set: `target`, with early growth capped
/// over the larger of `in_force` and `cores`.
fn early_capped(target: u32, in_force: u32, cores: usize, completions: u32) -> u32 {
    if completions >= RECOMPUTE_EVERY {
        return target;
    }
    let base = in_force.max(u32::try_from(cores).unwrap_or(u32::MAX));
    target.min(base.saturating_mul(EARLY_GROWTH_CAP))
}

/// Runs the host may keep in flight — an allowance it holds, not tickets it
/// spends, so a completing run frees its own share with no message. Every
/// `Result` carries the current value.
static SLOT_ALLOWANCE: AtomicU32 = AtomicU32::new(0);

/// The allowance to stamp on the next `Result`; 0 = no opinion yet.
pub(crate) fn slot_allowance() -> u32 {
    SLOT_ALLOWANCE.load(Ordering::Relaxed)
}

/// Seed the cold-start allowance (the core count) before any run reports.
pub(crate) fn seed_slot_allowance(cores: usize) {
    SLOT_ALLOWANCE.store(u32::try_from(cores).unwrap_or(u32::MAX), Ordering::Relaxed);
}

/// One pooled instance as the registry tracks it. `in_flight == 0` = idle
/// (evictable); `dead` = tainted or prefix-disposed — no new attachments,
/// the handle drops (the instance is disposed) once the last run releases.
struct Instance {
    id: u64,
    handle: InstanceHandle,
    /// Runs currently attached (parked ones included).
    in_flight: usize,
    /// The heap caps this instance's isolate was created with — attach
    /// refuses a mismatching run.
    caps: HeapCaps,
    /// The engine alias of the prefix it evaluated; a reused id's new prefix never joins it.
    prefix_alias: u64,
    /// Consecutive finishes above the soft line; `policy::SOFT_LINE_STRIKES`
    /// of them retire the instance.
    soft_strikes: u8,
    dead: bool,
}

/// Instances + demand stats of one prefix. The entry persists across
/// evictions (the stats must outlive the instances) and is removed at
/// dispose.
#[derive(Default)]
struct PrefixEntry {
    instances: Vec<Instance>,
    demand: PrefixDemand,
    /// The prefix alias `demand` was measured for; a reused id starts afresh.
    alias: u64,
}

struct RegistryInner {
    /// Per-prefix state, removed only at `dispose_prefix` (stats survive
    /// eviction).
    prefixes: HashMap<String, PrefixEntry>,
    /// Live isolates: pooled warm + running one-off.
    total: usize,
    /// Running one-off isolates — stats only; they also count in `total`.
    oneoff_running: usize,
    /// The hard caps of the running one-off isolates, each with its count.
    oneoff_caps: BTreeMap<u64, usize>,
    /// Idle (in_flight == 0, non-dead) instances across all prefixes —
    /// maintained (not recomputed) so the per-event pressure check stays
    /// O(1). `stats()` cross-checks it against the recomputed sum.
    idle_total: usize,
    /// Monotonic instance-id source for `release` addressing.
    next_instance_id: u64,
    /// The shedding latch: fed back into the next watermark verdict as
    /// `was_shedding` (hysteresis).
    shedding: bool,
    /// The last completed shed pass — the futility check compares the next
    /// usage sample against it. Cleared when the latch releases.
    last_pass: Option<policy::PassOutcome>,
    /// One-off runs' demand: they have no prefix entry, and an all-one-off
    /// deployment would otherwise never feed the slot formula.
    oneoff_demand: PrefixDemand,
    /// Completions since the allowance was last recomputed.
    releases_since_recompute: u32,
    /// Clean completions since start; saturates.
    completions: u32,
    /// Cores — the formula's input and the floor under it.
    cores: usize,
}

impl RegistryInner {
    /// Fold one completed run into the slot allowance, recomputing after
    /// completions 1, 2, 4, 8, 16, then every [`RECOMPUTE_EVERY`].
    fn note_slot_sample(&mut self, prefix_id: Option<&str>, wall_ms: f64, cpu_ms: f64) {
        let now = Instant::now();
        match prefix_id {
            Some(id) => {
                if let Some(entry) = self.prefixes.get_mut(id) {
                    entry.demand.note_completion(wall_ms, cpu_ms, now);
                }
            }
            None => self.oneoff_demand.note_completion(wall_ms, cpu_ms, now),
        }
        self.count_release(now);
    }

    /// One more clean release toward the slot recompute cadence.
    fn count_release(&mut self, now: Instant) {
        self.completions = self.completions.saturating_add(1);
        self.releases_since_recompute += 1;
        let due = if self.completions <= RECOMPUTE_EVERY {
            self.completions.is_power_of_two()
        } else {
            self.releases_since_recompute >= RECOMPUTE_EVERY
        };
        if !due {
            return;
        }
        self.releases_since_recompute = 0;
        let facts: Vec<policy::SlotFacts> = self
            .prefixes
            .values()
            .map(|e| &e.demand)
            .chain(std::iter::once(&self.oneoff_demand))
            .filter_map(|d| d.slot_facts(now))
            .collect();
        let target = u32::try_from(policy::target_slots(&facts, self.cores)).unwrap_or(u32::MAX);
        let in_force = SLOT_ALLOWANCE.load(Ordering::Relaxed);
        let slots = early_capped(target, in_force, self.cores, self.completions);
        SLOT_ALLOWANCE.store(slots, Ordering::Relaxed);
    }

    /// Forget the instances that retired themselves while idle, so no count
    /// or reading includes them.
    fn drop_retired(&mut self) {
        let mut gone = 0;
        for entry in self.prefixes.values_mut() {
            let held = entry.instances.len();
            entry
                .instances
                .retain(|i| !(i.in_flight == 0 && i.handle.load.is_retired()));
            gone += held - entry.instances.len();
        }
        self.total = self.total.saturating_sub(gone);
        self.idle_total = self.idle_total.saturating_sub(gone);
    }

    /// Fold one RSS sample through the watermark policy and perform the
    /// verdict: update the latch, shed the pass's worth of victims, record
    /// the pass for the futility check. Returns whether a NEW instance may
    /// be pooled (`false` while shedding — celld couples the admission
    /// stop to the latch). `None` (no reading available) releases the
    /// latch and admits — watermarks unavailable is not pressure, and a
    /// latch held with no signal to ever release it would report
    /// `underPressure` forever while admission has in fact resumed.
    fn pressure_pass(&mut self, usage_sample: Option<u64>, budget_bytes: u64) -> bool {
        let Some(usage_bytes) = usage_sample else {
            self.shedding = false;
            self.last_pass = None;
            return true;
        };
        let verdict = policy::watermark_action(&policy::PressureFacts {
            usage_bytes,
            budget_bytes,
            was_shedding: self.shedding,
            last_pass: self.last_pass,
            idle_count: self.idle_total,
        });
        self.shedding = verdict.shedding;
        if !verdict.shedding {
            self.last_pass = None;
        }
        if verdict.evict > 0 {
            let now = Instant::now();
            let mut dropped = 0;
            while dropped < verdict.evict && evict_scored(self, now).is_some() {
                dropped += 1;
            }
            if dropped > 0 {
                self.last_pass = Some(policy::PassOutcome {
                    usage_at_pass: usage_bytes,
                });
            }
        }
        !verdict.shedding
    }
}

impl WarmRegistry {
    pub fn new(warm_budget_bytes: u64, hard_line_bytes: u64) -> Self {
        Self {
            inner: Mutex::new(RegistryInner {
                prefixes: HashMap::new(),
                total: 0,
                oneoff_running: 0,
                oneoff_caps: BTreeMap::new(),
                idle_total: 0,
                next_instance_id: 1,
                shedding: false,
                last_pass: None,
                oneoff_demand: PrefixDemand::default(),
                releases_since_recompute: 0,
                completions: 0,
                cores: sandbox::core_count(),
            }),
            warm_budget_bytes,
            hard_line_bytes,
            line_derived: false,
            admission: None,
            starting: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            usage_override: std::sync::atomic::AtomicU64::new(u64::MAX),
        }
    }

    /// Marks the line as derived, so refusals print its formula.
    pub(crate) fn with_derived_line(mut self) -> Self {
        self.line_derived = true;
        self
    }

    /// Ask `admission` for every fresh run after the engine's own lines.
    pub(crate) fn with_admission(mut self, admission: Option<Arc<dyn Admission>>) -> Self {
        self.admission = admission;
        self
    }

    /// The frontend's check, last. A run that starts an isolate gets its cap
    /// counted as starting until the isolate exists.
    fn check(&self, kind: AskKind, cap_bytes: u64) -> Result<Option<sandbox::Starting>, Refusal> {
        let Some(admission) = &self.admission else {
            return Ok(None);
        };
        admission.admit(&Ask {
            kind,
            cap_bytes,
            starting_bytes: self.starting.load(Ordering::Relaxed),
        })?;
        Ok(matches!(kind, AskKind::OneOff | AskKind::Spawn)
            .then(|| sandbox::Starting::new(&self.starting, cap_bytes)))
    }

    /// One usage sample (this child's RSS) for the pressure/admission
    /// checks, taken before the registry lock; skipped when both lines are off.
    fn sample_usage(&self) -> Option<u64> {
        if self.warm_budget_bytes == 0 && self.hard_line_bytes == 0 {
            return None;
        }
        self.measured_rss()
    }

    /// This child's RSS, or the test override so stats show what the verdicts saw.
    fn measured_rss(&self) -> Option<u64> {
        #[cfg(test)]
        {
            let injected = self
                .usage_override
                .load(std::sync::atomic::Ordering::Relaxed);
            if injected != u64::MAX {
                return Some(injected);
            }
        }
        rss::process_rss_bytes()
    }

    /// Watermark tests inject the usage sample; everything downstream of
    /// the number is deterministic (the point of the pure policy layer).
    #[cfg(test)]
    fn set_usage_for_test(&self, usage_bytes: u64) {
        self.usage_override
            .store(usage_bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// May a NEW isolate be created for a run whose terminating cap is
    /// `run_cap_bytes`? The hard line is what the isolate may actually
    /// reach, so it is what the container reserves.
    /// `Err` carries the refusal message for the run's `ERR_CAPACITY_MEMORY`.
    fn admit(&self, usage: Option<u64>, run_cap_bytes: u64) -> Result<(), String> {
        // No reading = no lines (matches `pressure_pass`: unavailable
        // watermarks are not pressure).
        let Some(usage_bytes) = usage else {
            return Ok(());
        };
        let facts = policy::AdmitFacts {
            usage_bytes,
            run_cap_bytes,
            hard_line_bytes: self.hard_line_bytes,
            budget_bytes: self.warm_budget_bytes,
        };
        if policy::admit_isolate(&facts) {
            return Ok(());
        }
        const MB: u64 = 1024 * 1024;
        Err(if run_cap_bytes == 0 {
            format!(
                "no capacity for a new isolate: this run is uncapped (memoryMb: 0), so \
                 the memory budget is its refusal line — measured iso4 memory \
                 ({} MB) is at or above the budget ({} MB, set by memoryBudgetMb)",
                usage_bytes / MB,
                self.warm_budget_bytes / MB,
            )
        } else {
            // A derived line's inputs aren't stored; reconstruct the limit it
            // implies (exact modulo the derivation's /10 floor).
            let how = if self.line_derived {
                let reserve_bytes = crate::container::host_reserve_bytes();
                let limit_bytes = self.hard_line_bytes / 9 * 10 + reserve_bytes;
                format!(
                    " — 90% of (container limit {} MB minus host reserve {} MB)",
                    limit_bytes / MB,
                    reserve_bytes / MB,
                )
            } else {
                " (set by the embedder)".to_string()
            };
            let headroom_mb = self.hard_line_bytes.saturating_sub(usage_bytes) / MB;
            let fit = if headroom_mb > 0 {
                format!("the largest heap ceiling admissible right now is {headroom_mb} MB")
            } else {
                "no heap ceiling fits under the line until memory frees".to_string()
            };
            format!(
                "no capacity for a new isolate: measured iso4 memory ({} MB) plus \
                 this run's heap ceiling ({} MB) totals {} MB, crossing the admission \
                 line of {} MB{}; {}",
                usage_bytes / MB,
                run_cap_bytes / MB,
                usage_bytes.saturating_add(run_cap_bytes) / MB,
                self.hard_line_bytes / MB,
                how,
                fit,
            )
        })
    }

    /// Take an instance for a run of `prefix_id` (the prefix with `prefix_alias`)
    /// asking for `caps` (`hard_bytes: 0` = uncapped). Order: the most recently
    /// used instance not running JS; else, when `core_free`, spawn another (at
    /// most cores per prefix); else join the instance with the fewest runs.
    /// Spawns are gated by the shedding latch, the admission line and a
    /// first-turn place on the core loops; joins (an instance with runs) need
    /// memory below the budget and a place; idle reuse needs a place only.
    /// `spawn` and `join` run under the registry lock and fail when no place
    /// is free; the isolate boots on the instance's first turn.
    pub fn acquire(
        &self,
        prefix_id: &str,
        prefix_alias: u64,
        caps: HeapCaps,
        core_free: bool,
        spawn: &dyn Fn() -> Option<InstanceHandle>,
        join: &dyn Fn() -> bool,
    ) -> Acquired {
        let run_cap_bytes = caps.hard_bytes;
        let usage = self.sample_usage();
        let now = Instant::now();
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let inner = &mut *guard;
        let admit_warm = inner.pressure_pass(usage, self.warm_budget_bytes);
        let id = inner.next_instance_id;
        let entry = inner.prefixes.entry(prefix_id.to_string()).or_default();
        // Aliases only grow: a late run of an older alias leaves the entry alone.
        if prefix_alias > entry.alias {
            entry.demand = PrefixDemand::default();
            entry.alias = prefix_alias;
        }
        entry.demand.note_arrival(now);
        // Instances that retired themselves while idle.
        let pooled = entry.instances.len();
        entry
            .instances
            .retain(|i| !(i.in_flight == 0 && i.handle.load.is_retired()));
        let gone = pooled - entry.instances.len();
        inner.total = inner.total.saturating_sub(gone);
        inner.idle_total = inner.idle_total.saturating_sub(gone);
        if !entry.demand.memory_bytes.seeded && run_cap_bytes > 0 {
            // Seed: the theoretical cap, until measurements fade it out.
            entry.demand.memory_bytes.update(run_cap_bytes as f64);
        }

        let usable: Vec<usize> = entry
            .instances
            .iter()
            .enumerate()
            .filter(|(_, i)| {
                !i.dead
                    && !i.handle.load.is_retired()
                    && i.caps == caps
                    && i.prefix_alias == prefix_alias
            })
            .map(|(pos, _)| pos)
            .collect();
        let live = entry
            .instances
            .iter()
            .filter(|i| !i.dead && !i.handle.load.is_retired() && i.prefix_alias == prefix_alias)
            .count();

        if usable.is_empty() {
            // First isolate of this prefix (or only dead/mismatched ones):
            // admission line, then latch, then spawn.
            if let Err(refusal) = self.admit(usage, run_cap_bytes) {
                return Acquired::Refused(refusal);
            }
            let starting = match self.check(AskKind::Spawn, run_cap_bytes) {
                Ok(starting) => starting,
                Err(refusal) => return Acquired::Denied(refusal),
            };
            let Some(handle) = spawn() else {
                return Acquired::RefusedCpu;
            };
            // Set before any job can reach the instance: jobs go out after this returns.
            handle.load.set_starting(starting);
            inner.total += 1;
            if !admit_warm {
                // Shedding: serve this call on an unpooled isolate.
                inner.oneoff_running += 1;
                *inner.oneoff_caps.entry(run_cap_bytes).or_default() += 1;
                return Acquired::Cold(handle);
            }
            inner.next_instance_id += 1;
            entry.instances.push(Instance {
                id,
                handle,
                in_flight: 1,
                caps,
                prefix_alias,
                soft_strikes: 0,
                dead: false,
            });
            return Acquired::Attached(attachment(entry.instances.last().unwrap()));
        }

        // A join adds a run to an instance with runs; it needs memory below the budget.
        let join_admitted = usage.is_none_or(|u| u < self.warm_budget_bytes);
        // In a turn or queued for one = running JS; an idle instance's turn is a settle.
        let free = usable
            .iter()
            .copied()
            .filter(|&pos| {
                let i = &entry.instances[pos];
                i.in_flight == 0 || (join_admitted && !i.handle.msgs.running_js())
            })
            .max_by_key(|&pos| entry.instances[pos].handle.last_used);

        // A further instance is admitted on the measured heap average, not the
        // cap. Refused by a line or the check, the call joins instead.
        let spawned = if free.is_none() && core_free && admit_warm && live < inner.cores {
            let spawn_cap = entry
                .demand
                .memory_bytes
                .get()
                .map_or(run_cap_bytes, |h| h as u64);
            self.admit(usage, spawn_cap)
                .ok()
                .and_then(|()| self.check(AskKind::Spawn, run_cap_bytes).ok())
                .and_then(|starting| {
                    let handle = spawn()?;
                    handle.load.set_starting(starting);
                    Some(handle)
                })
        } else {
            None
        };
        if let Some(handle) = spawned {
            inner.total += 1;
            inner.next_instance_id += 1;
            entry.instances.push(Instance {
                id,
                handle,
                in_flight: 1,
                caps,
                prefix_alias,
                soft_strikes: 0,
                dead: false,
            });
            return Acquired::Attached(attachment(entry.instances.last().unwrap()));
        }

        // Every instance runs JS and none may be added: wait behind the shortest queue.
        let pos = free.unwrap_or_else(|| {
            usable
                .iter()
                .copied()
                .min_by_key(|&pos| {
                    let i = &entry.instances[pos];
                    (i.in_flight, std::cmp::Reverse(i.handle.last_used))
                })
                .expect("usable is not empty")
        });
        let inst = &mut entry.instances[pos];
        if inst.in_flight > 0 && !join_admitted {
            const MB: u64 = 1024 * 1024;
            return Acquired::Refused(format!(
                "no capacity to join a busy warm instance: measured iso4 memory ({} MB) \
                 is at or above the budget ({} MB, set by memoryBudgetMb)",
                usage.unwrap_or(0) / MB,
                self.warm_budget_bytes / MB,
            ));
        }
        let kind = if inst.in_flight == 0 {
            AskKind::Reuse
        } else {
            AskKind::Join
        };
        if let Err(refusal) = self.check(kind, run_cap_bytes) {
            return Acquired::Denied(refusal);
        }
        if !join() {
            return Acquired::RefusedCpu;
        }
        if inst.in_flight == 0 {
            inner.idle_total = inner.idle_total.saturating_sub(1);
        }
        inst.in_flight += 1;
        inst.handle.last_used = now;
        Acquired::Attached(attachment(inst))
    }

    /// Same ledger accounting for a one-off run (fresh isolate, never
    /// reused). Shedding never refuses it — transient work gives its
    /// memory back on its own (celld keeps stateless admission open under
    /// pressure for the same reason) — but the hard admission line does:
    /// a one-off is an isolate creation like any other, and so is the
    /// frontend's check. `Err` = refuse the run; no counters were taken.
    /// `Ok` carries the run's cap counted as starting, when a check is set.
    pub fn reserve_oneoff(&self, run_cap_bytes: u64) -> Result<Option<sandbox::Starting>, Refusal> {
        // One-offs are never pooled, so only the hard line matters here.
        let usage = self.sample_usage();
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.pressure_pass(usage, self.warm_budget_bytes);
        self.admit(usage, run_cap_bytes)
            .map_err(Refusal::Capacity)?;
        let starting = self.check(AskKind::OneOff, run_cap_bytes)?;
        inner.total += 1;
        inner.oneoff_running += 1;
        *inner.oneoff_caps.entry(run_cap_bytes).or_default() += 1;
        Ok(starting)
    }

    /// A one-off run finished. Also the release path for `Cold` instances:
    /// the session drops the handle instead of pooling it, and the loops
    /// dispose the isolate asynchronously — the ledger decrements
    /// slightly ahead of the actual memory release, which the next usage
    /// sample absorbs.
    /// @param run_cap_bytes the hard cap the run was admitted with
    /// @param tainted the run was terminated — its timings describe the
    /// termination, not the work, so they are kept out of the slot formula
    /// @param wall_time_ms the run's counted wall time
    /// @param cpu_time_ms the run's active execution time
    pub fn release_oneoff(
        &self,
        run_cap_bytes: u64,
        tainted: bool,
        wall_time_ms: f64,
        cpu_time_ms: f64,
    ) {
        let usage = self.sample_usage();
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.total = inner.total.saturating_sub(1);
        inner.oneoff_running = inner.oneoff_running.saturating_sub(1);
        if let Some(n) = inner.oneoff_caps.get_mut(&run_cap_bytes) {
            *n -= 1;
            if *n == 0 {
                inner.oneoff_caps.remove(&run_cap_bytes);
            }
        }
        if !tainted {
            inner.note_slot_sample(None, wall_time_ms, cpu_time_ms);
        }
        inner.pressure_pass(usage, self.warm_budget_bytes);
    }

    /// Clean completions counted since start.
    #[cfg(test)]
    pub(crate) fn completions(&self) -> u32 {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .completions
    }

    /// [`Self::release_with`] with a sample.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments, reason = "the release facts, all scalars")]
    pub fn release(
        &self,
        prefix_id: &str,
        instance_id: u64,
        outcome_tainted: bool,
        memory_bytes: u64,
        wall_time_ms: f64,
        cpu_time_ms: f64,
        prefix_alive: bool,
    ) {
        self.release_with(
            prefix_id,
            instance_id,
            outcome_tainted,
            Some((Some(memory_bytes), wall_time_ms, cpu_time_ms)),
            prefix_alive,
        );
    }

    /// One run released its instance. The instance goes idle when its last
    /// run leaves; tainted instances, instances of a disposed prefix and
    /// instances that finished over their soft line
    /// `policy::SOFT_LINE_STRIKES` times running are marked dead — no new
    /// joins — and dropped once drained (the loops dispose the isolate).
    /// The soft line fails nobody — not this run, not its co-residents.
    /// `sample` (memory, wall, CPU) is `None` for a call answered before it
    /// started or by an abort sweep: it feeds nothing. An untainted `Some`
    /// feeds the slot sample and demand EWMAs on a live prefix (else only
    /// the recompute count), and its memory, when `Some`, the soft-line
    /// strike and the idle reading.
    pub fn release_with(
        &self,
        prefix_id: &str,
        instance_id: u64,
        outcome_tainted: bool,
        sample: Option<(Option<u64>, f64, f64)>,
        prefix_alive: bool,
    ) {
        let started = sample.is_some();
        let (memory, wall_time_ms, cpu_time_ms) = sample.unwrap_or_default();
        let usage = self.sample_usage();
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let inner = &mut *guard;
        // A disposed prefix's last runs must not feed a reused id's demand.
        let counts = started && !outcome_tainted && prefix_alive;
        if counts {
            inner.note_slot_sample(Some(prefix_id), wall_time_ms, cpu_time_ms);
        } else if started && !outcome_tainted {
            inner.count_release(Instant::now());
        }
        if let Some(entry) = inner.prefixes.get_mut(prefix_id) {
            if let Some(memory_bytes) = memory.filter(|m| counts && *m > 0) {
                entry.demand.memory_bytes.update(memory_bytes as f64);
            }
            if let Some(pos) = entry.instances.iter().position(|i| i.id == instance_id) {
                let inst = &mut entry.instances[pos];
                inst.in_flight = inst.in_flight.saturating_sub(1);
                // A tainted reading is taken after a terminate, so it says
                // nothing about memory: no strike.
                if let Some(memory_bytes) =
                    memory.filter(|_| started && !outcome_tainted && inst.caps.soft_bytes > 0)
                {
                    let over = memory_bytes > inst.caps.soft_bytes;
                    let (strikes, retire) = policy::soft_strike(inst.soft_strikes, over);
                    inst.soft_strikes = strikes;
                    if retire {
                        inst.dead = true;
                    }
                }
                if outcome_tainted || !prefix_alive {
                    inst.dead = true;
                }
                // Its calls ended before any created the isolate: pooled, its
                // cap would count as starting until a next call.
                if inst.in_flight == 0 && inst.handle.load.is_starting() {
                    inst.dead = true;
                }
                if inst.dead {
                    if inst.in_flight == 0 {
                        entry.instances.remove(pos);
                        inner.total = inner.total.saturating_sub(1);
                    }
                } else if inst.in_flight == 0 {
                    inst.handle.last_used = Instant::now();
                    if let Some(memory_bytes) = memory {
                        inst.handle.memory_bytes = memory_bytes;
                    }
                    // This call outlived the last settle; the instance takes
                    // a fresh one when the idle stretch is long enough.
                    inst.handle.load.clear_settled_memory();
                    inner.idle_total += 1;
                }
            }
            if !prefix_alive && entry.instances.is_empty() {
                inner.prefixes.remove(prefix_id);
            }
        }
        // Pressure check AFTER pooling: the just-released instance is a
        // candidate like any other (the idleTime factor protects it).
        inner.pressure_pass(usage, self.warm_budget_bytes);
    }

    /// Mark every instance of a disposed prefix dead: idle ones drop now,
    /// busy ones once their runs release; the entry (stats included) goes
    /// with the last of them.
    /// Returns the instances left finishing runs, and those runs.
    pub fn dispose_prefix(&self, prefix_id: &str) -> (usize, usize) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let inner = &mut *guard;
        let Some(entry) = inner.prefixes.get_mut(prefix_id) else {
            return (0, 0);
        };
        let (mut dropped, mut running) = (0, 0);
        entry.instances.retain_mut(|inst| {
            inst.dead = true;
            running += inst.in_flight;
            if inst.in_flight == 0 {
                dropped += 1;
                false // handle drops → the instance is disposed
            } else {
                true
            }
        });
        inner.total = inner.total.saturating_sub(dropped);
        inner.idle_total = inner.idle_total.saturating_sub(dropped);
        let busy = (entry.instances.len(), running);
        if entry.instances.is_empty() {
            inner.prefixes.remove(prefix_id);
        }
        busy
    }

    /// The `running` of [`Self::load`] alone.
    pub fn running(&self) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let instances = inner.prefixes.values().flat_map(|e| &e.instances);
        inner.oneoff_running + instances.map(|i| i.in_flight).sum::<usize>()
    }

    /// Drops idle instances, in the order of the pressure pass, until what they
    /// held by [`ChildLoad::idle_bytes`] reaches `target_bytes`, none is left, or
    /// `stop`, called unlocked before each drop, says so. At most as many as were
    /// idle when it began. Runs and the instances serving them stay.
    pub fn shed(&self, target_bytes: u64, mut stop: impl FnMut() -> bool) {
        let mut remaining = None;
        let mut freed = 0u64;
        // Check the supervisor unlocked before each eviction, including the first.
        while freed < target_bytes && remaining != Some(0) && !stop() {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            inner.drop_retired();
            let limit = remaining.get_or_insert(inner.idle_total);
            let Some(bytes) = evict_scored(&mut inner, Instant::now()) else {
                return;
            };
            *limit -= 1;
            freed = freed.saturating_add(bytes);
        }
    }

    /// The registry's part of a `StatsPush`. No holder keeps the lock across
    /// guest code, so a busy loop thread cannot stall it.
    pub fn load(&self) -> ChildLoad {
        let rss_bytes = self.measured_rss().unwrap_or(0);
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut load = ChildLoad {
            rss_bytes,
            idle_bytes: 0,
            max_cap_bytes: inner.oneoff_caps.keys().next_back().copied().unwrap_or(0),
            instances: inner.oneoff_running,
            running: inner.oneoff_running,
            under_pressure: inner.shedding,
        };
        for inst in inner.prefixes.values().flat_map(|e| &e.instances) {
            if inst.in_flight == 0 && inst.handle.load.is_retired() {
                continue;
            }
            load.instances += 1;
            load.max_cap_bytes = load.max_cap_bytes.max(inst.caps.hard_bytes);
            load.running += inst.in_flight;
            if inst.in_flight == 0 && !inst.dead {
                load.idle_bytes += inst.handle.idle_memory_bytes();
            }
        }
        load
    }

    /// Snapshot the registry for the `Stats` frame.
    pub fn stats(&self) -> RegistryStats {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut warm_busy = 0;
        let mut warm_runs = 0;
        let mut warm_idle = 0;
        let mut idle_memory_bytes = 0u64;
        let mut retired_idle = 0;
        let mut per_prefix = Vec::new();
        for (id, entry) in &inner.prefixes {
            let mut busy = 0;
            let mut idle = 0;
            let mut present = false;
            for inst in &entry.instances {
                // Leave retired idle instances in the ledger for the next pressure pass.
                if inst.in_flight == 0 && inst.handle.load.is_retired() {
                    retired_idle += usize::from(!inst.dead);
                    continue;
                }
                present = true;
                if inst.in_flight > 0 {
                    busy += 1;
                    warm_runs += inst.in_flight;
                } else if !inst.dead {
                    idle += 1;
                    idle_memory_bytes += inst.handle.idle_memory_bytes();
                }
            }
            if present {
                warm_busy += busy;
                warm_idle += idle;
                per_prefix.push((id.clone(), idle, busy));
            }
        }
        // HashMap iteration order is arbitrary; stable output for tests/logs.
        per_prefix.sort_by(|a, b| a.0.cmp(&b.0));
        debug_assert_eq!(
            warm_idle + retired_idle,
            inner.idle_total,
            "maintained idle_total drifted from the recomputed sum"
        );
        RegistryStats {
            oneoff_running: inner.oneoff_running,
            warm_busy,
            warm_runs,
            warm_idle,
            idle_memory_bytes,
            per_prefix,
            warm_budget_bytes: self.warm_budget_bytes,
            // Not `sample_usage`: stats want the number even with both lines off.
            rss_bytes: self.measured_rss().unwrap_or(0),
            hard_line_bytes: self.hard_line_bytes,
            under_pressure: inner.shedding,
        }
    }
}

/// The lightweight face a run holds while attached.
fn attachment(inst: &Instance) -> AttachedInstance {
    AttachedInstance {
        id: inst.id,
        msgs: inst.handle.msgs.clone(),
    }
}

/// Drop the highest-scored idle instance across ALL prefixes:
/// `memory × idleTime^1.2`, ties to the longest-idle — `policy::pick_victim`
/// decides for both pressure passes and supervisor requests. Returns idle
/// bytes (zero if retired), or `None` when nothing is idle.
fn evict_scored(inner: &mut RegistryInner, now: Instant) -> Option<u64> {
    let mut facts: Vec<policy::VictimFact> = Vec::with_capacity(inner.idle_total);
    let mut locations: Vec<(&String, u64)> = Vec::with_capacity(inner.idle_total);
    for (prefix_id, entry) in &inner.prefixes {
        for inst in entry
            .instances
            .iter()
            .filter(|i| i.in_flight == 0 && !i.dead)
        {
            facts.push(policy::VictimFact {
                memory_bytes: inst.handle.memory_bytes,
                last_used: inst.handle.last_used,
            });
            locations.push((prefix_id, inst.id));
        }
    }
    let pick = policy::pick_victim(&facts, now)?;
    let (prefix_id, instance_id) = (locations[pick].0.clone(), locations[pick].1);
    let entry = inner
        .prefixes
        .get_mut(&prefix_id)
        .expect("victim key came from the map");
    let mut held = 0;
    entry.instances.retain(|i| {
        let victim = i.id == instance_id;
        if victim {
            let bytes = i.handle.idle_memory_bytes();
            // Idle settle can retire the victim after the registry's cleanup.
            if !i.handle.load.is_retired() {
                held = bytes;
            }
        }
        !victim
    });
    // The entry stays even at zero instances: its demand stats outlive
    // eviction by design (they die at dispose).
    inner.total = inner.total.saturating_sub(1);
    inner.idle_total = inner.idle_total.saturating_sub(1);
    Some(held)
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::{Addr, HostLink, Inbound, NoopObserver, Outbound};
    use crate::testval::{self, TestValue};
    use crate::v8::testsupport::{
        again_if, stamped_link, until_in_order, Attempt, Held, MayEnd, OwnLoop, Sent, Wait, LATE,
    };
    use crate::v8::CallJob;
    use std::sync::atomic::AtomicU32;

    fn counter_prefix() -> Arc<PrefixData> {
        prefix_of("let n = 0\nexport function bump() { return ++n }")
    }

    fn prefix_of(code: &str) -> Arc<PrefixData> {
        Arc::new(PrefixData {
            id: 0,
            code: code.to_string(),
            filename: None,
            hash: [0; 16],
            heap: Default::default(),
            globals: Vec::new(),
            declared_globals: Vec::new(),
            declared_imports: Vec::new(),
            code_cache: Default::default(),
        })
    }

    fn test_brand_key() -> String {
        crate::webcodec::brand_key_for_token(&[0xab; crate::webcodec::DESCRIPTOR_TOKEN_LEN])
    }

    /// One instance of `prefix` on the process's loops.
    fn spawn_test(prefix: Arc<PrefixData>, hard_memory_mb: u32) -> Option<InstanceHandle> {
        Some(spawn_instance(
            &sandbox::core_loops().expect("core loops"),
            prefix,
            hard_memory_mb,
            test_brand_key(),
        ))
    }

    /// An instance with a core of its own: its long turns hold up no other
    /// test's. Dropping it tells the core's threads to end.
    struct Alone {
        handle: Option<InstanceHandle>,
        loops: Arc<sandbox::Loops>,
    }

    fn spawn_alone(prefix: Arc<PrefixData>) -> Alone {
        sandbox::init_platform();
        let loops = sandbox::Loops::start(1, sandbox::MAX_WAITING).expect("start core loops");
        Alone {
            handle: Some(spawn_instance(&loops, prefix, 0, test_brand_key())),
            loops,
        }
    }

    impl std::ops::Deref for Alone {
        type Target = InstanceHandle;
        fn deref(&self) -> &InstanceHandle {
            self.handle.as_ref().expect("there until the drop")
        }
    }

    impl Drop for Alone {
        fn drop(&mut self) {
            let instance = self.sender();
            self.handle = None;
            self.loops.stop_after(instance);
        }
    }

    fn bump_job() -> CallJob {
        CallJob {
            token: 0,
            limits: sandbox::Limits::default(),
            globals: Vec::new(),
            io: sandbox::RunIo::None,
            observer: Arc::new(NoopObserver),
            call_id_counter: Arc::new(AtomicU32::new(0)),
            call: crate::types::CallSpec {
                export_path: "bump".to_string(),
                args_blob: testval::to_blob(&TestValue::Array(Vec::new())),
            },
            epilogue: None,
            release: None,
            ctl_slot: None,
            place: None,
        }
    }

    fn bump_value(outcome: &sandbox::CallOutcome) -> f64 {
        let out = outcome.result.as_ref().expect("bump succeeds");
        match testval::from_blob(&out.exports) {
            TestValue::Number(n) => n,
            other => panic!("expected a number, got {other:?}"),
        }
    }

    #[test]
    fn an_instance_serves_calls_and_keeps_state() {
        sandbox::init_platform();
        let handle = spawn_test(counter_prefix(), 0).expect("spawn instance");
        for expected in 1..=3 {
            let outcome = handle.call(bump_job());
            assert!(!outcome.tainted);
            assert_eq!(bump_value(&outcome), f64::from(expected));
        }
    }

    /// Wait for the first instance's code cache: it is made after the reply.
    fn wait_for_code_cache(prefix: &PrefixData) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while prefix.code_cache.get().is_none() {
            assert!(std::time::Instant::now() < deadline, "no code cache made");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    #[test]
    fn a_cold_start_reuses_the_code_cache_of_an_earlier_instance() {
        sandbox::init_platform();
        let prefix = prefix_of(
            "let n = 0\nexport function bump() { return ++n }\n\
             export function text() { return bump.toString() }",
        );
        let first = spawn_test(Arc::clone(&prefix), 0).expect("spawn instance");
        assert_eq!(bump_value(&first.call(bump_job())), 1.0);
        wait_for_code_cache(&prefix);
        drop(first);

        let second = spawn_test(Arc::clone(&prefix), 0).expect("spawn instance");
        assert_eq!(bump_value(&second.call(bump_job())), 1.0, "fresh state");
        assert_eq!(bump_value(&second.call(bump_job())), 2.0);
        let mut job = bump_job();
        job.call.export_path = "text".to_string();
        let out = second.call(job);
        let exports = &out.result.as_ref().expect("text succeeds").exports;
        assert_eq!(
            testval::from_blob(exports),
            TestValue::String("function bump() { return ++n }".to_string()),
            "the source stays readable"
        );
    }

    #[test]
    fn a_cold_start_compiles_from_the_stored_code_cache() {
        sandbox::init_platform();
        // Same length, other body: V8 checks a cache's source by length only, so
        // returning the donor's value proves the cache was consumed.
        let donor = prefix_of("export function bump() { return 7 }");
        let prefix = prefix_of("export function bump() { return 1 }");
        let handle = spawn_test(Arc::clone(&donor), 0).expect("spawn instance");
        assert_eq!(bump_value(&handle.call(bump_job())), 7.0);
        wait_for_code_cache(&donor);
        drop(handle);
        let cache = donor.code_cache.get().expect("donor cache").clone();
        prefix.code_cache.set(cache).expect("empty slot");
        let handle = spawn_test(Arc::clone(&prefix), 0).expect("spawn instance");
        assert_eq!(bump_value(&handle.call(bump_job())), 7.0);
    }

    #[test]
    fn a_cold_start_compiles_source_when_v8_rejects_the_code_cache() {
        sandbox::init_platform();
        let donor = prefix_of("export function bump() { return 7 }");
        let prefix = prefix_of("export function bump() { return 123 }");
        let handle = spawn_test(Arc::clone(&donor), 0).expect("spawn donor instance");
        assert_eq!(bump_value(&handle.call(bump_job())), 7.0);
        wait_for_code_cache(&donor);

        // A different source length makes V8 reject an otherwise valid cache;
        // a_cold_start_compiles_from_the_stored_code_cache proves a cache is passed.
        let cache = donor.code_cache.get().expect("donor cache").clone();
        prefix.code_cache.set(cache).expect("empty slot");
        let handle = spawn_test(prefix, 0).expect("spawn instance with rejected cache");
        assert_eq!(bump_value(&handle.call(bump_job())), 123.0);
    }

    #[test]
    fn a_call_that_taints_its_instance_leaves_no_code_cache() {
        sandbox::init_platform();
        let prefix = prefix_of("export function bump() { for (;;) {} }");
        let handle = spawn_test(Arc::clone(&prefix), 0).expect("spawn instance");
        let mut job = bump_job();
        job.limits.cpu_time_ms = 20;
        let out = handle.call(job);
        assert!(out.tainted, "the CPU limit ends the instance");
        drop(handle);
        // The instance holds the other reference until its last turn ends.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while Arc::strong_count(&prefix) > 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "instance still running"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(prefix.code_cache.get().is_none());
    }

    const TEST_MB: u64 = 1024 * 1024;
    /// A plausible per-run heap cap for tests exercising the latch, not the
    /// admission line (registries here use hard line 0 unless stated).
    const TEST_CAP: u64 = 128 * TEST_MB;

    /// Test caps: one number, used as both lines — the soft line only
    /// matters where a test says so, via [`acquire_caps`].
    fn caps(cap: u64) -> HeapCaps {
        HeapCaps {
            soft_bytes: cap,
            hard_bytes: cap,
        }
    }

    fn acquire(reg: &WarmRegistry, prefix: &str, cap: u64) -> Acquired {
        acquire_caps(reg, prefix, caps(cap))
    }

    fn acquire_caps(reg: &WarmRegistry, prefix: &str, caps: HeapCaps) -> Acquired {
        reg.acquire(
            prefix,
            0,
            caps,
            true,
            &|| spawn_test(counter_prefix(), 0),
            &|| true,
        )
    }

    fn att(acquired: Acquired) -> AttachedInstance {
        match acquired {
            Acquired::Attached(a) => a,
            Acquired::Cold(_) => panic!("expected Attached, got Cold"),
            Acquired::Refused(msg) => panic!("expected Attached, got Refused: {msg}"),
            Acquired::RefusedCpu => panic!("expected Attached, got RefusedCpu"),
            Acquired::Denied(refusal) => panic!("expected Attached, got Denied: {refusal:?}"),
        }
    }

    fn call_via(a: &AttachedInstance, job: CallJob) -> sandbox::CallOutcome {
        call_via_at(a, job).0
    }

    /// The outcome, and when the core gave it.
    fn call_via_at(a: &AttachedInstance, mut job: CallJob) -> (sandbox::CallOutcome, Instant) {
        let (tx, rx) = crossbeam_channel::bounded(1);
        job.release = Some(Box::new(move |outcome| {
            tx.send((outcome, Instant::now())).ok();
        }));
        a.sender()
            .send(sandbox::RoutedEvent::new(
                0,
                sandbox::RunEvent::Job(Box::new(job)),
            ))
            .expect("instance accepts the job");
        rx.recv().expect("instance answers")
    }

    /// Release with the outcome's real telemetry (a clean prefix run).
    fn release_outcome(
        reg: &WarmRegistry,
        prefix: &str,
        a: &AttachedInstance,
        out: &sandbox::CallOutcome,
    ) {
        let cpu = match &out.result {
            Ok(o) => o.cpu_time_ms,
            Err(f) => f.cpu_time_ms,
        };
        reg.release(
            prefix,
            a.id,
            out.tainted,
            out.memory_bytes.unwrap(),
            0.0,
            cpu,
            true,
        );
    }

    #[test]
    fn slot_allowance_recomputes_early_then_every_32() {
        let registry = WarmRegistry::new(0, 0);
        let mut inner = registry.inner.lock().unwrap();
        let mut recomputed = Vec::new();
        for n in 1..=96 {
            inner.note_slot_sample(None, 100.0, 1.0);
            if inner.releases_since_recompute == 0 {
                recomputed.push(n);
            }
        }
        assert_eq!(recomputed, [1, 2, 4, 8, 16, 32, 64, 96]);
    }

    #[test]
    fn early_recompute_grows_the_allowance_at_most_50x() {
        assert_eq!(early_capped(5000, 2, 1, 1), 100);
    }

    #[test]
    fn early_cap_base_is_at_least_cores() {
        assert_eq!(early_capped(5000, 0, 1, 1), 50);
    }

    #[test]
    fn early_recompute_shrinks_without_a_cap() {
        assert_eq!(early_capped(3, 100_000, 1, 1), 3);
    }

    #[test]
    fn recompute_from_completion_32_is_not_capped() {
        assert_eq!(early_capped(5000, 1, 1, RECOMPUTE_EVERY - 1), 50);
        assert_eq!(early_capped(5000, 1, 1, RECOMPUTE_EVERY), 5000);
    }

    #[test]
    fn registry_reuses_a_released_instance() {
        sandbox::init_platform();
        let registry = WarmRegistry::new(0, 0);
        let a1 = att(acquire(&registry, "p0", TEST_CAP));
        let outcome = call_via(&a1, bump_job());
        assert_eq!(bump_value(&outcome), 1.0);
        release_outcome(&registry, "p0", &a1, &outcome);

        // Same prefix again: the idle instance comes back, state intact.
        let a2 = att(acquire(&registry, "p0", TEST_CAP));
        assert_eq!(a2.id, a1.id, "the idle instance must be reused");
        let outcome = call_via(&a2, bump_job());
        assert_eq!(bump_value(&outcome), 2.0);
        release_outcome(&registry, "p0", &a2, &outcome);
    }

    #[test]
    fn tainted_release_discards_the_instance() {
        sandbox::init_platform();
        let registry = WarmRegistry::new(0, 0);
        let a1 = att(acquire(&registry, "p0", TEST_CAP));
        let outcome = call_via(&a1, bump_job());
        registry.release(
            "p0",
            a1.id,
            true,
            outcome.memory_bytes.unwrap(),
            0.0,
            0.0,
            true,
        );

        // Nothing idle — the next acquire spawns fresh, state reset.
        let a2 = att(acquire(&registry, "p0", TEST_CAP));
        assert_ne!(a2.id, a1.id, "a tainted instance must not be reused");
        let outcome = call_via(&a2, bump_job());
        assert_eq!(bump_value(&outcome), 1.0, "fresh instance, fresh state");
        release_outcome(&registry, "p0", &a2, &outcome);
    }

    // ── The soft line ──────────────────────────────────────────────────────

    #[test]
    fn one_finish_over_the_soft_line_keeps_the_instance() {
        let registry = WarmRegistry::new(0, 0);
        let a = att(acquire(&registry, "p", TEST_CAP));
        registry.release("p", a.id, false, TEST_CAP + TEST_MB, 0.0, 0.0, true);
        assert_eq!(
            registry.stats().warm_idle,
            1,
            "a single crossing is a spike, not a leak"
        );
    }

    #[test]
    fn two_finishes_in_a_row_over_the_soft_line_retire_the_instance() {
        let registry = WarmRegistry::new(0, 0);
        let a1 = att(acquire(&registry, "p", TEST_CAP));
        registry.release("p", a1.id, false, TEST_CAP + TEST_MB, 0.0, 0.0, true);
        let a2 = att(acquire(&registry, "p", TEST_CAP));
        assert_eq!(a2.id, a1.id, "still reusable after one strike");
        registry.release("p", a2.id, false, TEST_CAP + TEST_MB, 0.0, 0.0, true);
        let stats = registry.stats();
        assert_eq!(
            (stats.warm_idle, stats.warm_busy),
            (0, 0),
            "retired on the second strike — idle, so it drops at once"
        );
    }

    #[test]
    fn the_soft_line_compares_objects_plus_buffers() {
        // A real instance holding 16 MB of objects plus 24 MB of buffers:
        // neither alone crosses a 32 MB soft line, the total does.
        sandbox::init_platform();
        let registry = WarmRegistry::new(0, 0);
        let soft = 32 * TEST_MB;
        let lines = HeapCaps {
            soft_bytes: soft,
            hard_bytes: 128 * TEST_MB,
        };
        let prefix = Arc::new(PrefixData {
            code: "let n = 0\nexport function bump() {\n\
                   let s = 'x'.repeat(1024 * 1024)\n\
                   while (s.length < 16 * 1024 * 1024) s = s + s\n\
                   s.charCodeAt(s.length - 1)\n\
                   globalThis.keep = [s, new Uint8Array(24 << 20)]\n\
                   return ++n }"
                .to_string(),
            id: 0,
            filename: None,
            hash: [0; 16],
            heap: crate::types::HeapLimits {
                soft_memory_mb: 32,
                hard_memory_mb: 128,
            },
            globals: Vec::new(),
            declared_globals: Vec::new(),
            declared_imports: Vec::new(),
            code_cache: Default::default(),
        });
        let spawn = || spawn_test(Arc::clone(&prefix), 128);
        let mut seen = Vec::new();
        for _ in 0..3 {
            let a = att(registry.acquire("p", 0, lines, true, &spawn, &|| true));
            let out = call_via(&a, bump_job());
            assert!(!out.tainted, "between the lines nobody fails");
            assert!(
                out.memory_bytes.unwrap() > soft,
                "{}",
                out.memory_bytes.unwrap()
            );
            seen.push(bump_value(&out));
            release_outcome(&registry, "p", &a, &out);
        }
        assert_eq!(seen, [1.0, 2.0, 1.0], "retired after two finishes over");
    }

    #[test]
    fn dropped_buffers_are_collected_before_the_soft_line_counts_them() {
        // Each call drops a 10 MB buffer. Measured without the collection: the
        // 4th call took a strike for memory it did not hold, and the 5th was
        // stopped by the buffer budget in the middle of its step.
        sandbox::init_platform();
        let registry = WarmRegistry::new(0, 0);
        let soft = 32 * TEST_MB;
        let lines = HeapCaps {
            soft_bytes: soft,
            hard_bytes: 48 * TEST_MB,
        };
        let prefix = Arc::new(PrefixData {
            code: "let n = 0\nexport function bump() {\n\
                   new Uint8Array(10 << 20).fill(1)\n\
                   return ++n }"
                .to_string(),
            id: 0,
            filename: None,
            hash: [0; 16],
            heap: crate::types::HeapLimits {
                soft_memory_mb: 32,
                hard_memory_mb: 48,
            },
            globals: Vec::new(),
            declared_globals: Vec::new(),
            declared_imports: Vec::new(),
            code_cache: Default::default(),
        });
        let spawn = || spawn_test(Arc::clone(&prefix), 48);
        for expected in 1..=12 {
            let a = att(registry.acquire("p", 0, lines, true, &spawn, &|| true));
            let out = call_via(&a, bump_job());
            assert!(!out.tainted, "call {expected} failed");
            assert!(
                out.memory_bytes.unwrap() <= soft,
                "{}",
                out.memory_bytes.unwrap()
            );
            assert_eq!(bump_value(&out), f64::from(expected), "never retired");
            release_outcome(&registry, "p", &a, &out);
        }
    }

    /// Each call drops a 30 MB buffer, more than the band. Measured before the
    /// fix: every 2nd call failed at memoryMb 32, every 3rd at 64.
    #[test]
    fn a_dropped_buffer_bigger_than_the_band_never_fails_a_call() {
        sandbox::init_platform();
        for (soft_mb, hard_mb) in [(32u32, 48u32), (64, 87)] {
            let registry = WarmRegistry::new(0, 0);
            let lines = HeapCaps {
                soft_bytes: u64::from(soft_mb) * TEST_MB,
                hard_bytes: u64::from(hard_mb) * TEST_MB,
            };
            let prefix = Arc::new(PrefixData {
                code: "let n = 0\nexport function bump() {\n\
                       new Uint8Array(30 << 20).fill(1)\n\
                       return ++n }"
                    .to_string(),
                id: 0,
                filename: None,
                hash: [0; 16],
                heap: crate::types::HeapLimits {
                    soft_memory_mb: soft_mb,
                    hard_memory_mb: hard_mb,
                },
                globals: Vec::new(),
                declared_globals: Vec::new(),
                declared_imports: Vec::new(),
                code_cache: Default::default(),
            });
            let spawn = || spawn_test(Arc::clone(&prefix), hard_mb);
            for expected in 1..=12 {
                let a = att(registry.acquire("p", 0, lines, true, &spawn, &|| true));
                let out = call_via(&a, bump_job());
                assert!(!out.tainted, "memoryMb {soft_mb}: call {expected} failed");
                assert_eq!(bump_value(&out), f64::from(expected), "never retired");
                release_outcome(&registry, "p", &a, &out);
            }
        }
    }

    #[test]
    fn a_finish_under_the_soft_line_clears_the_strike() {
        let registry = WarmRegistry::new(0, 0);
        let a1 = att(acquire(&registry, "p", TEST_CAP));
        registry.release("p", a1.id, false, TEST_CAP + TEST_MB, 0.0, 0.0, true);
        let a2 = att(acquire(&registry, "p", TEST_CAP));
        registry.release("p", a2.id, false, TEST_MB, 0.0, 0.0, true);
        let a3 = att(acquire(&registry, "p", TEST_CAP));
        registry.release("p", a3.id, false, TEST_CAP + TEST_MB, 0.0, 0.0, true);
        assert_eq!(
            registry.stats().warm_idle,
            1,
            "strikes must be consecutive to retire"
        );
    }

    #[test]
    fn a_retiring_instance_keeps_serving_its_co_residents() {
        let registry = WarmRegistry::new(0, 0);
        let a1 = att(acquire(&registry, "p", TEST_CAP));
        registry.release("p", a1.id, false, TEST_CAP + TEST_MB, 0.0, 0.0, true);
        // Two runs land on the instance; the first pushes it to two strikes
        // while the second is still in flight.
        let a2 = att(acquire(&registry, "p", TEST_CAP));
        let a3 = att(acquire(&registry, "p", TEST_CAP));
        assert_eq!(a3.id, a2.id, "both runs share the instance");
        registry.release("p", a2.id, false, TEST_CAP + TEST_MB, 0.0, 0.0, true);
        assert_eq!(
            registry.stats().warm_busy,
            1,
            "retired but not dropped — the co-resident is still running"
        );
        let a4 = att(acquire(&registry, "p", TEST_CAP));
        assert_ne!(a4.id, a3.id, "a retired instance takes no new joins");
        registry.release("p", a3.id, false, TEST_MB, 0.0, 0.0, true);
        registry.release("p", a4.id, false, TEST_MB, 0.0, 0.0, true);
        assert_eq!(
            registry.stats().warm_idle,
            1,
            "the retired instance drops when its last run leaves"
        );
    }

    #[test]
    fn no_soft_line_means_no_retirement_however_big_the_heap() {
        let registry = WarmRegistry::new(0, 0);
        let manual = HeapCaps {
            soft_bytes: 0,
            hard_bytes: TEST_CAP,
        };
        for _ in 0..4 {
            let a = att(acquire_caps(&registry, "p", manual));
            registry.release("p", a.id, false, TEST_CAP * 4, 0.0, 0.0, true);
        }
        assert_eq!(
            registry.stats().warm_idle,
            1,
            "a hard-line-only cap has nothing to retire on"
        );
    }

    #[test]
    fn a_tainted_outcome_does_not_count_as_a_soft_strike() {
        let registry = WarmRegistry::new(0, 0);
        let a1 = att(acquire(&registry, "p", TEST_CAP));
        // Tainted already retires; the point is that the heap figure taken
        // after a terminate must not seed a strike on the NEXT instance.
        registry.release("p", a1.id, true, TEST_CAP * 4, 0.0, 0.0, true);
        let a2 = att(acquire(&registry, "p", TEST_CAP));
        registry.release("p", a2.id, false, TEST_CAP + TEST_MB, 0.0, 0.0, true);
        assert_eq!(registry.stats().warm_idle, 1, "fresh instance, one strike");
    }

    #[test]
    fn instances_with_different_soft_lines_are_not_shared() {
        let registry = WarmRegistry::new(0, 0);
        let managed = HeapCaps {
            soft_bytes: TEST_CAP,
            hard_bytes: TEST_CAP + 32 * TEST_MB,
        };
        let manual = HeapCaps {
            soft_bytes: 0,
            hard_bytes: TEST_CAP + 32 * TEST_MB,
        };
        let a1 = att(acquire_caps(&registry, "p", managed));
        registry.release("p", a1.id, false, TEST_MB, 0.0, 0.0, true);
        let a2 = att(acquire_caps(&registry, "p", manual));
        assert_ne!(
            a2.id, a1.id,
            "same hard line, different soft line — not interchangeable"
        );
    }

    // ── Join vs spawn ──────────────────────────────────────────────────────
    //
    // Accounting-only: instances are spawned but never called (an instance
    // builds its isolate on its first job); `running` stands in for a queued turn.

    fn running(reg: &WarmRegistry, prefix: &str, id: u64, on: bool) {
        let inner = reg.inner.lock().unwrap();
        let inst = inner.prefixes[prefix]
            .instances
            .iter()
            .find(|i| i.id == id)
            .expect("the instance is pooled");
        inst.handle.msgs.set_queued_for_test(on);
    }

    fn acquire_busy_cores(reg: &WarmRegistry, prefix: &str) -> Acquired {
        reg.acquire(
            prefix,
            0,
            caps(TEST_CAP),
            false,
            &|| spawn_test(counter_prefix(), 0),
            &|| true,
        )
    }

    #[test]
    fn a_call_joins_an_instance_that_is_not_running_js() {
        let registry = WarmRegistry::new(0, 0);
        let a1 = att(acquire(&registry, "p", TEST_CAP));
        // a1 waits on I/O: its instance runs no JS, so it takes the call.
        let a2 = att(acquire(&registry, "p", TEST_CAP));
        assert_eq!(a2.id, a1.id, "a waiting instance takes the next call");
        let stats = registry.stats();
        assert_eq!(stats.warm_busy, 1);
        assert_eq!(stats.warm_runs, 2);
        registry.release("p", a1.id, false, TEST_MB, 0.0, 0.0, true);
        registry.release("p", a2.id, false, TEST_MB, 0.0, 0.0, true);
        assert_eq!(registry.stats().warm_idle, 1);
    }

    #[test]
    fn another_instance_starts_when_every_instance_runs_js_and_a_core_is_free() {
        let registry = WarmRegistry::new(0, 0);
        registry.inner.lock().unwrap().cores = 4;
        let a1 = att(acquire(&registry, "p", TEST_CAP));
        running(&registry, "p", a1.id, true);
        let a2 = att(acquire(&registry, "p", TEST_CAP));
        assert_ne!(a2.id, a1.id, "all run JS and a core is free: spawn");
        assert_eq!(registry.stats().warm_busy, 2);
        registry.release("p", a1.id, false, TEST_MB, 0.0, 0.0, true);
        registry.release("p", a2.id, false, TEST_MB, 0.0, 0.0, true);
    }

    #[test]
    fn without_a_free_core_the_call_waits_behind_the_fewest_runs() {
        let registry = WarmRegistry::new(0, 0);
        registry.inner.lock().unwrap().cores = 4;
        let a1 = att(acquire(&registry, "p", TEST_CAP));
        running(&registry, "p", a1.id, true);
        let b1 = att(acquire(&registry, "p", TEST_CAP));
        running(&registry, "p", b1.id, true);
        let b2 = att(acquire_busy_cores(&registry, "p"));
        assert_eq!(b2.id, b1.id, "ties go to the most recently used");
        let a2 = att(acquire_busy_cores(&registry, "p"));
        assert_eq!(a2.id, a1.id, "the instance with fewer runs takes it");
        assert_eq!(registry.stats().warm_busy, 2, "no core free: no spawn");
        for id in [a1.id, a2.id, b1.id, b2.id] {
            registry.release("p", id, false, TEST_MB, 0.0, 0.0, true);
        }
    }

    #[test]
    fn the_most_recently_used_free_instance_takes_the_call() {
        let registry = WarmRegistry::new(0, 0);
        registry.inner.lock().unwrap().cores = 4;
        let a = att(acquire(&registry, "p", TEST_CAP));
        running(&registry, "p", a.id, true);
        let b = att(acquire(&registry, "p", TEST_CAP));
        running(&registry, "p", b.id, true);
        let c = att(acquire(&registry, "p", TEST_CAP));
        assert_ne!(c.id, b.id);
        running(&registry, "p", a.id, false);
        registry.release("p", c.id, false, TEST_MB, 0.0, 0.0, true);
        // a (busy, not in JS) and c (idle) are free; c's release stamped it last.
        let next = att(acquire(&registry, "p", TEST_CAP));
        assert_eq!(next.id, c.id, "most recently used, not round robin");
        running(&registry, "p", b.id, false);
        for id in [a.id, b.id, next.id] {
            registry.release("p", id, false, TEST_MB, 0.0, 0.0, true);
        }
    }

    #[test]
    fn a_prefix_runs_at_most_cores_instances() {
        let registry = WarmRegistry::new(0, 0);
        let mut ids = Vec::new();
        registry.inner.lock().unwrap().cores = 3;
        for _ in 0..3 {
            let a = att(acquire(&registry, "p", TEST_CAP));
            running(&registry, "p", a.id, true);
            ids.push(a.id);
        }
        let over = att(acquire(&registry, "p", TEST_CAP));
        assert!(ids.contains(&over.id), "one instance per core at most");
        assert_eq!(registry.stats().warm_busy, 3);
        ids.push(over.id);
        for id in ids {
            registry.release("p", id, false, TEST_MB, 0.0, 0.0, true);
        }
    }

    #[test]
    fn the_memory_wall_joins_instead_of_refusing() {
        // A spawn is due but the admission line refuses the isolate: below
        // the budget the run joins the busy instance.
        let registry = WarmRegistry::new(880 * TEST_MB, 900 * TEST_MB);
        registry.set_usage_for_test(800 * TEST_MB);
        let cap = 64 * TEST_MB;
        let a1 = att(acquire(&registry, "p", cap));
        running(&registry, "p", a1.id, true);
        // A further isolate would cross the line (850 + 64 > 900).
        registry.set_usage_for_test(850 * TEST_MB);
        let a2 = att(acquire(&registry, "p", cap));
        assert_eq!(a2.id, a1.id, "below the budget the run joins");
        registry.release("p", a1.id, false, cap, 0.0, 0.0, true);
        registry.release("p", a2.id, false, cap, 0.0, 0.0, true);
    }

    #[test]
    fn a_join_at_the_budget_is_refused() {
        let registry = WarmRegistry::new(100 * TEST_MB, 0);
        registry.inner.lock().unwrap().cores = 1;
        registry.set_usage_for_test(50 * TEST_MB);
        let a1 = att(acquire(&registry, "p", TEST_CAP));
        let a2 = att(acquire(&registry, "p", TEST_CAP));
        assert_eq!(a2.id, a1.id, "below the budget a call joins");
        registry.set_usage_for_test(100 * TEST_MB);
        for js in [false, true] {
            running(&registry, "p", a1.id, js);
            let Acquired::Refused(msg) = acquire(&registry, "p", TEST_CAP) else {
                panic!("a join at the budget must be refused (running JS: {js})");
            };
            assert!(
                msg.contains("join a busy warm instance")
                    && msg.contains("(100 MB) is at or above the budget (100 MB"),
                "message names the join and the budget: {msg}"
            );
        }
        assert_eq!(registry.stats().warm_runs, 2, "a refusal takes nothing");
        running(&registry, "p", a1.id, false);
        registry.release("p", a1.id, false, TEST_MB, 0.0, 0.0, true);
        registry.release("p", a2.id, false, TEST_MB, 0.0, 0.0, true);
    }

    #[test]
    fn at_the_budget_an_idle_instance_is_taken_over_a_waiting_one() {
        let registry = WarmRegistry::new(100 * TEST_MB, 0);
        registry.inner.lock().unwrap().cores = 4;
        registry.set_usage_for_test(50 * TEST_MB);
        let mut ids = Vec::new();
        for _ in 0..3 {
            let i = att(acquire(&registry, "p", TEST_CAP));
            running(&registry, "p", i.id, true);
            ids.push(i.id);
        }
        let (a, idle) = (ids[0], [ids[1], ids[2]]);
        for id in idle {
            running(&registry, "p", id, false);
            registry.release("p", id, false, TEST_MB, 0.0, 0.0, true);
        }
        // a waits on I/O and is the most recently used.
        running(&registry, "p", a, false);
        {
            let mut inner = registry.inner.lock().unwrap();
            let inst = inner.prefixes.get_mut("p").unwrap();
            let inst = inst.instances.iter_mut().find(|i| i.id == a).unwrap();
            inst.handle.last_used = Instant::now();
        }
        // The pass evicts one idle instance; the other takes the call.
        registry.set_usage_for_test(100 * TEST_MB);
        let next = att(acquire(&registry, "p", TEST_CAP));
        assert!(
            idle.contains(&next.id),
            "at the budget only idle reuse is open"
        );
        registry.release("p", next.id, false, TEST_MB, 0.0, 0.0, true);
        registry.release("p", a, false, TEST_MB, 0.0, 0.0, true);
    }

    #[test]
    fn a_cap_mismatch_never_joins() {
        // Attach refuses a memoryMb mismatch; the mismatched run gets its
        // own isolate. Defensive: a prefix has one cap, so the public API
        // never produces a mismatch.
        let registry = WarmRegistry::new(0, 0);
        let a1 = att(acquire(&registry, "p", 64 * TEST_MB));
        let a2 = att(acquire(&registry, "p", 128 * TEST_MB));
        assert_ne!(a1.id, a2.id);
        registry.release("p", a1.id, false, 0, 0.0, 0.0, true);
        registry.release("p", a2.id, false, 0, 0.0, 0.0, true);
    }

    // ── Admission line ─────────────────────────────────────────────────────

    #[test]
    fn the_admission_line_refuses_new_isolates_but_never_reuse() {
        // Hard line 900 MB, usage 800: a 128 MB isolate no longer fits
        // (928 > 900) while a 64 MB one does.
        let registry = WarmRegistry::new(0, 900 * TEST_MB).with_derived_line();
        registry.set_usage_for_test(800 * TEST_MB);
        let Acquired::Refused(msg) = acquire(&registry, "p", TEST_CAP) else {
            panic!("128 MB run at 800/900 MB must be refused");
        };
        assert!(
            msg.contains("admission line"),
            "message names the line: {msg}"
        );
        assert!(
            msg.contains("measured iso4 memory (800 MB)"),
            "message names the iso4 meter: {msg}"
        );
        // The reader can reconstruct the whole calculation: the explicit sum,
        // the line's derivation inputs, and the cap that would still fit.
        assert!(
            msg.contains("totals 928 MB"),
            "message states the sum: {msg}"
        );
        assert!(
            msg.contains("90% of (container limit 1128 MB minus host reserve 128 MB)"),
            "message derives the line: {msg}"
        );
        assert!(
            msg.contains("admissible right now is 100 MB"),
            "message states the headroom: {msg}"
        );
        // A hand-set line has no formula to show.
        let hand_set = WarmRegistry::new(0, 900 * TEST_MB);
        hand_set.set_usage_for_test(800 * TEST_MB);
        let Acquired::Refused(msg) = acquire(&hand_set, "p", TEST_CAP) else {
            panic!("128 MB run at 800/900 MB must be refused");
        };
        assert!(
            msg.contains("crossing the admission line of 900 MB (set by the embedder)"),
            "message names the embedder: {msg}"
        );
        assert!(!msg.contains("container limit"), "no derivation: {msg}");
        let small = att(acquire(&registry, "p", 64 * TEST_MB));
        registry.release("p", small.id, false, 0, 0.0, 0.0, true);

        // Reuse is never admission-gated: the idle 64 MB instance serves
        // its next run even though a new isolate would be refused.
        registry.set_usage_for_test(890 * TEST_MB);
        let again = att(acquire(&registry, "p", 64 * TEST_MB));
        assert_eq!(again.id, small.id);

        let stats = registry.stats();
        assert_eq!(stats.oneoff_running, 0);
        assert_eq!(stats.warm_busy, 1);
        assert_eq!(stats.hard_line_bytes, 900 * TEST_MB);
        registry.release("p", again.id, false, 0, 0.0, 0.0, true);
    }

    #[test]
    fn a_200_mb_reserve_on_512_mb_admits_about_281_mb_of_iso4_memory() {
        // Line for 512 MB limit - 200 MB reserve; sample + cap above it is refused.
        let line = 312 * TEST_MB / 10 * 9; // ~280.8 MB
        let registry = WarmRegistry::new(0, line);
        let cap = 24 * TEST_MB;
        registry.set_usage_for_test(256 * TEST_MB);
        registry
            .reserve_oneoff(cap)
            .expect("256 + 24 = 280 MB fits under the ~280.8 MB line");
        registry.release_oneoff(cap, false, 0.0, 0.0);
        registry.set_usage_for_test(257 * TEST_MB);
        assert!(
            registry.reserve_oneoff(cap).is_err(),
            "257 + 24 = 281 MB crosses the ~280.8 MB line"
        );
    }

    #[test]
    fn one_off_runs_hit_the_same_admission_line() {
        let registry = WarmRegistry::new(0, 900 * TEST_MB);
        registry.set_usage_for_test(800 * TEST_MB);
        assert!(registry.reserve_oneoff(TEST_CAP).is_err());
        assert_eq!(
            registry.stats().oneoff_running,
            0,
            "refusal takes no counters"
        );
        registry
            .reserve_oneoff(64 * TEST_MB)
            .expect("a smaller run fits");
        assert_eq!(registry.stats().oneoff_running, 1);
        registry.release_oneoff(64 * TEST_MB, false, 0.0, 0.0);

        // Usage past the line itself: the message says nothing fits instead
        // of naming a largest admissible cap.
        registry.set_usage_for_test(950 * TEST_MB);
        let Err(Refusal::Capacity(msg)) = registry.reserve_oneoff(64 * TEST_MB) else {
            panic!("usage over the line must refuse any capped run");
        };
        assert!(
            msg.contains("no heap ceiling fits under the line"),
            "message reports zero headroom: {msg}"
        );
    }

    #[test]
    fn an_uncapped_run_is_refused_from_the_budget_mark() {
        // memoryMb: 0 has no arithmetic against the line — the budget is
        // its refusal mark. Below it: admitted.
        let registry = WarmRegistry::new(100 * TEST_MB, 900 * TEST_MB);
        registry.set_usage_for_test(50 * TEST_MB);
        let a = att(acquire(&registry, "p", 0));
        registry.release("p", a.id, false, 0, 0.0, 0.0, true);

        registry.set_usage_for_test(100 * TEST_MB);
        // "p"'s idle instance was shed by the pass above the mark; a fresh
        // uncapped isolate for "q" must be refused.
        let Acquired::Refused(msg) = acquire(&registry, "q", 0) else {
            panic!("uncapped run at the budget must be refused");
        };
        assert!(msg.contains("uncapped"), "message names the cause: {msg}");
        assert!(
            msg.contains("at or above the budget (100 MB, set by memoryBudgetMb)"),
            "message states the budget and its knob: {msg}"
        );
        assert!(registry.reserve_oneoff(0).is_err(), "one-offs identically");
    }

    // ── Watermarks and eviction ────────────────────────────────────────────

    #[test]
    fn shedding_degenerates_to_lru_with_equal_heaps() {
        // Zero heaps → every score is 0 → the pick falls back to the
        // longest-idle, i.e. plain LRU, exactly the celld order.
        let registry = WarmRegistry::new(100 * TEST_MB, 0);
        registry.set_usage_for_test(10 * TEST_MB);
        let a = att(acquire(&registry, "a", TEST_CAP));
        registry.release("a", a.id, false, 0, 0.0, 0.0, true);
        let b = att(acquire(&registry, "b", TEST_CAP));
        registry.release("b", b.id, false, 0, 0.0, 0.0, true);

        // Usage reaches the mark: the pass sheds one (2 idle / 10 → min 1),
        // and it must be "a" — released first, idle longest.
        registry.set_usage_for_test(100 * TEST_MB);
        registry.reserve_oneoff(TEST_CAP).unwrap();
        registry.release_oneoff(TEST_CAP, false, 0.0, 0.0);
        let stats = registry.stats();
        assert_eq!(stats.warm_idle, 1);
        assert_eq!(stats.per_prefix, vec![("b".to_string(), 1, 0)]);
    }

    #[test]
    fn without_a_budget_nothing_is_ever_evicted() {
        // Watermarks disabled (budget 0) and no count cap exists: any
        // number of prefixes stays resident, one-off traffic evicts nothing.
        let registry = WarmRegistry::new(0, 0);
        let mut ids = Vec::new();
        for prefix in ["a", "b", "c", "d"] {
            let a = att(acquire(&registry, prefix, TEST_CAP));
            ids.push((prefix, a.id));
            registry.release(prefix, a.id, false, 0, 0.0, 0.0, true);
        }
        registry.reserve_oneoff(TEST_CAP).unwrap();
        registry.release_oneoff(TEST_CAP, false, 0.0, 0.0);
        for (prefix, id) in ids {
            let again = att(acquire(&registry, prefix, TEST_CAP));
            assert_eq!(again.id, id, "warmth survives untouched");
            registry.release(prefix, id, false, 0, 0.0, 0.0, true);
        }
    }

    #[test]
    fn stats_preserve_pressure_victim_and_live_reuse() {
        for reads in 0..=2 {
            let registry = WarmRegistry::new(100 * TEST_MB, 0);
            registry.set_usage_for_test(50 * TEST_MB);
            let gone = att(acquire(&registry, "gone", TEST_CAP));
            let live = att(acquire(&registry, "live", TEST_CAP));
            registry.release("gone", gone.id, false, 64 * TEST_MB, 0.0, 0.0, true);
            registry.release("live", live.id, false, TEST_MB, 0.0, 0.0, true);
            {
                let mut inner = registry.inner.lock().unwrap();
                let retired = &mut inner.prefixes.get_mut("gone").unwrap().instances[0];
                retired.handle.last_used -= std::time::Duration::from_secs(1);
                retired.handle.load.mark_retired();
            }

            registry.set_usage_for_test(100 * TEST_MB);
            for _ in 0..reads {
                registry.stats();
                let load = registry.load();
                assert_eq!((load.instances, load.idle_bytes), (1, TEST_MB));
            }
            // One eviction at the mark. Flat RSS prevents another on release or acquire.
            registry.reserve_oneoff(TEST_CAP).unwrap();
            {
                let inner = registry.inner.lock().unwrap();
                assert!(inner.prefixes["gone"].instances.is_empty());
                assert_eq!(inner.prefixes["live"].instances.len(), 1, "reads = {reads}");
            }
            registry.release_oneoff(TEST_CAP, false, 0.0, 0.0);
            assert_eq!(att(acquire(&registry, "live", TEST_CAP)).id, live.id);
        }
    }

    #[test]
    fn shedding_evicts_the_highest_scored_victim() {
        // Budget 100 MB = the mark; release line 80 MB. Two idle instances:
        // "big" released later with a 1 GB heap claim, "small" earlier with
        // 1 KB — the score (heap × idle) must pick "big" despite its youth.
        let registry = WarmRegistry::new(100 * TEST_MB, 0);
        registry.set_usage_for_test(10 * TEST_MB);
        let small = att(acquire(&registry, "small", TEST_CAP));
        registry.release("small", small.id, false, 1_000, 0.0, 0.0, true);
        let big = att(acquire(&registry, "big", TEST_CAP));
        registry.release("big", big.id, false, 1024 * TEST_MB, 0.0, 0.0, true);

        registry.set_usage_for_test(100 * TEST_MB);
        // Any registry event runs the pressure pass: idle 2 → shed 1.
        registry.reserve_oneoff(TEST_CAP).unwrap();
        let stats = registry.stats();
        assert!(stats.under_pressure);
        assert!(registry.load().under_pressure);
        assert_eq!(stats.warm_idle, 1);
        assert_eq!(stats.per_prefix, vec![("small".to_string(), 1, 0)]);

        // Same usage on the next event: flat sample → futility stops the
        // walk, "small" survives.
        registry.release_oneoff(TEST_CAP, false, 0.0, 0.0);
        assert_eq!(registry.stats().warm_idle, 1);

        // The latch holds between the release line (80) and the mark, and
        // a moved sample re-arms the walk — it takes the last idle one.
        registry.set_usage_for_test(90 * TEST_MB);
        registry.reserve_oneoff(TEST_CAP).unwrap();
        registry.release_oneoff(TEST_CAP, false, 0.0, 0.0);
        let stats = registry.stats();
        assert!(stats.under_pressure);
        assert_eq!(stats.warm_idle, 0);

        registry.set_usage_for_test(80 * TEST_MB);
        registry.reserve_oneoff(TEST_CAP).unwrap();
        registry.release_oneoff(TEST_CAP, false, 0.0, 0.0);
        assert!(!registry.stats().under_pressure);
        assert!(!registry.load().under_pressure);
    }

    /// Three idle instances, "big" (4 MB) before "mid" (2) before "small" (1) in
    /// the order of eviction, and a run on "busy", whose instance (its id comes
    /// back) would go first if it were idle.
    fn three_idle_and_one_busy() -> (WarmRegistry, u64) {
        let registry = WarmRegistry::new(0, 0);
        // Idle for so long that the time between the releases does not count.
        let used = Instant::now() - Duration::from_secs(60);
        for (prefix, mb) in [("small", 1), ("big", 4), ("mid", 2)] {
            let a = att(acquire(&registry, prefix, TEST_CAP));
            registry.release(prefix, a.id, false, mb * TEST_MB, 0.0, 0.0, true);
            let mut inner = registry.inner.lock().unwrap();
            let entry = inner.prefixes.get_mut(prefix).unwrap();
            entry.instances[0].handle.last_used = used;
        }
        let busy = att(acquire(&registry, "busy", TEST_CAP)).id;
        let mut inner = registry.inner.lock().unwrap();
        let entry = inner.prefixes.get_mut("busy").unwrap();
        entry.instances[0].handle.memory_bytes = 8 * TEST_MB;
        entry.instances[0].handle.last_used = used;
        drop(inner);
        (registry, busy)
    }

    #[test]
    fn a_shed_drops_idle_instances_by_score_until_the_target_and_no_busy_one() {
        for (target, left) in [
            (0, &["big", "mid", "small"][..]),
            (1, &["mid", "small"]),
            (4 * TEST_MB, &["mid", "small"]),
            (4 * TEST_MB + 1, &["small"]),
            (6 * TEST_MB, &["small"]),
            (6 * TEST_MB + 1, &[]),
            (u64::MAX, &[]),
        ] {
            let (registry, busy) = three_idle_and_one_busy();
            registry.shed(target, || false);
            let stats = registry.stats();
            let idle = stats.per_prefix.iter().filter(|(_, idle, _)| *idle > 0);
            let idle: Vec<&str> = idle.map(|(id, ..)| id.as_str()).collect();
            assert_eq!(idle, left, "{target}");
            assert_eq!((stats.warm_idle, stats.warm_runs), (left.len(), 1));
            assert_eq!(registry.load().instances, left.len() + 1);
            assert_eq!(registry.load().idle_bytes, stats.idle_memory_bytes);
            // The run's instance goes on, also for the next one.
            registry.release("busy", busy, false, TEST_MB, 0.0, 0.0, true);
            assert_eq!(att(acquire(&registry, "busy", TEST_CAP)).id, busy);
        }
    }

    fn retire(registry: &WarmRegistry, prefix: &str) {
        registry.inner.lock().unwrap().prefixes[prefix].instances[0]
            .handle
            .load
            .mark_retired();
    }

    #[test]
    fn a_shed_scores_last_call_bytes_but_credits_settled_bytes() {
        for (target, left) in [(TEST_MB, &["mid", "small"][..]), (TEST_MB + 1, &["small"])] {
            let (registry, _) = three_idle_and_one_busy();
            registry.inner.lock().unwrap().prefixes["big"].instances[0]
                .handle
                .load
                .publish_settled_memory(TEST_MB);
            assert_eq!(registry.load().idle_bytes, 4 * TEST_MB);
            registry.shed(target, || false);
            let stats = registry.stats();
            let idle = stats.per_prefix.iter().filter(|(_, idle, _)| *idle > 0);
            assert_eq!(idle.map(|(id, ..)| id.as_str()).collect::<Vec<_>>(), left);
        }
    }

    #[test]
    fn a_shed_credits_nothing_when_the_victim_retires_after_cleanup() {
        let (registry, _) = three_idle_and_one_busy();
        let mut inner = registry.inner.lock().unwrap();
        inner.drop_retired();
        // Idle settle can retire the victim without taking the registry lock.
        inner.prefixes["big"].instances[0]
            .handle
            .load
            .mark_retired();
        assert_eq!(evict_scored(&mut inner, Instant::now()), Some(0));
        assert!(inner.prefixes["big"].instances.is_empty());
        assert_eq!(inner.idle_total, 2);
    }

    #[test]
    fn a_shed_does_not_count_an_instance_that_retired_itself() {
        let (registry, _) = three_idle_and_one_busy();
        retire(&registry, "big");
        registry.shed(2 * TEST_MB, || false);
        let stats = registry.stats();
        assert_eq!((stats.warm_idle, stats.idle_memory_bytes), (1, TEST_MB));

        // Also when that happens after the first drop, here of "big".
        let (registry, _) = three_idle_and_one_busy();
        let mut dropped = 0;
        registry.shed(5 * TEST_MB, || {
            if dropped == 1 {
                retire(&registry, "mid");
            }
            dropped += 1;
            false
        });
        assert_eq!(registry.stats().warm_idle, 0, "small had to go as well");
    }

    #[test]
    fn a_shed_keeps_a_retired_instance_while_its_run_is_active() {
        let (registry, busy) = three_idle_and_one_busy();
        retire(&registry, "busy");
        registry.shed(1, || false);
        assert_eq!(registry.load().running, 1);
        assert_eq!(registry.stats().warm_idle, 2);
        registry.release("busy", busy, false, TEST_MB, 0.0, 0.0, true);
        assert_eq!(registry.load().running, 0);
    }

    #[test]
    fn a_shed_excludes_retired_idle_instances_from_its_initial_limit() {
        let (registry, busy) = three_idle_and_one_busy();
        retire(&registry, "small");
        let mut asked = 0;
        registry.shed(u64::MAX, || {
            asked += 1;
            if asked == 2 {
                registry.release("busy", busy, false, TEST_MB, 0.0, 0.0, true);
                // Score the newly idle instance between "mid" and the retired "small".
                let mut inner = registry.inner.lock().unwrap();
                let used = inner.prefixes["mid"].instances[0].handle.last_used;
                inner.prefixes.get_mut("busy").unwrap().instances[0]
                    .handle
                    .last_used = used - Duration::from_secs(1);
            }
            false
        });
        assert_eq!(registry.stats().warm_idle, 1);
    }

    #[test]
    fn a_shed_that_is_stopped_drops_no_more() {
        let (registry, _) = three_idle_and_one_busy();
        let mut asked = 0;
        registry.shed(u64::MAX, || {
            asked += 1;
            asked > 1
        });
        assert_eq!(registry.stats().warm_idle, 2);
    }

    #[test]
    fn a_shed_stops_at_the_initial_idle_count() {
        let (registry, busy) = three_idle_and_one_busy();
        let mut asked = 0;
        registry.shed(u64::MAX, || {
            asked += 1;
            if asked == 2 {
                registry.release("busy", busy, false, TEST_MB, 0.0, 0.0, true);
            }
            false
        });
        assert_eq!(registry.stats().warm_idle, 1);
    }

    #[test]
    fn a_shed_stopped_before_the_first_drop_leaves_the_ledger_alone() {
        let (registry, _) = three_idle_and_one_busy();
        retire(&registry, "big");
        registry.shed(u64::MAX, || true);
        assert_eq!(registry.inner.lock().unwrap().idle_total, 3);
    }

    #[test]
    fn a_shed_of_nothing_does_not_go_through_the_registry() {
        let (registry, _) = three_idle_and_one_busy();
        retire(&registry, "big");
        registry.shed(0, || panic!("nothing to drop"));
        assert_eq!(registry.inner.lock().unwrap().idle_total, 3);
    }

    #[test]
    fn shedding_degrades_new_warmth_to_cold_but_reuses_existing() {
        let registry = WarmRegistry::new(100 * TEST_MB, 0);
        registry.set_usage_for_test(10 * TEST_MB);
        let p = att(acquire(&registry, "p", TEST_CAP));
        registry.release("p", p.id, false, 1_000, 0.0, 0.0, true);
        let q = att(acquire(&registry, "q", TEST_CAP));
        registry.release("q", q.id, false, 1024 * TEST_MB, 0.0, 0.0, true);

        // At the mark: the pass takes "q" (highest score); reuse of "p"'s
        // existing warmth stays allowed — it adds no memory…
        registry.set_usage_for_test(100 * TEST_MB);
        let p_again = att(acquire(&registry, "p", TEST_CAP));
        assert_eq!(p_again.id, p.id);
        // …but nothing NEW may be pooled while the latch holds: "q" lost
        // its instance and degrades to a cold one-off (celld: a pressured
        // node serves on what it has, but must not build another heap).
        let Acquired::Cold(handle) = acquire(&registry, "q", TEST_CAP) else {
            panic!("under the latch a prefix without warmth goes cold");
        };
        let stats = registry.stats();
        assert_eq!(stats.oneoff_running, 1);
        assert_eq!(stats.warm_busy, 1);
        drop(handle);
        registry.release_oneoff(TEST_CAP, false, 0.0, 0.0);
        registry.release("p", p.id, false, TEST_MB, 0.0, 0.0, true);

        // Latch released (at/below 80% of the mark): normal pooling.
        registry.set_usage_for_test(50 * TEST_MB);
        assert!(matches!(
            acquire(&registry, "r", TEST_CAP),
            Acquired::Attached(_)
        ));
    }

    #[test]
    fn cold_accounting_balances_the_ledger() {
        let registry = WarmRegistry::new(100 * TEST_MB, 0);
        registry.set_usage_for_test(100 * TEST_MB);
        let Acquired::Cold(handle) = acquire(&registry, "p", TEST_CAP) else {
            panic!("under the latch the first isolate must be cold");
        };
        assert_eq!(registry.stats().oneoff_running, 1);
        assert_eq!(registry.load().max_cap_bytes, TEST_CAP);
        drop(handle);
        registry.release_oneoff(TEST_CAP, false, 0.0, 0.0);
        assert_eq!(registry.load().max_cap_bytes, 0);
        let stats = registry.stats();
        assert_eq!(stats.oneoff_running, 0);
        assert_eq!(stats.warm_busy, 0);
        assert_eq!(stats.warm_idle, 0);
        assert!(stats.per_prefix.is_empty());
    }

    #[test]
    fn stats_snapshot_counts_idle_busy_and_oneoff() {
        let registry = WarmRegistry::new(0, 0);
        registry.inner.lock().unwrap().cores = 4;
        // Two instances of "a" (the first runs JS, so the second spawns):
        // one stays busy, one is released idle with a known heap. Plus one
        // running one-off.
        let a1 = att(acquire(&registry, "a", TEST_CAP));
        running(&registry, "a", a1.id, true);
        let a2 = att(acquire(&registry, "a", TEST_CAP));
        assert_ne!(a1.id, a2.id);
        registry.release("a", a2.id, false, 1_000, 0.0, 0.0, true);
        registry.reserve_oneoff(TEST_CAP).unwrap();

        let stats = registry.stats();
        assert_eq!(stats.oneoff_running, 1);
        assert_eq!(stats.warm_busy, 1);
        assert_eq!(stats.warm_runs, 1);
        assert_eq!(stats.warm_idle, 1);
        assert_eq!(stats.idle_memory_bytes, 1_000);
        assert_eq!(stats.warm_budget_bytes, 0);
        assert_eq!(stats.per_prefix, vec![("a".to_string(), 1, 1)]);

        // Drain everything (tainted, so nothing is pooled): counts return
        // to zero and the per-prefix row disappears.
        registry.release_oneoff(TEST_CAP, false, 0.0, 0.0);
        registry.release("a", a1.id, true, 0, 0.0, 0.0, true);
        let a3 = att(acquire(&registry, "a", TEST_CAP));
        registry.release("a", a3.id, true, 0, 0.0, 0.0, true);
        let stats = registry.stats();
        assert_eq!(stats.oneoff_running, 0);
        assert_eq!(stats.warm_busy, 0);
        assert_eq!(stats.warm_runs, 0);
        assert_eq!(stats.warm_idle, 0);
        assert_eq!(stats.idle_memory_bytes, 0);
        assert!(stats.per_prefix.is_empty());
    }

    #[test]
    fn calls_on_one_instance_count_one_by_one() {
        let registry = WarmRegistry::new(0, 0);
        let first = att(acquire(&registry, "p", TEST_CAP));
        let second = att(acquire(&registry, "p", TEST_CAP));
        assert_eq!(
            second.id, first.id,
            "a waiting instance takes the next call"
        );
        registry.reserve_oneoff(0).unwrap();
        let load = registry.load();
        assert_eq!((load.instances, load.running), (2, 3));
        assert_eq!(registry.running(), 3);
        assert_eq!(registry.dispose_prefix("p"), (1, 2));
        registry.release("p", first.id, false, 0, 0.0, 0.0, true);
        assert_eq!(registry.running(), 2);
        assert_eq!(registry.dispose_prefix("p"), (1, 1));
        registry.release("p", first.id, false, 0, 0.0, 0.0, true);
        assert_eq!(registry.dispose_prefix("p"), (0, 0));
        registry.release_oneoff(0, false, 0.0, 0.0);
        assert_eq!(registry.running(), 0);
    }

    #[test]
    fn the_load_agrees_with_the_stats_and_names_the_largest_live_cap() {
        let registry = WarmRegistry::new(0, 0);
        registry.inner.lock().unwrap().cores = 4;
        registry.set_usage_for_test(77 * TEST_MB);
        let empty = ChildLoad {
            rss_bytes: 77 * TEST_MB,
            idle_bytes: 0,
            max_cap_bytes: 0,
            instances: 0,
            running: 0,
            under_pressure: false,
        };
        assert_eq!(registry.load(), empty);

        // "a" has a busy and an idle instance; of the four one-offs one is uncapped.
        // The busy one was idle before: its last reading must not count.
        let first = att(acquire(&registry, "a", 64 * TEST_MB));
        registry.release("a", first.id, false, 5_000, 0.0, 0.0, true);
        let a1 = att(acquire(&registry, "a", 64 * TEST_MB));
        assert_eq!(a1.id, first.id);
        running(&registry, "a", a1.id, true);
        let a2 = att(acquire(&registry, "a", 64 * TEST_MB));
        registry.release("a", a2.id, false, 1_000, 0.0, 0.0, true);
        registry.reserve_oneoff(32 * TEST_MB).unwrap();
        registry.reserve_oneoff(256 * TEST_MB).unwrap();
        registry.reserve_oneoff(256 * TEST_MB).unwrap();
        registry.reserve_oneoff(0).unwrap();
        let load = registry.load();
        assert_eq!(
            load,
            ChildLoad {
                rss_bytes: 77 * TEST_MB,
                idle_bytes: 1_000,
                max_cap_bytes: 256 * TEST_MB,
                instances: 6,
                running: 5,
                under_pressure: false,
            }
        );
        let stats = registry.stats();
        assert_eq!(load.rss_bytes, stats.rss_bytes);
        assert_eq!(load.idle_bytes, stats.idle_memory_bytes);
        assert_eq!(load.running, stats.oneoff_running + stats.warm_runs);
        assert_eq!(load.running, registry.running());
        assert_eq!(
            load.instances,
            stats.oneoff_running + stats.warm_busy + stats.warm_idle
        );

        // The cap falls only with the last isolate holding it.
        registry.release_oneoff(256 * TEST_MB, false, 0.0, 0.0);
        assert_eq!(registry.load().max_cap_bytes, 256 * TEST_MB);
        registry.release_oneoff(256 * TEST_MB, true, 0.0, 0.0);
        assert_eq!(registry.load().max_cap_bytes, 64 * TEST_MB);
        registry.release_oneoff(32 * TEST_MB, false, 0.0, 0.0);
        registry.release_oneoff(0, false, 0.0, 0.0);
        // An idle instance still counts.
        registry.release("a", a1.id, true, 0, 0.0, 0.0, true);
        assert_eq!(registry.load().instances, 1);
        assert_eq!(registry.load().max_cap_bytes, 64 * TEST_MB);
        registry.dispose_prefix("a");
        assert_eq!(registry.load(), empty);
    }

    #[test]
    fn stats_stay_consistent_after_an_eviction() {
        let registry = WarmRegistry::new(100 * TEST_MB, 0);
        registry.set_usage_for_test(10 * TEST_MB);
        let a = att(acquire(&registry, "a", TEST_CAP));
        registry.release("a", a.id, false, 500, 0.0, 0.0, true);

        // Usage reaches the mark: the one-off's pressure pass evicts a's
        // idle instance — every count reflects that immediately.
        registry.set_usage_for_test(100 * TEST_MB);
        registry.reserve_oneoff(TEST_CAP).unwrap();
        let stats = registry.stats();
        assert_eq!(stats.warm_idle, 0);
        assert_eq!(stats.idle_memory_bytes, 0);
        assert_eq!(stats.oneoff_running, 1);
        assert!(stats.per_prefix.is_empty());
        registry.release_oneoff(TEST_CAP, false, 0.0, 0.0);

        // Pressure gone: pooling resumes and the counts follow.
        registry.set_usage_for_test(10 * TEST_MB);
        let b = att(acquire(&registry, "b", TEST_CAP));
        registry.release("b", b.id, false, 300, 0.0, 0.0, true);
        let stats = registry.stats();
        assert_eq!(stats.warm_idle, 1);
        assert_eq!(stats.warm_busy, 0);
        assert_eq!(stats.idle_memory_bytes, 300);
    }

    #[test]
    fn an_idle_instance_settles_its_heap() {
        until_in_order(settle_an_idle_heap);
    }

    /// Made again when the settle came over 500 ms after it was due, or may have
    /// come before the memory was read.
    fn settle_an_idle_heap() -> Attempt {
        // A core of its own: no other test's turn holds the settle up.
        let loops = OwnLoop::start(sandbox::MAX_WAITING);
        // `kept` is warmth, `junk` is garbage: the settle must take one and
        // leave the other.
        let garbage = Arc::new(PrefixData {
            id: 0,
            code: "const kept = []\n\
                   export function churn() {\n\
                     kept.push(new Array(1000).fill(kept.length))\n\
                     const junk = []\n\
                     for (let i = 0; i < 400; i++) junk.push(new Array(10000).fill(i))\n\
                     return kept.length\n\
                   }"
            .to_string(),
            filename: None,
            hash: [0; 16],
            heap: Default::default(),
            globals: Vec::new(),
            declared_globals: Vec::new(),
            declared_imports: Vec::new(),
            code_cache: Default::default(),
        });
        let churn_job = || {
            let mut job = bump_job();
            job.call.export_path = "churn".to_string();
            job
        };
        let registry = WarmRegistry::new(0, 0);
        let a = att(registry.acquire(
            "p0",
            0,
            caps(TEST_CAP),
            true,
            &|| {
                Some(spawn_instance(
                    &loops,
                    Arc::clone(&garbage),
                    0,
                    test_brand_key(),
                ))
            },
            &|| true,
        ));
        let (outcome, start) = call_via_at(&a, churn_job());
        assert!(!outcome.tainted);
        assert_eq!(bump_value(&outcome), 1.0);
        let at_release = outcome.memory_bytes.unwrap();
        release_outcome(&registry, "p0", &a, &outcome);
        let read = registry.stats().idle_memory_bytes;
        let after = sandbox::idle_settle_after().expect("the suite runs with the settle on");
        // The settle is due `after` the call's end at the earliest. Later, it
        // may have come before the release or before the read.
        let read_late = start.elapsed() >= after;
        assert!(
            read_late || read == at_release,
            "before the settle the registry reads the release-time memory: {at_release}, not {read}"
        );
        let took = loop {
            let looked = start.elapsed();
            let settled = registry.stats().idle_memory_bytes;
            let took = start.elapsed();
            // Read late, the settle may have come before the release, which
            // clears its reading: no second one is due.
            let missed = read_late && took >= after + Duration::from_secs(1);
            if settled < at_release / 2 || missed {
                break took;
            }
            assert!(
                looked < after + LATE,
                "the settle must drop the call's garbage: {at_release} -> {settled}"
            );
            std::thread::sleep(Duration::from_millis(10));
        };

        // The instance is still the same warm one, with its state intact.
        let a2 = att(registry.acquire(
            "p0",
            0,
            caps(TEST_CAP),
            true,
            &|| panic!("the settled instance must be reused, not respawned"),
            &|| true,
        ));
        assert_eq!(a2.id, a.id);
        let outcome = call_via(&a2, churn_job());
        assert_eq!(
            bump_value(&outcome),
            2.0,
            "module state survives the settle"
        );
        release_outcome(&registry, "p0", &a2, &outcome);
        again_if(read_late, "the memory was read too late")?;
        let late = took >= after + Duration::from_millis(500);
        again_if(late, "the settle came late")
    }

    #[test]
    fn a_dropped_job_still_answers() {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let mut job = bump_job();
        job.release = Some(Box::new(move |outcome| {
            tx.send(outcome).ok();
        }));
        drop(job);
        let outcome = rx.try_recv().expect("the drop answered");
        assert!(outcome.tainted);
        assert!(matches!(
            outcome.result.unwrap_err().error,
            sandbox::RunError::Internal(_)
        ));
    }

    #[test]
    fn stats_drop_only_retired_idle_instances_on_first_read() {
        let registry = WarmRegistry::new(0, 0);
        let gone = att(acquire(&registry, "gone", TEST_CAP));
        let live = att(acquire(&registry, "live", TEST_CAP));
        let busy = att(acquire(&registry, "busy", TEST_CAP));
        registry.release("gone", gone.id, false, 1_000, 0.0, 0.0, true);
        registry.release("live", live.id, false, 2_000, 0.0, 0.0, true);
        let before = registry.stats();
        assert_eq!((before.warm_idle, before.idle_memory_bytes), (2, 3_000));
        {
            let inner = registry.inner.lock().unwrap();
            for prefix in ["gone", "busy"] {
                inner.prefixes[prefix].instances[0]
                    .handle
                    .load
                    .mark_retired();
            }
        }

        for _ in 0..2 {
            let stats = registry.stats();
            assert_eq!((stats.warm_idle, stats.idle_memory_bytes), (1, 2_000));
            assert_eq!(
                (stats.warm_busy, stats.warm_runs, stats.oneoff_running),
                (1, 1, 0)
            );
            assert_eq!(
                stats.per_prefix,
                vec![("busy".to_string(), 0, 1), ("live".to_string(), 1, 0)]
            );
            assert!(!stats.under_pressure);
            let inner = registry.inner.lock().unwrap();
            assert_eq!((inner.total, inner.idle_total), (3, 2));
            assert_eq!(inner.prefixes["gone"].instances[0].id, gone.id);
        }
        registry.release("busy", busy.id, true, 0, 0.0, 0.0, true);
    }

    #[test]
    fn push_omits_retired_idle_caps_but_counts_retiring_runs() {
        let registry = WarmRegistry::new(0, 0);
        let gone = att(acquire(&registry, "gone", 2 * TEST_CAP));
        let busy = att(acquire(&registry, "busy", TEST_CAP));
        registry.release("gone", gone.id, false, 1_000, 0.0, 0.0, true);
        assert_eq!(registry.load().idle_bytes, 1_000);
        {
            let inner = registry.inner.lock().unwrap();
            for prefix in ["gone", "busy"] {
                inner.prefixes[prefix].instances[0]
                    .handle
                    .load
                    .mark_retired();
            }
        }
        for _ in 0..2 {
            let load = registry.load();
            assert_eq!((load.instances, load.running), (1, 1));
            assert_eq!((load.idle_bytes, load.max_cap_bytes), (0, TEST_CAP));
            let inner = registry.inner.lock().unwrap();
            assert_eq!((inner.total, inner.idle_total), (2, 1));
        }
        registry.release("busy", busy.id, true, 0, 0.0, 0.0, true);
        assert_eq!(registry.load().instances, 0);
        assert_eq!(registry.load().max_cap_bytes, 0);
    }

    #[test]
    fn an_instance_retired_while_idle_is_not_reused() {
        let registry = WarmRegistry::new(0, 0);
        let a = att(acquire(&registry, "p0", TEST_CAP));
        registry.release("p0", a.id, false, 0, 0.0, 0.0, true);
        registry.inner.lock().unwrap().prefixes["p0"].instances[0]
            .handle
            .load
            .mark_retired();
        let b = att(acquire(&registry, "p0", TEST_CAP));
        assert_ne!(b.id, a.id, "a retired instance must not serve again");
        {
            let inner = registry.inner.lock().unwrap();
            assert_eq!((inner.total, inner.idle_total), (1, 0));
        }
        assert_eq!(registry.stats().warm_idle, 0);
        assert_eq!(registry.inner.lock().unwrap().total, 1);
    }

    #[test]
    fn dispose_prefix_drops_idle_instances() {
        let registry = WarmRegistry::new(0, 0);
        let a = att(acquire(&registry, "p0", TEST_CAP));
        registry.release("p0", a.id, false, 0, 0.0, 0.0, true);
        registry.dispose_prefix("p0");
        let fresh = att(acquire(&registry, "p0", TEST_CAP));
        assert_ne!(fresh.id, a.id, "disposed warmth must not serve");
        registry.release("p0", fresh.id, false, 0, 0.0, 0.0, true);
    }

    #[test]
    fn a_reused_id_never_joins_the_old_prefixs_instance() {
        let registry = WarmRegistry::new(0, 0);
        // v1 passed the store lookup; then dispose and a v2 prepare of the same id
        // happened before v1's acquire spawned its instance.
        registry.dispose_prefix("p");
        let v1 = att(registry.acquire(
            "p",
            1,
            caps(TEST_CAP),
            true,
            &|| spawn_test(counter_prefix(), 0),
            &|| true,
        ));
        // Without the alias filters v2 would join v1's instance, which runs no JS.
        let spawned = std::cell::Cell::new(false);
        let v2 = att(registry.acquire(
            "p",
            2,
            caps(TEST_CAP),
            true,
            &|| {
                spawned.set(true);
                spawn_test(counter_prefix(), 0)
            },
            &|| true,
        ));
        assert!(spawned.get(), "v2 must spawn its own instance");
        assert_ne!(v2.id, v1.id, "v2 joined v1's instance");
        registry.release("p", v1.id, false, 0, 0.0, 0.0, false);
        registry.release("p", v2.id, false, 0, 0.0, 0.0, true);
        let v2_again = att(registry.acquire(
            "p",
            2,
            caps(TEST_CAP),
            true,
            &|| panic!("v2's idle instance must be reused"),
            &|| true,
        ));
        assert_eq!(v2_again.id, v2.id);
        registry.release("p", v2_again.id, false, 0, 0.0, 0.0, true);
    }

    #[test]
    fn a_join_or_reuse_without_a_place_is_refused_and_leaves_the_instance_counts_alone() {
        let registry = WarmRegistry::new(0, 0);
        let lines = caps(TEST_CAP);
        let first = att(registry.acquire(
            "p",
            0,
            lines,
            true,
            &|| spawn_test(counter_prefix(), 0),
            &|| true,
        ));
        let runs = |r: &WarmRegistry| (r.stats().warm_busy, r.stats().warm_runs);
        // Busy, with no place for a spawn: the call joins and needs a place itself.
        assert!(matches!(
            registry.acquire("p", 0, lines, true, &|| None, &|| false),
            Acquired::RefusedCpu
        ));
        assert_eq!(runs(&registry), (1, 1));
        let joined = att(registry.acquire("p", 0, lines, true, &|| None, &|| true));
        assert_eq!(joined.id, first.id);
        assert_eq!(runs(&registry), (1, 2));
        registry.release("p", joined.id, false, 0, 0.0, 0.0, true);
        registry.release("p", first.id, false, 0, 0.0, 0.0, true);
        // Idle: a reuse needs a place too.
        let no_spawn = || panic!("the idle instance must be reused");
        assert!(matches!(
            registry.acquire("p", 0, lines, true, &no_spawn, &|| false),
            Acquired::RefusedCpu
        ));
        assert_eq!(registry.stats().warm_idle, 1);
        let reused = att(registry.acquire("p", 0, lines, true, &no_spawn, &|| true));
        assert_eq!(reused.id, first.id);
        registry.release("p", reused.id, false, 0, 0.0, 0.0, true);
    }

    #[test]
    fn a_reused_id_starts_with_fresh_demand() {
        let registry = WarmRegistry::new(0, 0);
        let acquire_v = |alias| {
            att(registry.acquire(
                "p",
                alias,
                caps(TEST_CAP),
                true,
                &|| spawn_test(counter_prefix(), 0),
                &|| true,
            ))
        };
        let first = acquire_v(1);
        registry.release("p", first.id, false, 5_000_000, 1.0, 40.0, true);
        // A busy v1 instance keeps the entry alive across dispose + re-prepare.
        let busy = acquire_v(1);
        registry.dispose_prefix("p");
        let demand = |registry: &WarmRegistry| {
            let inner = registry.inner.lock().unwrap();
            let d = &inner.prefixes["p"].demand;
            (d.cpu_min.get(), d.memory_bytes.get())
        };
        let (cpu, heap) = demand(&registry);
        assert_eq!(cpu, Some(40.0));
        assert_ne!(heap, Some(TEST_CAP as f64), "v1 measured its heap");
        let fresh = acquire_v(2);
        assert_eq!(
            demand(&registry),
            (None, Some(TEST_CAP as f64)),
            "v2 starts from the heap seed, not v1's numbers"
        );
        // A late acquire of v1 neither resets v2's demand nor takes the entry back.
        let late = acquire_v(1);
        assert_eq!(registry.inner.lock().unwrap().prefixes["p"].alias, 2);
        assert_eq!(demand(&registry), (None, Some(TEST_CAP as f64)));
        registry.release("p", late.id, false, 0, 0.0, 0.0, false);
        registry.release("p", busy.id, false, 9_000_000, 1.0, 99.0, false);
        assert_eq!(
            demand(&registry),
            (None, Some(TEST_CAP as f64)),
            "v1's last run feeds nothing"
        );
        registry.release("p", fresh.id, false, 0, 0.0, 0.0, true);
    }

    #[test]
    fn dispose_prefix_with_a_busy_instance_keeps_its_accounting() {
        let registry = WarmRegistry::new(0, 0);
        let a = att(acquire(&registry, "p0", TEST_CAP));
        // Dispose lands while the instance is busy: nothing idle to drop
        // yet, no new joins (dead), the release drains it.
        registry.dispose_prefix("p0");
        let stats = registry.stats();
        assert_eq!(stats.warm_busy, 1);
        registry.release("p0", a.id, false, 0, 0.0, 0.0, false);
        let stats = registry.stats();
        assert_eq!(stats.warm_busy, 0);
        assert!(stats.per_prefix.is_empty());
    }

    // ── The per-instance turn loop: interleaved session runs ──────────────
    //
    // These drive a warm instance the way the session demux does: jobs
    // with an in-memory link, bridge calls answered by the test, outcomes
    // read off each job's release hook. One instance, several runs in flight.

    use std::sync::atomic::Ordering;
    use std::time::Duration;

    fn interleave_prefix() -> Arc<PrefixData> {
        Arc::new(PrefixData {
            id: 0,
            code: "let n = 0\n\
                   export function bump() { return ++n }\n\
                   export async function viaTool(x) { console.log('run-' + x); const v = await tool(); return [x, v] }\n\
                   export async function hangBump() { n++; await tool(); return n }\n\
                   export async function twoTools() { const a = await tool(); const b = await tool(); return a + b }\n\
                   export function spin() { for (;;) {} }\n\
                   export function dynImport() { try { import('lodash') } catch {} return 1 }\n\
                   export async function spinAfterTool() { await tool(); for (;;) {} }\n\
                   export async function busyAfterTool(c) { await tool(); const p = tool(); busy(c); return await p }\n\
                   export function busy(c) { let x = 0; for (let i = 0; i < c; i++) x = (x + i) & 1048575; return x }\n\
                   export function busyTool(c) { tool(); return busy(c) }"
                .to_string(),
            filename: None,
            hash: [0; 16],
            heap: Default::default(),
            globals: Vec::new(),
            declared_globals: vec!["tool".to_string()],
            declared_imports: Vec::new(),
            code_cache: Default::default(),
        })
    }

    fn timer_order_prefix() -> Arc<PrefixData> {
        Arc::new(PrefixData {
            id: 0,
            code: "const marks = []\n\
                   export async function sleepMark(ms) { const due = new Promise(r => setTimeout(() => { marks.push('t'); r() }, ms)); tool(); await due; return marks.join(',') }\n\
                   export function mark() { marks.push('j'); return marks.join(',') }\n\
                   export function busy(c) { let x = 0; for (let i = 0; i < c; i++) x = (x + i) & 1048575; return x }\n\
                   export function busyTool(c) { tool(); return busy(c) }"
                .to_string(),
            filename: None,
            hash: [0; 16],
            heap: Default::default(),
            globals: Vec::new(),
            declared_globals: vec!["tool".to_string()],
            declared_imports: Vec::new(),
            code_cache: Default::default(),
        })
    }

    fn stream_prefix() -> Arc<PrefixData> {
        Arc::new(PrefixData {
            id: 0,
            code: "let n = 0\n\
                   export function bump() { return ++n }\n\
                   export async function streamSmall() {\n\
                     async function* g() { yield new Uint8Array([1, 2, 3]); yield 'abc' }\n\
                     return new Response(g())\n\
                   }\n\
                   export async function streamBig(total) {\n\
                     async function* g() { yield new Uint8Array(total) }\n\
                     return new Response(g())\n\
                   }\n\
                   export async function streamBad() {\n\
                     async function* g() { yield 42 }\n\
                     return new Response(g())\n\
                   }\n\
                   export async function streamHang() {\n\
                     async function* g() { try { yield new Uint8Array(300000); yield new Uint8Array(1) } finally { n = 100 } }\n\
                     return new Response(g())\n\
                   }"
                .to_string(),
            filename: None,
            hash: [0; 16],
            heap: Default::default(),
            globals: Vec::new(),
            declared_globals: vec!["tool".to_string()],
            declared_imports: Vec::new(),
            code_cache: Default::default(),
        })
    }

    /// The host's end of the instance's link.
    type Host = crossbeam_channel::Receiver<(Addr, Outbound)>;

    /// The next message the instance sent.
    fn read_frame(host: &Host) -> (Addr, Outbound) {
        host.recv_timeout(Duration::from_secs(10))
            .expect("the instance sends a message")
    }

    struct SessionRun {
        /// The run's table token — events into the instance's shared channel
        /// are tagged with it, exactly as the session demux tags them.
        token: u64,
        events: sandbox::RunEventSender,
        outcome: crossbeam_channel::Receiver<sandbox::CallOutcome>,
        end: Arc<std::sync::OnceLock<Instant>>,
    }

    impl SessionRun {
        fn send(&self, event: sandbox::RunEvent) {
            self.events
                .send(sandbox::RoutedEvent::new(self.token, event))
                .unwrap();
        }

        /// [`Self::send`], arrived at `at`, however late this thread gets to it.
        fn send_at(&self, event: sandbox::RunEvent, at: Instant) {
            let token = self.token;
            let routed = sandbox::RoutedEvent { token, event, at };
            self.events.send(routed).unwrap();
        }

        /// When this run concluded.
        fn end(&self) -> Instant {
            *self.end.get().expect("the run concluded")
        }
    }

    /// Submit one channel-mode job calling `export_path(args)` with a live
    /// `tool` bridge stub sending on `link`.
    #[allow(
        clippy::too_many_arguments,
        reason = "test helper: one job's parts, spelled out"
    )]
    fn submit_session_job(
        handle: &InstanceHandle,
        run_id: u32,
        export_path: &str,
        args: Vec<TestValue>,
        link: Arc<dyn HostLink>,
        counter: &Arc<AtomicU32>,
        limits: sandbox::Limits,
    ) -> SessionRun {
        submit_session_job_with_ctl(
            handle,
            run_id,
            export_path,
            args,
            link,
            counter,
            limits,
            None,
        )
    }

    /// [`submit_session_job`] plus the demux's guard-ctl slot, for tests
    /// that drive the hard abort's mid-turn kill.
    #[allow(
        clippy::too_many_arguments,
        reason = "test helper: one job's parts, spelled out"
    )]
    fn submit_session_job_with_ctl(
        handle: &InstanceHandle,
        run_id: u32,
        export_path: &str,
        args: Vec<TestValue>,
        link: Arc<dyn HostLink>,
        counter: &Arc<AtomicU32>,
        limits: sandbox::Limits,
        ctl_slot: Option<Arc<std::sync::OnceLock<sandbox::GuardCtl>>>,
    ) -> SessionRun {
        submit_observed(
            handle,
            run_id,
            export_path,
            args,
            link,
            counter,
            limits,
            ctl_slot,
            Arc::new(NoopObserver),
        )
    }

    /// [`submit_session_job_with_ctl`] with an observer.
    #[allow(
        clippy::too_many_arguments,
        reason = "test helper: one job's parts, spelled out"
    )]
    fn submit_observed(
        handle: &InstanceHandle,
        run_id: u32,
        export_path: &str,
        args: Vec<TestValue>,
        link: Arc<dyn HostLink>,
        counter: &Arc<AtomicU32>,
        limits: sandbox::Limits,
        ctl_slot: Option<Arc<std::sync::OnceLock<sandbox::GuardCtl>>>,
        observer: Arc<dyn crate::link::Observer>,
    ) -> SessionRun {
        let token = sandbox::alloc_run_token();
        let (otx, orx) = crossbeam_channel::bounded(1);
        let end = Arc::new(std::sync::OnceLock::new());
        let ended = Arc::clone(&end);
        let job = Box::new(CallJob {
            token,
            limits,
            globals: vec![crate::types::HostGlobalDef::bridge("tool")],
            io: sandbox::RunIo::Instance { link },
            observer,
            call_id_counter: Arc::clone(counter),
            call: crate::types::CallSpec {
                export_path: export_path.to_string(),
                args_blob: testval::to_blob(&TestValue::Array(args)),
            },
            epilogue: Some(sandbox::EpilogueSpec {
                run_id,
                report_memory: false,
            }),
            release: Some(Box::new(move |outcome| {
                ended.set(Instant::now()).ok();
                otx.send(outcome).ok();
            })),
            ctl_slot,
            place: None,
        });
        handle
            .sender()
            .send(sandbox::RoutedEvent::new(
                token,
                sandbox::RunEvent::Job(job),
            ))
            .expect("instance accepts the job");
        SessionRun {
            token,
            events: handle.sender(),
            outcome: orx,
            end,
        }
    }

    /// The next message, which must be a BridgeCall: (runId, callId).
    fn read_bridge_call(host: &Host) -> (u32, u32) {
        match read_frame(host) {
            (Addr::Run(run_id), Outbound::BridgeCall { call_id, .. }) => (run_id, call_id),
            (addr, other) => panic!("expected a BridgeCall, got {other:?} for {addr:?}"),
        }
    }

    /// The rounds of a `busyTool` turn, doubled when one was too short: how
    /// long a round takes depends on the machine.
    struct Rounds(std::cell::Cell<f64>);

    impl Rounds {
        fn new() -> Self {
            Rounds(std::cell::Cell::new(1_500_000_000.0))
        }

        fn submit(
            &self,
            handle: &InstanceHandle,
            run_id: u32,
            link: &Arc<dyn HostLink>,
            counter: &Arc<AtomicU32>,
        ) -> SessionRun {
            submit_session_job(
                handle,
                run_id,
                "busyTool",
                vec![TestValue::Number(self.0.get())],
                Arc::clone(link),
                counter,
                sandbox::Limits {
                    cpu_time_ms: 60_000,
                    wall_time_ms: 60_000,
                    ..Default::default()
                },
            )
        }

        /// Whether `busy`, which has concluded, held the core until `until`.
        fn lasted(&self, busy: &SessionRun, until: Instant) -> bool {
            let lasted = busy.end() > until;
            if !lasted {
                // Some seconds on most machines, far from its CPU limit.
                self.0.set((self.0.get() * 2.0).min(12_000_000_000.0));
            }
            lasted
        }
    }

    const TOO_SHORT: &str = "the busy turn was too short";

    /// What a run's own turns take at most in an attempt that counts: the wall
    /// limits leave a slow machine more, but more than this in all attempts fails.
    const OWN_MS: f64 = 150.0;
    const SLOW_TURNS: &str = "the run's own turns were slow";

    /// Whether the busy turn of `run_id` began. `false` when the run before it
    /// ended first, as when this thread was late to submit the busy one.
    fn busy_began(host: &Host, run_id: u32) -> bool {
        match read_frame(host) {
            (Addr::Run(id), Outbound::BridgeCall { .. }) => {
                assert_eq!(id, run_id);
                true
            }
            (Addr::Run(id), Outbound::Result { .. }) if id != run_id => false,
            (addr, other) => panic!("expected a BridgeCall, got {other:?} for {addr:?}"),
        }
    }

    /// The busy run ends well, whatever became of the attempt.
    fn assert_busy_ended_well(busy: &SessionRun) {
        let out = busy.outcome.recv_timeout(Duration::from_secs(30));
        let out = out.expect("the busy run completes");
        assert!(!out.tainted);
        out.result.expect("busyTool() succeeds");
    }

    /// Checks that `run`, submitted at `submitted`, ended because its wall
    /// of `wall_ms` had passed, also by its own count.
    fn assert_timed_out_early(run: &SessionRun, reads: &Sent, submitted: Instant, wall_ms: u32) {
        let out = run
            .outcome
            .recv_timeout(Duration::from_secs(5))
            .expect("the run concludes");
        assert!(!out.tainted, "boundary wall expiry must not taint");
        MayEnd {
            at_wall: Some((submitted, u64::from(wall_ms))),
            ..Default::default()
        }
        .check(&out.result, run.end())
        .soon_after(reads.started() + Duration::from_millis(u64::from(wall_ms)));
        let failure = out.result.unwrap_err();
        reads.times(failure.duration_ms, failure.wall_time_ms, wall_ms);
    }

    /// A successful BridgeResponse event (callId, number value).
    fn bridge_response_event(call_id: u32, value: f64) -> sandbox::RunEvent {
        sandbox::RunEvent::Host(Inbound::BridgeResponse {
            call_id,
            result: Ok(Some(testval::to_blob(&TestValue::Number(value)))),
        })
    }

    #[test]
    fn one_instance_interleaves_two_runs_with_correct_attribution_on_same_loop() {
        check_interleaved_attribution(false);
    }

    #[test]
    fn one_instance_interleaves_two_runs_with_correct_attribution_on_another_loop() {
        check_interleaved_attribution(true);
    }

    fn check_interleaved_attribution(move_runs: bool) {
        sandbox::init_platform();
        let (link, server) = crate::link::channel_link();
        let loops = sandbox::Loops::start(2, sandbox::MAX_WAITING).expect("start core loops");
        let instance = spawn_instance(&loops, interleave_prefix(), 0, test_brand_key());
        let handle = Alone {
            handle: Some(instance),
            loops,
        };
        // A one-off holds its loop after teardown until the sender drops.
        let hold_loop = || {
            let (ready, held) = crossbeam_channel::bounded(1);
            let ticket = handle.loops.reserve().expect("room for a one-off");
            ticket.submit(sandbox::OneoffRun::new(
                String::new(),
                "<iso4>".to_string(),
                sandbox::Limits::default(),
                Vec::new(),
                Vec::new(),
                sandbox::RunIo::None,
                0,
                Arc::new(AtomicU32::new(0)),
                None,
                None,
                Arc::new(NoopObserver),
                None,
                None,
                Box::new(move |result, _, _| {
                    let (release, wait) = crossbeam_channel::bounded::<()>(0);
                    ready.send(result.map(|_| release)).ok();
                    wait.recv().ok();
                    None
                }),
            ));
            held.recv_timeout(Duration::from_secs(10))
                .expect("loop held")
                .expect("one-off succeeds")
        };
        let first_loop = hold_loop();
        let counter = Arc::new(AtomicU32::new(0));

        // Two runs, both suspended awaiting their bridge response.
        let run1 = submit_session_job(
            &handle,
            101,
            "viaTool",
            vec![TestValue::Number(1.0)],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
        );
        let run2 = submit_session_job(
            &handle,
            102,
            "viaTool",
            vec![TestValue::Number(2.0)],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
        );

        // Both BridgeCall frames arrive on the one serialized writer, each
        // leading with its run id.
        let first = read_bridge_call(&server);
        let second = read_bridge_call(&server);
        let mut calls = std::collections::HashMap::from([first, second]);
        assert_eq!(calls.len(), 2, "two distinct runs sent bridge calls");
        let c1 = calls.remove(&101).expect("run 101 sent a call");
        let c2 = calls.remove(&102).expect("run 102 sent a call");

        // Leave only the chosen loop free for both replies.
        let _held_loop = if move_runs {
            let second_loop = hold_loop();
            drop(first_loop);
            second_loop
        } else {
            first_loop
        };

        // Answer run 2 FIRST: routing must deliver each response to its own
        // run even though run 1 suspended earlier.
        run2.send(bridge_response_event(c2, 20.0));
        let out2 = run2.outcome.recv().expect("run 2 completes");
        run1.send(bridge_response_event(c1, 10.0));
        let out1 = run1.outcome.recv().expect("run 1 completes");

        let v1 = out1.result.expect("run 1 ok");
        let v2 = out2.result.expect("run 2 ok");
        assert!(!out1.tainted && !out2.tainted);
        assert_eq!(
            testval::from_blob(&v1.exports),
            TestValue::Array(vec![TestValue::Number(1.0), TestValue::Number(10.0)])
        );
        assert_eq!(
            testval::from_blob(&v2.exports),
            TestValue::Array(vec![TestValue::Number(2.0), TestValue::Number(20.0)])
        );
        // Console attribution: each run's lines land in ITS result, even
        // though both ran turns on one shared instance.
        assert_eq!(v1.stdout, vec!["run-1".to_string()]);
        assert_eq!(v2.stdout, vec!["run-2".to_string()]);
    }

    #[test]
    fn a_mid_turn_kill_resets_innocent_co_resident_runs() {
        sandbox::init_platform();
        let (link, server) = crate::link::channel_link();
        let handle = spawn_test(interleave_prefix(), 0).expect("spawn instance");
        let counter = Arc::new(AtomicU32::new(0));

        // The innocent victim: suspended awaiting a bridge response.
        let victim = submit_session_job(
            &handle,
            8,
            "viaTool",
            vec![TestValue::Number(1.0)],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
        );
        let _ = read_bridge_call(&server); // proof it is suspended

        // The culprit: a synchronous spin killed mid-turn by the CPU guard.
        let culprit = submit_session_job(
            &handle,
            7,
            "spin",
            vec![],
            Arc::clone(&link),
            &counter,
            sandbox::Limits {
                cpu_time_ms: 100,
                wall_time_ms: 10_000,
                ..Default::default()
            },
        );

        let culprit_out = culprit.outcome.recv().expect("culprit concludes");
        assert!(culprit_out.tainted);
        assert!(matches!(
            culprit_out.result.unwrap_err().error,
            sandbox::RunError::CpuTimeout
        ));

        let victim_out = victim.outcome.recv().expect("victim concludes");
        assert!(victim_out.tainted, "the whole instance is untrustworthy");
        match victim_out.result.unwrap_err().error {
            sandbox::RunError::InstanceReset {
                cause,
                culprit_run_id,
            } => {
                assert_eq!(cause, sandbox::ResetCause::Cpu);
                assert_eq!(culprit_run_id, 7, "the culprit's wire run id is named");
            }
            other => panic!("expected InstanceReset, got {other:?}"),
        }
    }

    /// The next message, which must be the success of `run_id` that announces
    /// what stays open: 1 = `waitUntil` work, 2 = a body, 3 = both.
    fn read_early_result(host: &Host, run_id: u32, open: u8) -> crate::types::RunSuccessPayload {
        match read_frame(host) {
            (
                Addr::Run(id),
                Outbound::Result {
                    completion: crate::types::RunCompletion::Success(result),
                },
            ) if (id, result.background_flags) == (run_id, open) => result,
            other => panic!("expected the early Result of run {run_id}, got {other:?}"),
        }
    }

    /// The next message, which must fail `run_id` at its CPU limit.
    fn read_cpu_timeout(host: &Host, run_id: u32) {
        match read_frame(host) {
            (
                Addr::Run(id),
                Outbound::Result {
                    completion: crate::types::RunCompletion::Failure(failure),
                },
            ) if id == run_id => assert_eq!(failure.error.code, "ERR_CPU_TIMEOUT"),
            other => panic!("expected run {run_id} to fail, got {other:?}"),
        }
    }

    /// The next message, which must end the background work of `run_id`, cut
    /// by a reset with the cause CPU.
    fn read_cut_by_cpu_reset(host: &Host, run_id: u32) {
        match read_frame(host) {
            (Addr::Run(id), Outbound::RunComplete { report }) if id == run_id => {
                assert_eq!(report.status, sandbox::GraceStatus::Truncated);
                let reset = sandbox::RunError::InstanceReset {
                    cause: sandbox::ResetCause::Cpu,
                    // The message does not name the culprit.
                    culprit_run_id: 0,
                };
                assert_eq!(report.error, Some(("Error".to_string(), reset.message())));
            }
            other => panic!("expected the end of the background work, got {other:?}"),
        }
    }

    #[test]
    fn a_mid_turn_kill_truncates_background_work_whose_result_is_out() {
        sandbox::init_platform();
        for export in ["f", "rejecting"] {
            let (link, server) = crate::link::channel_link();
            let prefix = prefix_of(
                "export function f() { waitUntil(new Promise(() => {})); return 1 }\n\
                 export function rejecting() {\n\
                   waitUntil(Promise.reject({ get message() { tool(); return 'early' } }))\n\
                   return f()\n\
                 }\n\
                 export function spin() { for (;;) {} }",
            );
            let handle = spawn_test(prefix, 0).expect("spawn instance");
            let counter = Arc::new(AtomicU32::new(0));
            let limits = sandbox::Limits {
                cpu_time_ms: 50,
                wall_time_ms: 600_000,
                grace_ms: 3_600_000,
                ..Default::default()
            };
            let submit = |run_id, export: &str| {
                let link = Arc::clone(&link);
                submit_session_job(&handle, run_id, export, vec![], link, &counter, limits)
            };
            let _background = submit(8, export);
            read_early_result(&server, 8, 1);
            if export == "rejecting" {
                // Noting the rejection reads its message, in a turn before the kill.
                read_bridge_call(&server);
            }
            let _culprit = submit(7, "spin");
            read_cpu_timeout(&server, 7);
            read_cut_by_cpu_reset(&server, 8);
            // The instance drops its links when it ends: no second answer came.
            drop(link);
            assert!(matches!(
                server.recv_timeout(Duration::from_secs(60)),
                Err(crossbeam_channel::RecvTimeoutError::Disconnected)
            ));
        }
    }

    #[test]
    fn a_kill_cuts_an_open_body_and_keeps_the_settled_status() {
        sandbox::init_platform();
        let settled = (sandbox::GraceStatus::Settled, None);
        let own = Some(("Error".to_string(), "own".to_string()));
        for (export, own_error, end) in [
            ("rejecting", false, (sandbox::GraceStatus::Failed, own)),
            ("f", true, settled.clone()),
            ("f", false, settled),
        ] {
            let (link, server) = crate::link::channel_link();
            // More than the first credit, so the body stays open.
            let prefix = prefix_of(
                "let kept\n\
                 export function f() {\n\
                   waitUntil(Promise.resolve())\n\
                   tool().then((r) => { kept = r })\n\
                   async function* g() { yield new Uint8Array(300000) }\n\
                   return new Response(g())\n\
                 }\n\
                 export function rejecting() {\n\
                   waitUntil(Promise.reject(new Error('own')))\n\
                   return f()\n\
                 }\n\
                 export function spin() { for (;;) {} }",
            );
            let handle = spawn_test(prefix, 32).expect("spawn instance");
            let counter = Arc::new(AtomicU32::new(0));
            let limits = sandbox::Limits {
                cpu_time_ms: 200,
                hard_memory_mb: 32,
                wall_time_ms: 600_000,
                grace_ms: 3_600_000,
                ..Default::default()
            };
            let submit = |run_id, export: &str| {
                let link = Arc::clone(&link);
                submit_session_job(&handle, run_id, export, vec![], link, &counter, limits)
            };
            let run = submit(sandbox::LONG_IDLE_RUN, export);
            let (_, call_id) = read_bridge_call(&server);
            let result = read_early_result(&server, sandbox::LONG_IDLE_RUN, 3);
            // The Response's last field names its open body: stream 1.
            let body = vec![("bodyStream".to_string(), TestValue::Number(1.0))];
            let body = testval::to_blob(&TestValue::Object(body));
            assert!(result.exports.ends_with(&body), "{:?}", result.exports);
            let mut received = 0;
            while received < crate::types::STREAM_CREDIT_WINDOW_BYTES as usize {
                match read_frame(&server) {
                    (
                        Addr::Run(sandbox::LONG_IDLE_RUN),
                        Outbound::StreamChunk { stream_id: 1, data },
                    ) => received += data.len(),
                    other => panic!("expected a chunk, got {other:?}"),
                }
            }
            if own_error {
                let too_big = testval::to_blob(&TestValue::Bytes(vec![1; 40 << 20]));
                run.send(sandbox::RunEvent::Host(Inbound::BridgeResponse {
                    call_id,
                    result: Ok(Some(too_big)),
                }));
            } else {
                submit(7, "spin");
                read_cpu_timeout(&server, 7);
            }
            match read_frame(&server) {
                (
                    Addr::Run(sandbox::LONG_IDLE_RUN),
                    Outbound::StreamEnd {
                        stream_id: 1,
                        error,
                    },
                ) => assert_eq!(error.as_deref(), Some("run ended")),
                other => panic!("expected the end of the body, got {other:?}"),
            }
            match read_frame(&server) {
                (Addr::Run(sandbox::LONG_IDLE_RUN), Outbound::RunComplete { report }) => {
                    assert_eq!((report.status, report.error), end);
                }
                other => panic!("expected the end of the run, got {other:?}"),
            }
            // The instance drops its links when it ends: no second answer came.
            drop(link);
            assert!(matches!(
                server.recv_timeout(Duration::from_secs(60)),
                Err(crossbeam_channel::RecvTimeoutError::Disconnected)
            ));
        }
    }

    /// Refuses the first message and hands it to the test; passes on the rest.
    struct RefusesFirst {
        refused: crossbeam_channel::Sender<(Addr, Outbound)>,
        done: std::sync::atomic::AtomicBool,
        inner: Arc<dyn HostLink>,
    }

    impl HostLink for RefusesFirst {
        fn send(&self, to: Addr, msg: Outbound) -> Result<(), crate::link::LinkError> {
            if self.done.swap(true, Ordering::SeqCst) {
                return self.inner.send(to, msg);
            }
            self.refused.send((to, msg)).unwrap();
            Err(crate::link::LinkError::Closed("refused".to_string()))
        }
    }

    #[test]
    fn a_mid_turn_kill_fails_a_run_whose_result_was_not_sent() {
        sandbox::init_platform();
        let (inner, server) = crate::link::channel_link();
        let (refused, refusals) = crossbeam_channel::unbounded();
        let link: Arc<dyn HostLink> = Arc::new(RefusesFirst {
            refused,
            done: false.into(),
            inner,
        });
        let prefix = prefix_of(
            "export function f() { waitUntil(new Promise(() => {})); return 1 }\n\
             export function spin() { for (;;) {} }",
        );
        let handle = spawn_test(prefix, 0).expect("spawn instance");
        let counter = Arc::new(AtomicU32::new(0));
        let submit = |run_id, export: &str, limits| {
            let link = Arc::clone(&link);
            submit_session_job(&handle, run_id, export, vec![], link, &counter, limits)
        };
        let _held = submit(
            8,
            "f",
            sandbox::Limits {
                wall_time_ms: 600_000,
                grace_ms: 3_600_000,
                ..Default::default()
            },
        );
        read_early_result(&refusals, 8, 1);
        let _culprit = submit(
            7,
            "spin",
            sandbox::Limits {
                cpu_time_ms: 50,
                wall_time_ms: 600_000,
                ..Default::default()
            },
        );
        read_cpu_timeout(&server, 7);
        match read_frame(&server) {
            (
                Addr::Run(8),
                Outbound::Result {
                    completion: crate::types::RunCompletion::Failure(failure),
                },
            ) => {
                assert_eq!(failure.error.code, "ERR_INSTANCE_RESET");
                let reset = failure.error.reset.expect("the reset is described");
                assert_eq!(reset.cause, sandbox::ResetCause::Cpu);
                assert_eq!(reset.culprit_run_id, 7);
            }
            other => panic!("expected the held run to fail, got {other:?}"),
        }
        // The instance drops its links when it ends: no second answer came.
        drop(link);
        assert!(matches!(
            server.recv_timeout(Duration::from_secs(60)),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn a_dynamic_import_resets_innocent_co_resident_runs() {
        sandbox::init_platform();
        let (link, server) = crate::link::channel_link();
        let handle = spawn_test(interleave_prefix(), 0).expect("spawn instance");
        let counter = Arc::new(AtomicU32::new(0));

        let victim = submit_session_job(
            &handle,
            8,
            "viaTool",
            vec![TestValue::Number(1.0)],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
        );
        let _ = read_bridge_call(&server);

        let culprit = submit_session_job(
            &handle,
            7,
            "dynImport",
            vec![],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
        );
        let culprit_out = culprit.outcome.recv().expect("culprit concludes");
        assert!(culprit_out.tainted);
        match culprit_out.result.unwrap_err().error {
            sandbox::RunError::Import(m) => {
                assert_eq!(m, "dynamic import() is not supported: 'lodash'")
            }
            other => panic!("expected Import, got {other:?}"),
        }

        let victim_out = victim.outcome.recv().expect("victim concludes");
        assert!(victim_out.tainted);
        match victim_out.result.unwrap_err().error {
            sandbox::RunError::InstanceReset {
                cause,
                culprit_run_id,
            } => {
                assert_eq!(cause, sandbox::ResetCause::Unsupported);
                assert_eq!(culprit_run_id, 7);
            }
            other => panic!("expected InstanceReset, got {other:?}"),
        }
    }

    #[test]
    fn an_outbound_stream_body_streams_eagerly_and_completes() {
        // A call returning `new Response(asyncGenerator)` ships an early
        // Result carrying the stream handle, then the chunks under the
        // implicit initial credit window — no host frame needed — then a
        // clean StreamEnd, and the run concludes.
        sandbox::init_platform();
        let (link, server) = crate::link::channel_link();
        let handle = spawn_test(stream_prefix(), 0).expect("spawn instance");
        let counter = Arc::new(AtomicU32::new(0));

        let run = submit_session_job(
            &handle,
            40,
            "streamSmall",
            vec![],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
        );

        assert!(
            matches!(
                read_frame(&server),
                (
                    Addr::Run(40),
                    Outbound::Result {
                        completion: crate::types::RunCompletion::Success(_)
                    }
                )
            ),
            "the run succeeds"
        );

        match read_frame(&server) {
            (Addr::Run(40), Outbound::StreamChunk { stream_id: 1, data }) => {
                assert_eq!(data, [1u8, 2, 3]);
            }
            other => panic!("expected the first chunk, got {other:?}"),
        }
        match read_frame(&server) {
            (_, Outbound::StreamChunk { data, .. }) => assert_eq!(data, b"abc"),
            other => panic!("expected the second chunk, got {other:?}"),
        }
        match read_frame(&server) {
            (_, Outbound::StreamEnd { error: None, .. }) => {}
            other => panic!("expected a clean EOF, got {other:?}"),
        }

        let out = run
            .outcome
            .recv()
            .expect("run concludes after the stream drains");
        assert!(!out.tainted);
        let output = out.result.unwrap();
        let report = output.background.expect("post-Result phase reports");
        assert!(report.early_result_sent);
        assert!(matches!(report.status, sandbox::GraceStatus::Settled));
    }

    #[test]
    fn an_outbound_stream_waits_for_credit_past_the_initial_window() {
        sandbox::init_platform();
        let (link, server) = crate::link::channel_link();
        let handle = spawn_test(stream_prefix(), 0).expect("spawn instance");
        let counter = Arc::new(AtomicU32::new(0));

        const TOTAL: usize = 300_000;
        let run = submit_session_job(
            &handle,
            41,
            "streamBig",
            vec![TestValue::Number(TOTAL as f64)],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
        );

        assert!(matches!(read_frame(&server), (_, Outbound::Result { .. })));

        // Exactly the initial window arrives eagerly, in max-size chunks.
        let mut received = 0usize;
        while received < crate::types::STREAM_CREDIT_WINDOW_BYTES as usize {
            let (_, Outbound::StreamChunk { data, .. }) = read_frame(&server) else {
                panic!("expected a chunk");
            };
            assert!(data.len() <= crate::types::STREAM_CHUNK_MAX_BYTES as usize);
            received += data.len();
        }
        assert_eq!(received, crate::types::STREAM_CREDIT_WINDOW_BYTES as usize);

        // Nothing more until credit is granted.
        assert!(
            server.recv_timeout(Duration::from_millis(200)).is_err(),
            "production must stall at the window"
        );

        run.send(sandbox::RunEvent::Host(Inbound::StreamPull {
            stream_id: 1,
            credit: 100_000,
        }));

        let (_, Outbound::StreamChunk { data, .. }) = read_frame(&server) else {
            panic!("expected the remainder");
        };
        assert_eq!(
            data.len(),
            TOTAL - crate::types::STREAM_CREDIT_WINDOW_BYTES as usize
        );

        assert!(matches!(
            read_frame(&server),
            (_, Outbound::StreamEnd { error: None, .. })
        ));

        let out = run.outcome.recv().expect("run concludes");
        assert!(out.result.is_ok());
    }

    #[test]
    fn an_invalid_chunk_fails_the_stream_not_the_run() {
        sandbox::init_platform();
        let (link, server) = crate::link::channel_link();
        let handle = spawn_test(stream_prefix(), 0).expect("spawn instance");
        let counter = Arc::new(AtomicU32::new(0));

        let run = submit_session_job(
            &handle,
            44,
            "streamBad",
            vec![],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
        );
        assert!(
            matches!(
                read_frame(&server),
                (
                    _,
                    Outbound::Result {
                        completion: crate::types::RunCompletion::Success(_)
                    }
                )
            ),
            "the run itself succeeded"
        );

        let (
            _,
            Outbound::StreamEnd {
                error: Some(error), ..
            },
        ) = read_frame(&server)
        else {
            panic!("expected a failed StreamEnd");
        };
        assert!(error.contains("Uint8Array or string"));

        let out = run.outcome.recv().expect("run concludes");
        assert!(!out.tainted);
        assert!(
            out.result.is_ok(),
            "a body error is a stream event, not a run failure"
        );
    }

    #[test]
    fn a_host_cancel_runs_the_generators_finally_and_frees_the_run() {
        sandbox::init_platform();
        let (link, server) = crate::link::channel_link();
        let handle = spawn_test(stream_prefix(), 0).expect("spawn instance");
        let counter = Arc::new(AtomicU32::new(0));

        let run = submit_session_job(
            &handle,
            42,
            "streamHang",
            vec![],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
        );
        assert!(matches!(read_frame(&server), (_, Outbound::Result { .. })));
        // Drain the eager window; the generator is now parked AT ITS YIELD
        // (44 KB backlog, no credit) — the state where `.return()` can run
        // its `finally` (a generator blocked mid-await queues the return
        // instead, exactly like Node).
        let mut received = 0usize;
        while received < crate::types::STREAM_CREDIT_WINDOW_BYTES as usize {
            let (_, Outbound::StreamChunk { data, .. }) = read_frame(&server) else {
                panic!("expected a chunk");
            };
            received += data.len();
        }

        run.send(sandbox::RunEvent::Host(Inbound::StreamCancel {
            stream_id: 1,
            reason: "consumer cancelled".to_string(),
        }));

        let out = run.outcome.recv().expect("run concludes after cancel");
        assert!(!out.tainted, "a stream cancel never taints");
        assert!(out.result.is_ok());

        // web-streams semantics: `.return()` ran the generator's `finally`
        // (n = 100), and the instance keeps serving warm.
        let outcome = handle.call(bump_job());
        let value = testval::from_blob(&outcome.result.unwrap().exports);
        assert_eq!(value, TestValue::Number(101.0));
    }

    #[test]
    fn an_abandoned_stream_hits_the_idle_deadline_and_cleans_up() {
        sandbox::init_platform();
        let (link, server) = crate::link::channel_link();
        let handle = spawn_test(stream_prefix(), 0).expect("spawn instance");
        let counter = Arc::new(AtomicU32::new(0));

        let run = submit_session_job(
            &handle,
            sandbox::SHORT_IDLE_RUN,
            "streamHang",
            vec![],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
        );
        assert!(matches!(read_frame(&server), (_, Outbound::Result { .. })));
        let mut received = 0usize;
        while received < crate::types::STREAM_CREDIT_WINDOW_BYTES as usize {
            let (_, Outbound::StreamChunk { data, .. }) = read_frame(&server) else {
                panic!("expected a chunk");
            };
            received += data.len();
        }

        // Neither read nor cancelled: the idle deadline ends the stream with
        // an error naming the timeout, guest cleanup runs, run concludes.
        let (
            _,
            Outbound::StreamEnd {
                error: Some(error), ..
            },
        ) = read_frame(&server)
        else {
            panic!("expected a failed StreamEnd");
        };
        assert!(error.contains("stream idle timeout"));

        let out = run
            .outcome
            .recv_timeout(Duration::from_secs(5))
            .expect("run concludes at the idle deadline");
        assert!(!out.tainted);
        assert!(out.result.is_ok());

        let outcome = handle.call(bump_job());
        let value = testval::from_blob(&outcome.result.unwrap().exports);
        assert_eq!(
            value,
            TestValue::Number(101.0),
            "finally ran via the cancel path"
        );
    }

    #[test]
    fn a_hard_abort_mid_turn_taints_and_resets_co_residents() {
        // The hard abort's kill lands inside a microtask-checkpoint
        // continuation — the spot where V8's terminate flag alone is
        // consumed silently and would leave the run parked forever.
        // The reason cell written by `abort_executing` makes the outcome
        // deterministic: culprit ERR_ABORTED + taint, innocents reset with
        // cause `abort` and the culprit's wire id.
        sandbox::init_platform();
        let (link, server) = crate::link::channel_link();
        let handle = spawn_test(interleave_prefix(), 0).expect("spawn instance");
        let counter = Arc::new(AtomicU32::new(0));

        // The innocent victim: suspended awaiting a bridge response.
        let victim = submit_session_job(
            &handle,
            12,
            "viaTool",
            vec![TestValue::Number(1.0)],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
        );
        let _ = read_bridge_call(&server);

        // The culprit: its continuation after the bridge response spins.
        let ctl_slot = Arc::new(std::sync::OnceLock::new());
        let culprit = submit_session_job_with_ctl(
            &handle,
            11,
            "spinAfterTool",
            vec![],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
            Some(Arc::clone(&ctl_slot)),
        );
        let (_, call_id) = read_bridge_call(&server);
        culprit.send(bridge_response_event(call_id, 1.0));

        // Kill the culprit once its turn is really executing (the spin).
        let ctl = ctl_slot
            .get()
            .expect("dispatch filled the ctl slot")
            .clone();
        let mut killed = false;
        for _ in 0..200 {
            std::thread::sleep(Duration::from_millis(10));
            if ctl.abort_executing(culprit.token) {
                killed = true;
                break;
            }
        }
        assert!(killed, "the spin never showed up as an executing turn");

        let culprit_out = culprit.outcome.recv().expect("culprit concludes");
        assert!(culprit_out.tainted, "a mid-JS kill taints");
        assert!(matches!(
            culprit_out.result.unwrap_err().error,
            sandbox::RunError::Aborted
        ));

        let victim_out = victim.outcome.recv().expect("victim concludes");
        match victim_out.result.unwrap_err().error {
            sandbox::RunError::InstanceReset {
                cause,
                culprit_run_id,
            } => {
                assert_eq!(cause, sandbox::ResetCause::Abort);
                assert_eq!(culprit_run_id, 11, "the culprit's wire run id is named");
            }
            other => panic!("expected InstanceReset, got {other:?}"),
        }
    }

    #[test]
    fn an_abort_abandons_the_run_and_the_instance_survives() {
        sandbox::init_platform();
        let (link, server) = crate::link::channel_link();
        let handle = spawn_test(interleave_prefix(), 0).expect("spawn instance");
        let counter = Arc::new(AtomicU32::new(0));

        // Suspend a run mid-bridge after it bumped the counter, then abort.
        let run = submit_session_job(
            &handle,
            5,
            "hangBump",
            vec![],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
        );
        let _ = read_bridge_call(&server);
        run.send(sandbox::RunEvent::Host(Inbound::Terminate {
            mode: crate::types::TerminateMode::Soft,
        }));
        let aborted = run.outcome.recv().expect("aborted run concludes");
        assert!(
            !aborted.tainted,
            "a boundary abort abandons the run without tainting the instance"
        );
        assert!(matches!(
            aborted.result.unwrap_err().error,
            sandbox::RunError::Aborted
        ));

        // The instance keeps serving, abandoned side effects intact: the
        // n++ before the hang is visible, and its continuation never ran.
        let outcome = handle.call(bump_job());
        assert!(!outcome.tainted);
        assert_eq!(bump_value(&outcome), 2.0, "n was 1 from hangBump, bump → 2");
    }

    #[test]
    fn a_boundary_wall_expiry_does_not_taint_the_instance() {
        // The run is suspended awaiting a bridge response when its wall
        // budget runs out: a loop-deadline failure, not a mid-JS kill — the
        // instance stays trustworthy and keeps its state.
        sandbox::init_platform();
        let (link, server) = crate::link::channel_link();
        let handle = spawn_test(interleave_prefix(), 0).expect("spawn instance");
        let counter = Arc::new(AtomicU32::new(0));

        let run = submit_session_job(
            &handle,
            9,
            "hangBump",
            vec![],
            Arc::clone(&link),
            &counter,
            sandbox::Limits {
                wall_time_ms: 200,
                ..Default::default()
            },
        );
        let _ = read_bridge_call(&server);
        let out = run.outcome.recv().expect("run concludes at its wall");
        assert!(!out.tainted, "boundary wall expiry must not taint");
        assert!(matches!(
            out.result.unwrap_err().error,
            sandbox::RunError::WallTimeout
        ));

        // Reuse: same instance, state intact.
        let outcome = handle.call(bump_job());
        assert!(!outcome.tainted);
        assert_eq!(bump_value(&outcome), 2.0);
    }

    #[test]
    fn a_warm_instance_refuses_a_zero_cpu_or_wall_limit() {
        sandbox::init_platform();
        let handle = spawn_test(interleave_prefix(), 0).expect("spawn instance");
        for field in ["cpuTimeMs", "wallTimeMs"] {
            let mut job = bump_job();
            match field {
                "cpuTimeMs" => job.limits.cpu_time_ms = 0,
                _ => job.limits.wall_time_ms = 0,
            }
            let outcome = handle.call(job);
            assert!(!outcome.tainted, "a refusal does not taint");
            let err = outcome.result.unwrap_err().error;
            assert!(
                matches!(&err, sandbox::RunError::InvalidPayload(m) if *m == format!("limits.{field} must be > 0")),
                "got {err:?}"
            );
        }
        // Neither refused call ran: the first real bump sees n = 0.
        assert_eq!(bump_value(&handle.call(bump_job())), 1.0);
    }

    /// A benign event for run 22: a StreamChunk for a stream it never opened
    /// is ignored, but delivering it still costs a turn.
    fn ignored_chunk_for_22() -> sandbox::RunEvent {
        sandbox::RunEvent::Host(Inbound::StreamChunk {
            stream_id: 999,
            data: vec![0],
        })
    }

    #[test]
    fn continuous_frame_traffic_does_not_starve_a_co_resident_deadline() {
        // Starvation hazard: deadlines must be checked on every event, not
        // only on select timeout — a select with a non-empty queue never
        // times out, so traffic to one run could carry an expired co-resident
        // past its wall. The wall must fire as soon as the loop reaches the
        // first event that arrived after it.
        //
        // Shape: suspend A (short wall) and B (no wall), then pump benign
        // frames at B from a producer thread that far outruns the loop's
        // drain rate. A must conclude WallTimeout while the queue is still
        // non-empty, not only once the queue drained empty.
        sandbox::init_platform();
        let (link, server) = crate::link::channel_link();
        let handle = spawn_test(interleave_prefix(), 0).expect("spawn instance");
        let counter = Arc::new(AtomicU32::new(0));

        let b = submit_session_job(
            &handle,
            22,
            "viaTool",
            vec![TestValue::Number(2.0)],
            Arc::clone(&link),
            &counter,
            // B's turns drain the whole flood; its CPU is not under test.
            sandbox::Limits {
                cpu_time_ms: 30_000,
                ..Default::default()
            },
        );
        let (b_run, b_call) = read_bridge_call(&server);
        assert_eq!(b_run, 22);

        let a = submit_session_job(
            &handle,
            21,
            "hangBump",
            vec![],
            Arc::clone(&link),
            &counter,
            sandbox::Limits {
                wall_time_ms: 50,
                ..Default::default()
            },
        );
        let (a_run, _a_call) = read_bridge_call(&server);
        assert_eq!(a_run, 21);

        // Pump until A concluded (or a cap: enqueueing is ~10× faster than a
        // turn, so the cap lasts far past the wall at any plausible ratio).
        // Assumes the feeder thread gets scheduled within A's 50 ms wall —
        // it is runnable the whole time, so only a fully starved scheduler
        // breaks that; revisit if this ever flakes on loaded CI.
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let feeder = {
            let stop = Arc::clone(&stop);
            let events = handle.sender();
            let token = b.token;
            std::thread::spawn(move || {
                for _ in 0..600_000 {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    events
                        .send(sandbox::RoutedEvent::new(token, ignored_chunk_for_22()))
                        .unwrap();
                }
            })
        };

        let out = a
            .outcome
            .recv_timeout(Duration::from_secs(10))
            .expect("run A concludes at its wall despite B's traffic");
        let backlog_at_conclusion = !b.events.is_empty();
        stop.store(true, Ordering::Relaxed);
        feeder.join().unwrap();

        assert!(matches!(
            out.result.unwrap_err().error,
            sandbox::RunError::WallTimeout
        ));
        assert!(!out.tainted, "boundary wall expiry must not taint");
        assert!(
            backlog_at_conclusion,
            "A's wall fired only once B's traffic fully drained — deadline starvation"
        );

        // The instance stayed healthy throughout: settle B normally (its
        // response queues behind the leftover traffic and drains through).
        b.send(bridge_response_event(b_call, 20.0));
        let out_b = b.outcome.recv().expect("run B completes");
        assert!(!out_b.tainted);
    }

    #[test]
    fn a_response_that_arrived_in_time_beats_the_wall_deadline() {
        let rounds = Rounds::new();
        until_in_order(|| answer_in_time_behind_a_busy_turn(&rounds));
    }

    /// Made again when C's turn did not outlast A's wall or began too late for
    /// it, or A's own turns or its end were held up.
    fn answer_in_time_behind_a_busy_turn(rounds: &Rounds) -> Attempt {
        // The inverse guarantee of the arrival-order rule: a settling frame
        // that reached the demux BEFORE the run's wall deadline must be
        // delivered even when the loop only gets to it after the deadline
        // has passed — a busy engine must not turn an answered run into a
        // WallTimeout.
        //
        // Shape: suspend A on a bridge call (wall 800 ms), then occupy the
        // loop with one long CPU turn (run C) and enqueue A's response
        // while C is held at its call — stamped well before A's wall. The loop resumes
        // after A's wall has passed; A must still settle with its value.
        sandbox::init_platform();
        let (link, server, sent) = stamped_link();
        let handle = spawn_alone(interleave_prefix());
        let counter = Arc::new(AtomicU32::new(0));

        // C's turn stays open at its call until A's answer is queued, for a minute at
        // most: that answer is there before A can run again.
        let open = sent.block_at(1);
        let started = Instant::now();
        let a = submit_observed(
            &handle,
            21,
            "hangBump",
            vec![],
            Arc::clone(&link),
            &counter,
            sandbox::Limits {
                wall_time_ms: 800,
                ..Default::default()
            },
            None,
            sent.clone(),
        );
        // Queued right behind A's turn. C may still begin after A's wall.
        let c = rounds.submit(&handle, 23, &link, &counter);
        let (a_run, a_call) = read_bridge_call(&server);
        assert_eq!(a_run, 21);
        if !busy_began(&server, 23) {
            drop(open);
            assert_timed_out_early(&a, &sent, started, 800);
            assert_busy_ended_well(&c);
            return Err("its wall passed before the busy turn".to_string());
        }
        // A waits by the time C's turn begins: its answer arrives then, and
        // is delivered after that turn.
        let answered = sent.at(1);
        a.send_at(bridge_response_event(a_call, 10.0), answered);
        let queued = Instant::now();
        drop(open);

        assert_busy_ended_well(&c);
        let busy = Held {
            began: answered,
            ended: c.end(),
        };
        let out_a = a
            .outcome
            .recv_timeout(Duration::from_secs(5))
            .expect("run A concludes");
        let ended = MayEnd {
            well: true,
            at_wall: Some((started, 800)),
            ..Default::default()
        }
        .check(&out_a.result, a.end())
        .soon_after(busy.ended);
        let v = match &out_a.result {
            Ok(v) => v,
            Err(failure) => {
                let times = sent.times(failure.duration_ms, failure.wall_time_ms, 800);
                // Right only when A itself, without C's turn, was that slow.
                let own = times.own_around(answered, busy.ended, times.end);
                assert!(
                    own >= Duration::from_millis(790),
                    "A's response arrived in time, but its wall ended it after {own:?} of its own"
                );
                return Err("A's own turns were held up".to_string());
            }
        };
        let times = sent.times(v.duration_ms, v.wall_time_ms, 800);
        assert_eq!(testval::from_blob(&v.exports), TestValue::Number(1.0));
        assert!(!out_a.tainted);
        let past = Wait {
            turn: sent.at(0),
            queued,
            from: started + Duration::from_millis(600),
            to: answered + Duration::from_millis(810),
            resumed: busy.ended,
            ended: ended.soon_after(busy.ended),
        };
        // The telemetry triple: duration is real elapsed (C's spin included),
        // wall is A's own logic time (its wait ended when the response
        // ARRIVED), cpu only its turns.
        assert!(v.cpu_time_ms <= v.wall_time_ms && v.wall_time_ms <= v.duration_ms);
        let wait = Wait {
            from: answered,
            to: busy.ended,
            ..past
        };
        let uncounted = busy.check_uncounted(&times, &wait);
        again_if(!rounds.lasted(&c, queued.max(past.to)), TOO_SHORT)?;
        busy.proves(&past)?;
        assert!(v.duration_ms > 810.0, "duration includes the engine's time");
        assert!(
            v.wall_time_ms < 800.0,
            "wall excludes the delivery lag behind C's spin (got {})",
            v.wall_time_ms
        );
        uncounted?;
        again_if(v.wall_time_ms >= OWN_MS, SLOW_TURNS)
    }

    #[test]
    fn the_wall_budget_excludes_engine_time() {
        let rounds = Rounds::new();
        until_in_order(|| finish_a_second_round_trip_after_a_busy_turn(&rounds));
    }

    /// Made again when C's turn did not outlast A's wall or began too late for
    /// it, or A's own turns or its end were held up.
    fn finish_a_second_round_trip_after_a_busy_turn(rounds: &Rounds) -> Attempt {
        // The wall limit erodes on the run's own logic time. A's answer
        // arrives early but is delivered long after `start + wallTimeMs`
        // real time; A must keep its remaining budget and finish a SECOND
        // bridge round-trip afterwards, instead of hitting a real-time
        // deadline that expired while the engine was busy elsewhere.
        sandbox::init_platform();
        let (link, server, sent) = stamped_link();
        let handle = spawn_alone(interleave_prefix());
        // Creates the isolate, so that A's first turn need not.
        assert_eq!(bump_value(&handle.call(bump_job())), 1.0);
        let counter = Arc::new(AtomicU32::new(0));

        // C's turn stays open at its call until A's answer is queued, for a minute at
        // most: that answer is there before A can run again.
        let open = sent.block_at(1);
        let started = Instant::now();
        let a = submit_observed(
            &handle,
            51,
            "twoTools",
            vec![],
            Arc::clone(&link),
            &counter,
            sandbox::Limits {
                wall_time_ms: 800,
                ..Default::default()
            },
            None,
            sent.clone(),
        );
        // Queued right behind A's turn. C may still begin after A's wall.
        let c = rounds.submit(&handle, 53, &link, &counter);
        let (a_run, c1) = read_bridge_call(&server);
        assert_eq!(a_run, 51);
        if !busy_began(&server, 53) {
            drop(open);
            assert_timed_out_early(&a, &sent, started, 800);
            assert_busy_ended_well(&c);
            return Err("its wall passed before the busy turn".to_string());
        }
        // A waits by the time C's turn begins: its answer arrives then, and
        // is delivered after that turn.
        let answered = sent.at(1);
        a.send_at(bridge_response_event(c1, 1.0), answered);
        let queued = Instant::now();
        drop(open);

        assert_busy_ended_well(&c);
        let busy = Held {
            began: answered,
            ended: c.end(),
        };
        let held_up = |failure: &sandbox::FailureOutput| {
            let times = sent.times(failure.duration_ms, failure.wall_time_ms, 800);
            // Without C's turn.
            let own = times.own_around(answered, busy.ended, times.end);
            assert!(
                own >= Duration::from_millis(790) && failure.wall_time_ms >= 790.0,
                "its wall ended A after {own:?} of its own, wall {} ms",
                failure.wall_time_ms
            );
            Err("A's own turns were held up".to_string())
        };
        let may = MayEnd {
            well: true,
            at_wall: Some((started, 800)),
            ..Default::default()
        };

        // C's completion went out on the link before A's turn.
        assert!(matches!(
            read_frame(&server),
            (Addr::Run(53), Outbound::Result { .. })
        ));

        // In an attempt that counts, A resumed with about 500 ms of budget or more
        // left, and after the real-time instant `start + 800 ms`: so the whole
        // second round-trip is past it.
        let c2 = match read_frame(&server) {
            (Addr::Run(51), Outbound::BridgeCall { call_id, .. }) => call_id,
            (Addr::Run(51), Outbound::Result { .. }) => {
                let out_a = a
                    .outcome
                    .recv_timeout(Duration::from_secs(5))
                    .expect("A concludes");
                may.check(&out_a.result, a.end()).soon_after(busy.ended);
                let failure = out_a.result.expect_err("A made no second call");
                return held_up(&failure);
            }
            (addr, other) => panic!("expected a BridgeCall, got {other:?} for {addr:?}"),
        };
        // Not covered: an answer during the turn that made the call. After a
        // long core wait the program wrongly ends the run at its wall then. The
        // repair of that brings this test back with an immediate answer.
        let gone = Instant::now() + Duration::from_secs(10);
        while handle.msgs.running_js() {
            assert!(Instant::now() < gone, "A's turn stayed open");
            std::thread::sleep(Duration::from_millis(1));
        }
        let replied = Instant::now();
        a.send_at(bridge_response_event(c2, 2.0), replied);

        let out_a = a
            .outcome
            .recv_timeout(Duration::from_secs(5))
            .expect("A concludes");
        let ended = may.check(&out_a.result, a.end()).soon_after(busy.ended);
        let v = match &out_a.result {
            Ok(v) => v,
            Err(failure) => {
                let times = sent.times(failure.duration_ms, failure.wall_time_ms, 800);
                // With so much of the limit left, only a long pause before the answer
                // or in the turn that delivers it explains it.
                let own = times.own_around(answered, busy.ended, replied);
                assert!(
                    own.max(times.last_turn_took()) >= Duration::from_millis(400),
                    "A's second answer came after {own:?} of its own and got lost"
                );
                return held_up(failure);
            }
        };
        assert!(!out_a.tainted);
        let times = sent.times(v.duration_ms, v.wall_time_ms, 800);
        assert_eq!(testval::from_blob(&v.exports), TestValue::Number(3.0));
        assert!(
            v.wall_time_ms < 800.0,
            "counted wall stays within the cap (got {})",
            v.wall_time_ms
        );

        let past = Wait {
            turn: sent.at(0),
            queued,
            from: started + Duration::from_millis(300),
            to: answered + Duration::from_millis(810),
            resumed: busy.ended,
            ended: ended.soon_after(busy.ended),
        };
        // The second round trip is A's own time, in its duration and its wall.
        let wait = Wait {
            from: answered,
            to: busy.ended,
            resumed: replied,
            ..past
        };
        let second = replied.saturating_duration_since(times.turn_after(busy.ended));
        let right = (answered - times.start) + second;
        // `check_counted` asks only for the most; A's time up to each answer must be counted.
        times.check_counted_least(right);
        let counted = busy.check_counted(&times, &wait, right);
        again_if(!rounds.lasted(&c, queued.max(past.to)), TOO_SHORT)?;
        busy.proves(&past)?;
        assert!(v.duration_ms > 810.0, "real elapsed ran past the cap");
        counted?;
        again_if(v.wall_time_ms >= OWN_MS, SLOW_TURNS)
    }

    #[test]
    fn a_due_timer_beats_a_job_burst() {
        let rounds = Rounds::new();
        until_in_order(|| queue_a_burst_after_a_due_timer(&rounds));
    }

    /// Made again when the busy turn began after the timer was due, or ended
    /// before the burst was queued.
    fn queue_a_burst_after_a_due_timer(rounds: &Rounds) -> Attempt {
        // A timer that came due while the loop was busy fires before jobs
        // stamped after it — overdue work beats admitting new runs.
        sandbox::init_platform();
        let (link, server, sent) = stamped_link();
        let handle = spawn_alone(timer_order_prefix());
        let counter = Arc::new(AtomicU32::new(0));

        let submitted = Instant::now();
        let a = submit_session_job(
            &handle,
            41,
            "sleepMark",
            vec![TestValue::Number(200.0)],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
        );
        let b = rounds.submit(&handle, 42, &link, &counter);
        // Both calls went out: A's once its timer was set, B's as its turn began.
        assert_eq!(read_bridge_call(&server).0, 41);
        if !busy_began(&server, 42) {
            let out_a = a
                .outcome
                .recv_timeout(Duration::from_secs(5))
                .expect("A concludes");
            assert!(!out_a.tainted);
            let v = out_a.result.expect("A settles via its timer");
            assert_eq!(
                testval::from_blob(&v.exports),
                TestValue::String("t".to_string())
            );
            assert!(a.end() >= submitted + Duration::from_millis(200));
            assert_busy_ended_well(&b);
            return Err("the timer fired before the busy turn".to_string());
        }
        // Enqueue the burst only once A's timer is safely due, so both job
        // stamps land after it.
        let due = sent.at(0) + Duration::from_millis(240);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        let j1 = submit_session_job(
            &handle,
            43,
            "mark",
            vec![],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
        );
        let j2 = submit_session_job(
            &handle,
            44,
            "mark",
            vec![],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
        );
        let queued = Instant::now();

        let out_b = b
            .outcome
            .recv_timeout(Duration::from_secs(30))
            .expect("B completes");
        assert!(!out_b.tainted);
        out_b.result.expect("busyTool() succeeds");
        let out_a = a
            .outcome
            .recv_timeout(Duration::from_secs(5))
            .expect("A concludes");
        // The burst arrived after the timer was due: in every order it comes later.
        let ended = MayEnd {
            well: true,
            ..Default::default()
        }
        .check(&out_a.result, a.end());
        let v = out_a.result.expect("checked above");
        assert!(!out_a.tainted);
        assert_eq!(
            testval::from_blob(&v.exports),
            TestValue::String("t".to_string()),
            "A's due timer must fire before the queued jobs' start turns"
        );
        // The burst ran after the timer: each job sees the mark ahead of its own.
        let v1 = j1
            .outcome
            .recv_timeout(Duration::from_secs(5))
            .expect("mark 1 concludes")
            .result
            .expect("mark 1 ok");
        assert_eq!(
            testval::from_blob(&v1.exports),
            TestValue::String("t,j".to_string())
        );
        let v2 = j2
            .outcome
            .recv_timeout(Duration::from_secs(5))
            .expect("mark 2 concludes")
            .result
            .expect("mark 2 ok");
        assert_eq!(
            testval::from_blob(&v2.exports),
            TestValue::String("t,j,j".to_string())
        );
        let busy = Held {
            began: sent.at(1),
            ended: b.end(),
        };
        let wait = Wait {
            turn: sent.at(0),
            queued,
            from: submitted + Duration::from_millis(200),
            to: queued,
            resumed: busy.ended,
            ended: ended.soon_after(busy.ended),
        };
        busy.check_overlap(wait.ended, busy.ended);
        again_if(!rounds.lasted(&b, queued), TOO_SHORT)?;
        busy.proves(&wait)
    }

    #[test]
    fn a_terminate_queued_behind_its_job_answers_it_without_starting_it() {
        // A Terminate behind its run's job in the instance's channel takes
        // the job out and answers it; the run never starts.
        sandbox::init_platform();
        let (link, server) = crate::link::channel_link();
        let handle = spawn_test(interleave_prefix(), 0).expect("spawn instance");
        let counter = Arc::new(AtomicU32::new(0));

        // A first run whose turn after its tool reply computes for a while.
        let first = submit_session_job(
            &handle,
            31,
            "busyAfterTool",
            vec![TestValue::Number(600_000_000.0)],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
        );
        let (_, c1) = read_bridge_call(&server);
        first.send(bridge_response_event(c1, 10.0));
        // Its second tool call: that turn holds the instance while the job
        // and its Terminate are queued, so no turn takes the job first.
        let (_, c2) = read_bridge_call(&server);

        // hangBump bumps the counter, then suspends on tool(): a start shows.
        let b = submit_session_job(
            &handle,
            32,
            "hangBump",
            vec![],
            Arc::clone(&link),
            &counter,
            sandbox::Limits::default(),
        );
        b.send(sandbox::RunEvent::Host(Inbound::Terminate {
            mode: crate::types::TerminateMode::Soft,
        }));

        let out = b
            .outcome
            .recv_timeout(Duration::from_secs(30))
            .expect("job answered");
        assert!(!out.tainted, "a boundary abandon must not taint");
        assert!(matches!(
            out.result.unwrap_err().error,
            sandbox::RunError::Aborted
        ));

        // The instance stayed healthy and the co-resident is untouched; the
        // aborted run never started (no bump).
        first.send(bridge_response_event(c2, 10.0));
        let out_first = first
            .outcome
            .recv_timeout(Duration::from_secs(30))
            .expect("first run completes");
        assert!(!out_first.tainted);
        let outcome = handle.call(bump_job());
        assert!(!outcome.tainted);
        assert_eq!(
            bump_value(&outcome),
            1.0,
            "hangBump ran after its Terminate"
        );
    }

    #[test]
    fn a_terminate_for_a_run_that_never_arrives_is_discarded() {
        // An event whose token never becomes live is LATE by the channel
        // invariant (its run concluded); the loop closes that turn and serves
        // the next call.
        until_in_order(discard_a_stray_terminate);
    }

    /// Made again when the test saw the turn closed only 250 ms after the send.
    fn discard_a_stray_terminate() -> Attempt {
        sandbox::init_platform();
        let handle = spawn_alone(interleave_prefix());
        let outcome = handle.call(bump_job());
        assert_eq!(bump_value(&outcome), 1.0);

        let sent = Instant::now();
        handle
            .sender()
            .send(sandbox::RoutedEvent::new(
                sandbox::alloc_run_token(),
                sandbox::RunEvent::Host(Inbound::Terminate {
                    mode: crate::types::TerminateMode::Soft,
                }),
            ))
            .unwrap();

        // The send queued the instance, which reads as running JS until the
        // discarding turn closes.
        let took = loop {
            let looked = sent.elapsed();
            if !handle.msgs.running_js() {
                break sent.elapsed();
            }
            assert!(looked < LATE, "the discarding turn stayed open");
            std::thread::sleep(Duration::from_millis(1));
        };

        let outcome = handle.call(bump_job());
        assert!(!outcome.tainted);
        assert_eq!(
            bump_value(&outcome),
            2.0,
            "the stray event left the loop serving"
        );
        again_if(
            took >= Duration::from_millis(250),
            "the discarding turn closed late",
        )
    }

    #[test]
    fn early_frames_of_a_joining_run_are_delivered_not_dropped() {
        // Regression pin at the loop level: a joining run's job and
        // its eagerly-pumped frames are queued together while the loop is
        // busy inside another run's turn. On the merged channel the job is
        // dequeued first by FIFO, so the pre-queued BridgeResponse below
        // must settle the run — the two-channel loop dropped such frames
        // (unknown token) about half the time. Several rounds because the
        // old failure depended on select order.
        sandbox::init_platform();
        let (link, server) = crate::link::channel_link();
        let handle = spawn_alone(interleave_prefix());
        let counter = Arc::new(AtomicU32::new(0));

        // Eight rounds in which job and early frame were queued during A's turn.
        let rounds = Rounds(std::cell::Cell::new(800_000_000.0));
        let mut in_order = 0;
        let mut first_call = None;
        for round in 0..40u32 {
            // Occupy the loop with a CPU-bound turn, which calls the tool as it begins.
            let a = rounds.submit(&handle, 200 + round, &link, &counter);
            let a_call = loop {
                match read_frame(&server) {
                    (Addr::Run(id), Outbound::BridgeCall { call_id, .. }) => {
                        assert_eq!(id, 200 + round, "a call too many");
                        break call_id;
                    }
                    (_, Outbound::Result { .. }) => {}
                    (addr, other) => panic!("got {other:?} for {addr:?}"),
                }
            };

            // Each round makes two calls, and every id is used once.
            let first = *first_call.get_or_insert(a_call);
            assert_eq!(a_call, first + 2 * round, "the calls of all runs in order");

            // While that turn runs, enqueue the joining run AND the response
            // to the bridge call its start turn will make.
            let b = submit_session_job(
                &handle,
                100 + round,
                "viaTool",
                vec![TestValue::Number(f64::from(round))],
                Arc::clone(&link),
                &counter,
                sandbox::Limits::default(),
            );
            b.send(bridge_response_event(a_call + 1, 7.0));
            let queued = Instant::now();

            let out_b = b
                .outcome
                .recv_timeout(Duration::from_secs(30))
                .expect("the joining run settles — its early frame was delivered, not dropped");
            assert!(!out_b.tainted);
            let v = out_b.result.expect("viaTool succeeds");
            let value = [f64::from(round), 7.0].map(TestValue::Number).to_vec();
            assert_eq!(testval::from_blob(&v.exports), TestValue::Array(value));
            let b_call = loop {
                match read_frame(&server) {
                    (Addr::Run(id), Outbound::BridgeCall { call_id, .. }) => break (id, call_id),
                    (_, Outbound::Result { .. }) => {}
                    (addr, other) => panic!("got {other:?} for {addr:?}"),
                }
            };
            assert_eq!(b_call, (100 + round, a_call + 1), "the joining run's call");
            assert_busy_ended_well(&a);
            in_order += u32::from(rounds.lasted(&a, queued));
            if in_order == 8 {
                let mut rest = server.try_iter();
                let more = rest.any(|(_, msg)| !matches!(msg, Outbound::Result { .. }));
                assert!(!more, "a message too many");
                return;
            }
        }
        panic!("only {in_order} of 40 early frames came during a turn");
    }

    #[test]
    fn a_prefix_that_throws_at_top_level_marks_the_outcome_prefix_failed() {
        sandbox::init_platform();
        let throwing = Arc::new(PrefixData {
            id: 0,
            code: "throw new Error('setup failed')".to_string(),
            filename: None,
            hash: [0; 16],
            heap: Default::default(),
            globals: Vec::new(),
            declared_globals: Vec::new(),
            declared_imports: Vec::new(),
            code_cache: Default::default(),
        });
        let dead = spawn_test(throwing, 0).expect("spawn instance");
        let first = dead.call(bump_job());
        assert!(first.tainted);
        assert!(first.prefix_failed);
        assert!(matches!(
            first.result.unwrap_err().error,
            sandbox::RunError::RuntimeError(_)
        ));
        // Joiners get the same answer, flag included.
        let second = dead.call(bump_job());
        assert!(second.prefix_failed);
    }

    #[test]
    fn a_prefix_that_ends_evaluation_over_its_cap_fails_without_breaking() {
        sandbox::init_platform();
        let heavy = Arc::new(PrefixData {
            id: 0,
            code: "let s = 'x'.repeat(1024 * 1024)\n\
                   while (s.length < 64 * 1024 * 1024) s = s + s\n\
                   s.charCodeAt(s.length - 1)\n\
                   globalThis.keep = s\n\
                   export function bump() { return 1 }"
                .to_string(),
            filename: None,
            hash: [0; 16],
            heap: Default::default(),
            globals: Vec::new(),
            declared_globals: Vec::new(),
            declared_imports: Vec::new(),
            code_cache: Default::default(),
        });
        let handle = spawn_test(heavy, 32).expect("spawn instance");
        let outcome = handle.call(bump_job());
        assert!(outcome.tainted);
        assert!(!outcome.prefix_failed, "the heap cap depends on load");
        assert!(matches!(
            outcome.result.unwrap_err().error,
            sandbox::RunError::MemoryLimit
        ));
    }

    #[test]
    fn a_failed_warm_up_answers_every_queued_job_with_the_failure() {
        sandbox::init_platform();
        // A prefix that cannot warm up: the instance responds with the
        // warm-up failure to the triggering job and to every job that joins
        // before the handle drops; after the drop a call is dead-instance.
        let looping = Arc::new(PrefixData {
            id: 0,
            code: "for (;;) {}".to_string(),
            filename: None,
            hash: [0; 16],
            heap: Default::default(),
            globals: Vec::new(),
            declared_globals: Vec::new(),
            declared_imports: Vec::new(),
            code_cache: Default::default(),
        });
        let dead = spawn_test(looping, 0).expect("spawn instance");
        let first = dead.call(bump_job());
        assert!(first.tainted);
        // The budget is load-dependent: it never marks the prefix broken.
        assert!(!first.prefix_failed);
        assert!(matches!(
            first.result.unwrap_err().error,
            sandbox::RunError::WarmupLimit
        ));
        let second = dead.call(bump_job());
        assert!(second.tainted);
        assert!(matches!(
            second.result.unwrap_err().error,
            sandbox::RunError::WarmupLimit
        ));
        let sender = dead.sender();
        drop(dead);
        // The registry dropped the handle: the instance drains and ends, and a
        // leaked sender gets the dead-instance outcome instead of hanging.
        std::thread::sleep(Duration::from_millis(50));
        let (tx, rx) = crossbeam_channel::bounded(1);
        let mut job = bump_job();
        job.release = Some(Box::new(move |outcome| {
            tx.send(outcome).ok();
        }));
        let msg = sandbox::RoutedEvent::new(0, sandbox::RunEvent::Job(Box::new(job)));
        let late = match sender.send(msg) {
            Err(_) => sandbox::dead_instance_outcome(),
            Ok(()) => rx
                .recv()
                .unwrap_or_else(|_| sandbox::dead_instance_outcome()),
        };
        assert!(matches!(
            late.result.unwrap_err().error,
            sandbox::RunError::Internal(_) | sandbox::RunError::WarmupLimit
        ));
    }

    // ── The frontend's admission check ──────────────────────────────────

    fn checked(registry: WarmRegistry) -> (WarmRegistry, Arc<RecordingAdmission>) {
        let asks = Arc::new(RecordingAdmission::default());
        let hook: Arc<dyn Admission> = asks.clone();
        (registry.with_admission(Some(hook)), asks)
    }

    fn acquire_busy(reg: &WarmRegistry, prefix: &str) -> Acquired {
        reg.acquire(
            prefix,
            0,
            caps(TEST_CAP),
            false,
            &|| panic!("no free core: the call must not spawn"),
            &|| true,
        )
    }

    #[test]
    fn every_fresh_run_asks_the_check_with_its_kind_and_the_starting_caps() {
        let (registry, asks) = checked(WarmRegistry::new(0, 0));
        let starting = |r: &WarmRegistry| r.starting.load(Ordering::Relaxed);
        let oneoff = registry.reserve_oneoff(TEST_CAP).unwrap();
        assert!(oneoff.is_some(), "a one-off starts an isolate");
        let first = att(acquire(&registry, "p", TEST_CAP));
        assert_eq!(
            starting(&registry),
            2 * TEST_CAP,
            "a spawn starts an isolate"
        );
        let joined = att(acquire_busy(&registry, "p"));
        assert_eq!(starting(&registry), 2 * TEST_CAP, "a join starts none");
        // The instance's first job creates its isolate.
        assert_eq!(bump_value(&call_via(&first, bump_job())), 1.0);
        assert_eq!(starting(&registry), TEST_CAP);
        registry.release("p", joined.id, false, 0, 0.0, 0.0, true);
        registry.release("p", first.id, false, 0, 0.0, 0.0, true);
        let reused = att(acquire_busy(&registry, "p"));
        assert_eq!(starting(&registry), TEST_CAP, "a reuse starts none");
        assert_eq!(
            asks.kinds(),
            [
                AskKind::OneOff,
                AskKind::Spawn,
                AskKind::Join,
                AskKind::Reuse
            ]
        );
        let seen: Vec<u64> = asks
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|a| a.starting_bytes)
            .collect();
        assert_eq!(seen, [0, TEST_CAP, 2 * TEST_CAP, TEST_CAP]);
        assert!(asks
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|a| a.cap_bytes == TEST_CAP));
        drop(oneoff);
        assert_eq!(starting(&registry), 0);
        registry.release("p", reused.id, false, 0, 0.0, 0.0, true);
        registry.release_oneoff(TEST_CAP, false, 0.0, 0.0);
    }

    #[test]
    fn a_refusal_by_the_check_takes_nothing() {
        let (registry, asks) = checked(WarmRegistry::new(0, 0));
        asks.refuse.lock().unwrap().push(AskKind::OneOff);
        assert!(matches!(
            registry.reserve_oneoff(TEST_CAP),
            Err(Refusal::Capacity(msg)) if msg == "no OneOff"
        ));
        assert_eq!(registry.stats().oneoff_running, 0);

        asks.refuse.lock().unwrap().push(AskKind::Spawn);
        assert!(matches!(
            acquire(&registry, "p", TEST_CAP),
            Acquired::Denied(Refusal::Capacity(msg)) if msg == "no Spawn"
        ));
        assert_eq!(registry.stats().warm_busy, 0);
        assert_eq!(registry.starting.load(Ordering::Relaxed), 0);

        asks.refuse.lock().unwrap().clear();
        let first = att(acquire(&registry, "p", TEST_CAP));
        asks.refuse.lock().unwrap().push(AskKind::Join);
        assert!(matches!(
            acquire_busy(&registry, "p"),
            Acquired::Denied(Refusal::Capacity(msg)) if msg == "no Join"
        ));
        assert_eq!(
            (registry.stats().warm_busy, registry.stats().warm_runs),
            (1, 1)
        );
        assert_eq!(bump_value(&call_via(&first, bump_job())), 1.0);
        registry.release("p", first.id, false, 0, 0.0, 0.0, true);

        asks.refuse.lock().unwrap().push(AskKind::Reuse);
        assert!(matches!(
            acquire_busy(&registry, "p"),
            Acquired::Denied(Refusal::Capacity(msg)) if msg == "no Reuse"
        ));
        assert_eq!(registry.stats().warm_idle, 1);
        assert_eq!(registry.starting.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn the_memory_lines_refuse_before_the_check_is_asked() {
        // The admission line: 128 MB at 800 of 900 MB does not fit.
        let (registry, asks) = checked(WarmRegistry::new(0, 900 * TEST_MB));
        registry.set_usage_for_test(800 * TEST_MB);
        assert!(matches!(
            acquire(&registry, "p", TEST_CAP),
            Acquired::Refused(_)
        ));
        assert!(matches!(
            registry.reserve_oneoff(TEST_CAP),
            Err(Refusal::Capacity(_))
        ));
        assert!(asks.kinds().is_empty());

        // A join at the warm budget.
        let (registry, asks) = checked(WarmRegistry::new(100 * TEST_MB, 0));
        registry.set_usage_for_test(50 * TEST_MB);
        let first = att(acquire(&registry, "p", TEST_CAP));
        registry.set_usage_for_test(200 * TEST_MB);
        assert!(matches!(acquire_busy(&registry, "p"), Acquired::Refused(_)));
        assert_eq!(asks.kinds(), [AskKind::Spawn]);
        registry.release("p", first.id, false, 0, 0.0, 0.0, true);
    }

    #[test]
    fn a_further_spawn_the_check_refuses_joins_instead() {
        if sandbox::core_count() < 2 {
            return;
        }
        sandbox::init_platform();
        let (registry, asks) = checked(WarmRegistry::new(0, 0));
        let spin =
            prefix_of("export function bump() { for (let i = 0; i < 1e9; i++) {} return 1 }");
        let first = att(registry.acquire(
            "p",
            0,
            caps(TEST_CAP),
            true,
            &|| spawn_test(Arc::clone(&spin), 0),
            &|| true,
        ));
        // The instance runs JS: a free core would open another one.
        let (tx, rx) = crossbeam_channel::bounded(1);
        let mut job = bump_job();
        job.release = Some(Box::new(move |outcome| {
            tx.send(outcome).ok();
        }));
        first
            .sender()
            .send(sandbox::RoutedEvent::new(
                0,
                sandbox::RunEvent::Job(Box::new(job)),
            ))
            .expect("instance accepts the job");
        std::thread::sleep(Duration::from_millis(50));
        asks.refuse.lock().unwrap().push(AskKind::Spawn);
        asks.seen.lock().unwrap().clear();
        let joined = att(registry.acquire(
            "p",
            0,
            caps(TEST_CAP),
            true,
            &|| panic!("the refused spawn must not start"),
            &|| true,
        ));
        assert_eq!(joined.id, first.id);
        assert_eq!(asks.kinds(), [AskKind::Spawn, AskKind::Join]);
        assert!(rx.recv().expect("instance answers").result.is_ok());
        registry.release("p", joined.id, false, 0, 0.0, 0.0, true);
        registry.release("p", first.id, false, 0, 0.0, 0.0, true);
    }
}
