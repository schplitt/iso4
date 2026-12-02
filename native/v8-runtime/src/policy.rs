//! Eviction and memory-pressure policy: pure decision functions.
//!
//! Every function here takes its facts as parameters and returns a verdict —
//! no clock reads, no RSS reads, no registry access. `warm.rs` gathers the
//! facts under its lock, calls in, and performs what comes back. That split
//! keeps the acceptance tests plain unit tests (a hand-written fact slice in,
//! an assertion on the verdict out) and makes the rules replaceable, which
//! a future prefix-aware acquire policy will rely on. Pattern reference: denoland/celld
//! `crates/logic` (`pressure.rs` for the watermark mechanics).
//!
//! The pressure model is celld's, whole (decided 2026-08-14): ONE mark.
//! The warm budget (`memoryBudgetMb` → `--warm-budget-bytes`, celld's
//! `CELLD_MAX_RSS_MB` shape, 0 disables) is the ceiling: usage at/above it
//! latches shedding — evict idle instances by score AND stop pooling new
//! ones (a run without an idle instance goes cold one-off; reuse stays
//! allowed, it adds no memory) — and the latch releases at 4/5 of the
//! ceiling, the hysteresis gap that stops evict/admit flapping. There is
//! deliberately NO instance-count cap (celld defaults its resident
//! ceiling to `usize::MAX`; a default count cap caused them eviction
//! churn) and no grace period after last use — the `memoryBytes × idleTime^1.2`
//! score already sends a just-used instance to the back of every pass
//! (celld sheds in plain LRU order for the same reason).
//!
//! Above the budget sits ONE more line (#77): the hard admission line at
//! 90% of (container limit − Node reserve). [`admit_isolate`] refuses to
//! CREATE an isolate that could tip the container into an OOM kill; it
//! never gates reuse. Both rules read measured GLOBAL container memory —
//! see `container.rs`.

use std::time::Instant;

/// What the victim picker knows about one idle instance. Busy instances are
/// never candidates and must not appear in the slice.
#[derive(Clone, Copy, Debug)]
pub struct VictimFact {
    /// Heap plus ArrayBuffer bytes reported when the instance last finished a call.
    pub memory_bytes: u64,
    /// When the instance last finished a call.
    pub last_used: Instant,
}

/// Pick the instance to evict: highest `memoryBytes × idleSecs^`[`AGE_EXPONENT`],
/// ties to the longest-idle. Returns an index into `idle`, or `None` when it
/// is empty.
///
/// The product prefers a young hoarder over an old small idler once the
/// heap difference outweighs the age difference, and degenerates to plain
/// LRU when heap sizes are equal (including the all-zero accounting case).
/// Among byte-identical facts the caller's slice order decides — callers
/// that need stable output across runs must present a stable order.
pub fn pick_victim(idle: &[VictimFact], now: Instant) -> Option<usize> {
    idle.iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| {
            score(a, now)
                .partial_cmp(&score(b, now))
                .unwrap_or(std::cmp::Ordering::Equal)
                // Equal scores: the earlier `last_used` (longer idle) wins.
                .then_with(|| b.last_used.cmp(&a.last_used))
        })
        .map(|(i, _)| i)
}

/// Age outweighs size: a fat instance may be an infrequently called one that
/// is still genuinely in use, while an old one is simply unused. Superlinear
/// because a plain factor would scale every score alike and change no
/// ranking at all.
pub const AGE_EXPONENT: f64 = 1.2;

/// Seconds as `f64`, so sub-microsecond gaps between back-to-back releases
/// stay distinct (an integer-second clock would zero them and push the
/// choice into the tie-break).
///
/// Overflow is unreachable, which is why this needs no saturating guard
/// where the old `u128` product did: the absolute worst case is
/// `u64::MAX` bytes × `Duration::MAX` seconds raised to the exponent,
/// ≈ 1.8e19 × 1.3e23 ≈ 2e42, some 266 orders of magnitude below `f64::MAX`.
/// Past 2^53 the product loses exact integer precision, but only in the
/// ~1e-16 relative range — two scores that close are a tie either way, and
/// the tie-break decides them deterministically. No NaN path either: both
/// factors are non-negative and finite, and `0.0.powf` is `0.0`.
fn score(fact: &VictimFact, now: Instant) -> f64 {
    let idle_secs = now.saturating_duration_since(fact.last_used).as_secs_f64();
    fact.memory_bytes as f64 * idle_secs.powf(AGE_EXPONENT)
}

/// What the last completed shed pass measured — the futility check compares
/// the next usage sample against this. Passes are synchronous (victims are
/// dropped under the registry lock), so a recorded pass has always "landed";
/// only the OS's lazy page reclaim lags behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PassOutcome {
    /// The usage sample the pass acted on.
    pub usage_at_pass: u64,
}

/// Everything the watermark decision reads. Gathered under the registry
/// lock so the counts are consistent with each other.
#[derive(Clone, Copy, Debug)]
pub struct PressureFacts {
    /// Measured GLOBAL container memory (cgroup working set, Node host
    /// included — the number the OOM killer charges; child RSS where no
    /// cgroup exists). Not summed heap numbers — those undercount:
    /// external ArrayBuffers, V8 overhead, allocator fragmentation.
    pub usage_bytes: u64,
    /// The warm budget: the one mark. Shedding latches at/above it and
    /// releases at 4/5 of it. `0` disables watermarks entirely.
    pub budget_bytes: u64,
    /// The shedding latch as of the previous verdict.
    pub was_shedding: bool,
    /// The last completed shed pass, `None` once the latch released.
    pub last_pass: Option<PassOutcome>,
    /// Idle instances currently evictable.
    pub idle_count: usize,
}

/// The watermark verdict. The caller stores `shedding` back as the next
/// call's `was_shedding`, drops `evict` victims (chosen by [`pick_victim`]),
/// records a [`PassOutcome`] if it dropped any, and clears `last_pass`
/// whenever `shedding` is false.
///
/// While `shedding` is true the caller also refuses to pool NEW instances
/// (celld: a node over its ceiling "may keep serving on the isolates it
/// already has, but must not build another") — reuse of existing warmth
/// stays allowed, it adds no memory. Shedding and the admission stop are
/// deliberately ONE state, not two marks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PressureVerdict {
    /// The latch: RSS reached the budget, or a prior crossing has not yet
    /// fallen back to 4/5 of it.
    pub shedding: bool,
    /// How many idle instances this pass should evict (0 = none).
    pub evict: usize,
}

/// Fold one RSS sample into the watermark state.
///
/// Mechanics from celld's `pressure.rs` / `load_sampled`:
/// - one mark with hysteresis — act at/above the budget, keep shedding
///   until at/below 4/5 of it, so eviction doesn't flap;
/// - per-pass shed target derived from what is actually evictable
///   (a tenth of the idle population, at least one);
/// - futility check — when the last pass left RSS flat (within 5 %),
///   stop walking instead of evicting the world: freed heap returns to the
///   OS lazily, and a budget below the process's floor must not empty the
///   pool for nothing. The latch HOLDS while the walk stops (admission
///   stays closed); a sample that moves either way re-arms the walk.
pub fn watermark_action(facts: &PressureFacts) -> PressureVerdict {
    if facts.budget_bytes == 0 {
        return PressureVerdict {
            shedding: false,
            evict: 0,
        };
    }
    let release = facts.budget_bytes / 5 * 4;
    let shedding = facts.usage_bytes >= facts.budget_bytes
        || (facts.was_shedding && facts.usage_bytes > release);
    if !shedding || facts.idle_count == 0 {
        return PressureVerdict { shedding, evict: 0 };
    }
    if let Some(last) = facts.last_pass {
        let flat = facts.usage_bytes.abs_diff(last.usage_at_pass) <= last.usage_at_pass / 20;
        if flat {
            return PressureVerdict { shedding, evict: 0 };
        }
    }
    PressureVerdict {
        shedding,
        evict: shed_target(facts.idle_count),
    }
}

/// Headroom above the advertised cap before the terminating line: the
/// geometric mean of the cap and 8 MB (8 → +8, 128 → +32, 512 → +64).
/// Monotonic, so a bigger cap never yields a smaller ceiling.
pub fn heap_band_mb(cap_mb: u32) -> u32 {
    if cap_mb == 0 {
        return 0;
    }
    let band = ((8.0 * f64::from(cap_mb)).sqrt()).round();
    band as u32
}

/// Consecutive over-the-soft-line finishes before an instance is retired.
/// One crossing is a spike; two in a row is growth.
pub const SOFT_LINE_STRIKES: u8 = 2;

/// The soft line's verdict at one release: `(strikes, retire)`. A finish
/// under the line clears the count.
pub fn soft_strike(prev: u8, over_soft: bool) -> (u8, bool) {
    if !over_soft {
        return (0, false);
    }
    let strikes = prev.saturating_add(1);
    (strikes, strikes >= SOFT_LINE_STRIKES)
}

/// A tenth of the idle population per pass, at least one. A proportion of
/// what was just measured, because an eviction's effect on the sample is
/// not visible until a later one — one-at-a-time feedback would stall.
fn shed_target(idle_count: usize) -> usize {
    (idle_count / 10).max(1)
}

/// Everything the isolate-admission decision reads.
#[derive(Clone, Copy, Debug)]
pub struct AdmitFacts {
    /// Measured global container usage (same meter as [`PressureFacts`]).
    pub usage_bytes: u64,
    /// The run's own TERMINATING heap cap in bytes — the hard line, cap
    /// plus band, since that is what the isolate may actually reach.
    /// `0` = uncapped.
    pub run_cap_bytes: u64,
    /// The hard admission line — `container::admission_line_bytes()`.
    /// `0` = no container limit readable, the line is disabled.
    pub hard_line_bytes: u64,
    /// The warm budget (the 80% mark) — the refusal line for UNCAPPED
    /// runs, whose worst case no arithmetic can bound. `0` = disabled.
    pub budget_bytes: u64,
}

/// Thread-utilization line, per-mille: a spawn is justified when a
/// prefix's CPU demand exceeds its instances × this, and a join skips
/// instances hotter than this (pack-with-spillover).
pub const UTILIZATION_TARGET_PERMILLE: u32 = 800;

/// Everything the join-or-spawn decision reads about one prefix.
#[derive(Clone, Copy, Debug)]
pub struct SpawnFacts {
    /// Arrival-rate EWMA (runs/second).
    pub arrivals_per_sec: f64,
    /// Mean CPU per run (EWMA, ms). `None` = no run of this prefix has
    /// completed yet.
    pub cpu_ms_per_run: Option<f64>,
    /// Live (non-dead) instances of the prefix.
    pub live_instances: usize,
    /// CPU cores — the per-prefix instance ceiling (more can never
    /// execute in parallel).
    pub cores: usize,
}

/// Open another instance for this prefix, or join a busy one?
///
/// Spawn when CPU demand — arrivals/s × CPU/run, i.e. thread-seconds per
/// second — exceeds what the live instances absorb at the utilization
/// target. Unknown CPU (nothing completed yet) spawns: today's
/// one-instance-per-run behavior until data exists, so a compute-heavy
/// prefix is never serialized by a wrong guess.
/// Gap: memory is not a signal here, see DESIGN.md §10 ("joins by CPU only").
pub fn should_spawn(f: &SpawnFacts) -> bool {
    if f.live_instances >= f.cores {
        return false;
    }
    let Some(cpu_ms) = f.cpu_ms_per_run else {
        return true;
    };
    let demand_threads = f.arrivals_per_sec * cpu_ms / 1000.0;
    let absorbed = f.live_instances as f64 * f64::from(UTILIZATION_TARGET_PERMILLE) / 1000.0;
    demand_threads > absorbed
}

/// One prefix's run shape for the slot formula. The times are UNCONTENDED
/// minima (`warm.rs`), not averages — loaded readings would feed the
/// formula its own back-pressure.
#[derive(Clone, Copy, Debug)]
pub struct SlotFacts {
    /// Arrival-rate EWMA (runs/second) — the aggregation weight.
    pub arrivals_per_sec: f64,
    /// Wall per run (ms): execution plus waits.
    pub wall_ms: f64,
    /// Active execution per run (ms).
    pub cpu_ms: f64,
}

/// Fitted over 47 measured throughput curves: longer runs need more slots,
/// CPU-hungry runs need fewer. The exponents are not 1 — plain Little's law
/// overshoots short runs badly.
const SLOT_COEFFICIENT: f64 = 5.0;
const SLOT_WALL_EXPONENT: f64 = 0.7;
const SLOT_CPU_EXPONENT: f64 = 1.2;

/// How many runs the host may keep in flight for this workload shape.
///
/// Prefixes fold into one shape by arrival-weighted mean — one number over
/// a shared machine, so the busiest prefix decides most of it. A mix
/// therefore lands between what its halves would each ask for (#142).
/// Floored at `cores`.
/// @param prefixes every prefix with a usable, non-stale sample
/// @param cores the CPU count
pub fn target_slots(prefixes: &[SlotFacts], cores: usize) -> usize {
    let cores_f = cores.max(1) as f64;
    let total_weight: f64 = prefixes.iter().map(|p| p.arrivals_per_sec.max(0.0)).sum();
    // No arrival-rate signal yet (a single run, so no inter-arrival gap):
    // weight every prefix equally rather than dropping them all.
    let (wall_ms, cpu_ms) = if total_weight > 0.0 {
        (
            prefixes
                .iter()
                .map(|p| p.wall_ms * p.arrivals_per_sec.max(0.0))
                .sum::<f64>()
                / total_weight,
            prefixes
                .iter()
                .map(|p| p.cpu_ms * p.arrivals_per_sec.max(0.0))
                .sum::<f64>()
                / total_weight,
        )
    } else if prefixes.is_empty() {
        return cores.max(1);
    } else {
        let n = prefixes.len() as f64;
        (
            prefixes.iter().map(|p| p.wall_ms).sum::<f64>() / n,
            prefixes.iter().map(|p| p.cpu_ms).sum::<f64>() / n,
        )
    };
    if wall_ms.is_nan() || wall_ms <= 0.0 || cpu_ms.is_nan() || cpu_ms <= 0.0 {
        return cores.max(1);
    }
    let slots = SLOT_COEFFICIENT * cores_f * wall_ms.powf(SLOT_WALL_EXPONENT)
        / cpu_ms.powf(SLOT_CPU_EXPONENT);
    if !slots.is_finite() {
        return cores.max(1);
    }
    // usize::MAX would overflow the u32 the wire carries; the host clamps
    // too, but a nonsense number should never leave this function.
    (slots.round() as u64).clamp(cores.max(1) as u64, u64::from(u32::MAX)) as usize
}

/// What join routing knows about one live instance. Dead (tainted /
/// retiring / cap-mismatched) instances must not appear in the slice.
#[derive(Clone, Copy, Debug)]
pub struct JoinFact {
    /// Runs currently attached (parked ones included).
    pub in_flight: usize,
    /// Recent thread utilization, per-mille (0 = idle or parked).
    pub util_permille: u32,
}

/// Pack: the FULLEST instance whose thread is not saturated — joins
/// concentrate so surplus instances drain to idle and become evictable.
/// `None` = every instance is saturated (the caller spills over to a spawn,
/// then to [`join_fallback`]).
pub fn pick_join_target(instances: &[JoinFact]) -> Option<usize> {
    instances
        .iter()
        .enumerate()
        .filter(|(_, f)| f.util_permille < UTILIZATION_TARGET_PERMILLE)
        .max_by_key(|(_, f)| f.in_flight)
        .map(|(i, _)| i)
}

/// Everything is saturated and no spawn is possible: the least-utilized
/// instance takes the run anyway — degraded latency, correct behavior.
pub fn join_fallback(instances: &[JoinFact]) -> Option<usize> {
    instances
        .iter()
        .enumerate()
        .min_by_key(|(_, f)| (f.util_permille, f.in_flight))
        .map(|(i, _)| i)
}

/// May a NEW isolate be created for this run? (#77 ruling: never create an
/// isolate whose own cap could tip the container over the hard line — the
/// newest admission always leaves one worst-case isolate of headroom.)
///
/// - Capped run: admit iff `usage + cap` stays at or below the hard line.
/// - Uncapped run (`memoryMb: 0`): the sum is meaningless, so the budget
///   mark is the refusal line instead — the riskiest heap is not admitted
///   once memory is already tight (ruled 2026-09-03). Budget disabled ⇒
///   the caller opted out of protection ⇒ admit.
///
/// Reuse/join is deliberately NOT gated here: an existing isolate adds no
/// memory.
pub fn admit_isolate(facts: &AdmitFacts) -> bool {
    if facts.run_cap_bytes == 0 {
        return facts.budget_bytes == 0 || facts.usage_bytes < facts.budget_bytes;
    }
    facts.hard_line_bytes == 0
        || facts.usage_bytes.saturating_add(facts.run_cap_bytes) <= facts.hard_line_bytes
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const MB: u64 = 1024 * 1024;

    fn fact(heap_mb: u64, idle: Duration, now: Instant) -> VictimFact {
        VictimFact {
            memory_bytes: heap_mb * MB,
            last_used: now - idle,
        }
    }

    #[test]
    fn the_slot_formula_separates_waiting_work_from_computing_work() {
        // An HTTP-shaped run: 200 ms of waiting, a twentieth of a
        // millisecond of CPU. Little's law says thousands in flight.
        let io = SlotFacts {
            arrivals_per_sec: 100.0,
            wall_ms: 200.0,
            cpu_ms: 0.05,
        };
        // A compute-shaped run: the wall IS the CPU.
        let cpu = SlotFacts {
            arrivals_per_sec: 100.0,
            wall_ms: 3.4,
            cpu_ms: 3.4,
        };

        let io_slots = target_slots(&[io], 2);
        let cpu_slots = target_slots(&[cpu], 2);
        assert!(
            io_slots > 1000,
            "wait-dominated work wants thousands, got {io_slots}"
        );
        assert!(
            (4..=12).contains(&cpu_slots),
            "compute-bound work wants a handful, got {cpu_slots}"
        );
    }

    #[test]
    fn a_shorter_run_of_the_same_shape_wants_more_slots() {
        // Same wall/cpu ratio, a tenth the run: the fixed per-run cost the
        // guest cannot see means shorter runs need deeper pipelining.
        let long = SlotFacts {
            arrivals_per_sec: 10.0,
            wall_ms: 100.0,
            cpu_ms: 1.0,
        };
        let short = SlotFacts {
            arrivals_per_sec: 10.0,
            wall_ms: 10.0,
            cpu_ms: 0.1,
        };
        assert!(target_slots(&[short], 4) > target_slots(&[long], 4));
    }

    #[test]
    fn prefixes_fold_by_arrival_share() {
        let io = SlotFacts {
            arrivals_per_sec: 900.0,
            wall_ms: 200.0,
            cpu_ms: 0.05,
        };
        let cpu = SlotFacts {
            arrivals_per_sec: 100.0,
            wall_ms: 3.4,
            cpu_ms: 3.4,
        };
        let mixed = target_slots(&[io, cpu], 2);
        // Between the two, and nearer the prefix taking most of the traffic.
        assert!(mixed > target_slots(&[cpu], 2));
        assert!(mixed < target_slots(&[io], 2));
    }

    #[test]
    fn nothing_measured_yet_falls_back_to_one_run_per_core() {
        assert_eq!(target_slots(&[], 4), 4);
        // A sample with no usable times is not a reason to admit nothing.
        let empty = SlotFacts {
            arrivals_per_sec: 5.0,
            wall_ms: 0.0,
            cpu_ms: 0.0,
        };
        assert_eq!(target_slots(&[empty], 4), 4);
    }

    #[test]
    fn the_core_count_is_a_floor_not_a_suggestion() {
        // A run that somehow reports more CPU than wall must never take the
        // sandbox below one job per core.
        let absurd = SlotFacts {
            arrivals_per_sec: 1.0,
            wall_ms: 0.001,
            cpu_ms: 500.0,
        };
        assert_eq!(target_slots(&[absurd], 8), 8);
    }

    #[test]
    fn the_band_shrinks_as_a_share_of_a_growing_cap() {
        assert_eq!(heap_band_mb(0), 0, "uncapped has no band");
        assert_eq!(heap_band_mb(8), 8, "at 8 MB the band equals the cap");
        assert_eq!(heap_band_mb(32), 16);
        assert_eq!(heap_band_mb(128), 32);
        assert_eq!(heap_band_mb(512), 64);
    }

    #[test]
    fn the_ceiling_never_shrinks_as_the_cap_grows() {
        let mut prev = 0u32;
        for cap in 1u32..=4096 {
            let ceiling = cap + heap_band_mb(cap);
            assert!(
                ceiling >= prev,
                "cap {cap} lowered the ceiling to {ceiling}"
            );
            prev = ceiling;
        }
    }

    #[test]
    fn one_soft_crossing_is_forgiven_and_two_in_a_row_retire() {
        let (strikes, retire) = soft_strike(0, true);
        assert_eq!((strikes, retire), (1, false), "first crossing only counts");
        assert_eq!(soft_strike(strikes, true), (2, true), "second retires");
    }

    #[test]
    fn a_clean_finish_clears_the_strike_count() {
        assert_eq!(soft_strike(1, false), (0, false));
    }

    #[test]
    fn scoring_prefers_a_young_hoarder_over_a_modest_idler() {
        let now = Instant::now();
        // 90 MB × 10 s ≈ 9.4e14 outweighs 3 MB × 60 s ≈ 1.9e14.
        let idle = [
            fact(3, Duration::from_secs(60), now),
            fact(90, Duration::from_secs(10), now),
        ];
        assert_eq!(pick_victim(&idle, now), Some(1));
    }

    #[test]
    fn scoring_prefers_a_long_idler_over_a_just_used_hoarder() {
        let now = Instant::now();
        // 1 MB × 1 h ≈ 3.8e15 outweighs 50 MB × 1 ms ≈ 5.2e10: enough age
        // beats any heap advantage — the product works in both directions.
        let idle = [
            fact(50, Duration::from_millis(1), now),
            fact(1, Duration::from_secs(3600), now),
        ];
        assert_eq!(pick_victim(&idle, now), Some(1));
    }

    #[test]
    fn age_outweighs_size_where_a_linear_product_would_not() {
        let now = Instant::now();
        // Linear would take the hoarder (100×20 = 2000 > 30×60 = 1800); the
        // exponent takes the older one (100×20^1.2 ≈ 3.6e3 < 30×60^1.2 ≈ 4.1e3).
        let idle = [
            fact(100, Duration::from_secs(20), now),
            fact(30, Duration::from_secs(60), now),
        ];
        assert_eq!(pick_victim(&idle, now), Some(1));
    }

    #[test]
    fn an_absurd_heap_still_scores_and_orders() {
        let now = Instant::now();
        // ~3e23 — the `f64` product has no overflow path where the old
        // `u128` one needed saturation, and stays ordered at that size.
        let idle = [
            VictimFact {
                memory_bytes: u64::MAX,
                last_used: now - Duration::from_secs(1800),
            },
            VictimFact {
                memory_bytes: u64::MAX,
                last_used: now - Duration::from_secs(3600),
            },
        ];
        assert_eq!(pick_victim(&idle, now), Some(1));
    }

    #[test]
    fn equal_scores_evict_the_longest_idle() {
        let now = Instant::now();
        // Same heap, different ages → same-score tie is impossible here, so
        // force it with zero heap: every score is 0 and age must decide.
        let idle = [
            fact(0, Duration::from_secs(1), now),
            fact(0, Duration::from_secs(30), now),
            fact(0, Duration::from_secs(5), now),
        ];
        assert_eq!(pick_victim(&idle, now), Some(1));
    }

    #[test]
    fn zero_heap_degenerates_to_lru() {
        let now = Instant::now();
        // The accounting-test case: no call ever ran, all heaps are 0. The
        // pick must match the old evict_lru choice (least recently used).
        let idle = [
            fact(0, Duration::from_secs(2), now),
            fact(0, Duration::from_secs(7), now),
        ];
        assert_eq!(pick_victim(&idle, now), Some(1));
    }

    #[test]
    fn no_idle_instances_no_victim() {
        assert_eq!(pick_victim(&[], Instant::now()), None);
    }

    fn facts(
        rss_mb: u64,
        budget_mb: u64,
        was_shedding: bool,
        last_pass: Option<PassOutcome>,
        idle_count: usize,
    ) -> PressureFacts {
        PressureFacts {
            usage_bytes: rss_mb * MB,
            budget_bytes: budget_mb * MB,
            was_shedding,
            last_pass,
            idle_count,
        }
    }

    // Budget 100 MB → the mark is 100 MB, the release line 80 MB.

    #[test]
    fn below_the_mark_nothing_happens() {
        let v = watermark_action(&facts(99, 100, false, None, 20));
        assert_eq!(
            v,
            PressureVerdict {
                shedding: false,
                evict: 0
            }
        );
    }

    #[test]
    fn reaching_the_mark_starts_a_shed_pass() {
        let v = watermark_action(&facts(100, 100, false, None, 20));
        assert_eq!(
            v,
            PressureVerdict {
                shedding: true,
                evict: 2 // 20 idle / 10
            }
        );
    }

    #[test]
    fn between_release_and_mark_the_latch_holds() {
        // 90 MB is under the mark (100) but over the release line (80):
        // shedding continues only because it already started.
        let v = watermark_action(&facts(90, 100, true, None, 20));
        assert!(v.shedding);
        assert_eq!(v.evict, 2);
        let fresh = watermark_action(&facts(90, 100, false, None, 20));
        assert!(!fresh.shedding, "no crossing, no shedding — no flapping");
    }

    #[test]
    fn at_or_below_the_release_line_the_latch_opens() {
        let v = watermark_action(&facts(80, 100, true, None, 20));
        assert_eq!(
            v,
            PressureVerdict {
                shedding: false,
                evict: 0
            }
        );
    }

    #[test]
    fn shed_target_is_a_tenth_of_idle_at_least_one() {
        assert_eq!(watermark_action(&facts(100, 100, false, None, 35)).evict, 3);
        assert_eq!(watermark_action(&facts(100, 100, false, None, 5)).evict, 1);
        assert_eq!(watermark_action(&facts(100, 100, false, None, 1)).evict, 1);
    }

    #[test]
    fn nothing_idle_nothing_to_evict() {
        let v = watermark_action(&facts(100, 100, false, None, 0));
        assert!(v.shedding, "the latch holds even with nothing to shed");
        assert_eq!(v.evict, 0);
    }

    #[test]
    fn a_flat_sample_after_a_pass_stops_the_walk_but_not_the_latch() {
        // Last pass acted on 100 MB; the new sample is within 5 % of it —
        // the OS has not returned the freed pages, so keep the latch (RSS
        // genuinely is over the mark) but stop evicting.
        let last = Some(PassOutcome {
            usage_at_pass: 100 * MB,
        });
        let v = watermark_action(&facts(102, 100, true, last, 18));
        assert!(v.shedding);
        assert_eq!(v.evict, 0, "futile: RSS did not move");
    }

    #[test]
    fn a_moved_sample_rearms_the_walk() {
        let last = Some(PassOutcome {
            usage_at_pass: 100 * MB,
        });
        // Moved up well past the 5 % band: evict again.
        let up = watermark_action(&facts(110, 100, true, last, 18));
        assert_eq!(up.evict, 1);
        // Moved down but still latched (over the release line): also
        // re-arms — celld: "a sample that moves either way re-arms the
        // walk down".
        let down = watermark_action(&facts(90, 100, true, last, 18));
        assert_eq!(down.evict, 1);
    }

    #[test]
    fn zero_budget_disables_watermarks() {
        let v = watermark_action(&facts(10_000, 0, true, None, 50));
        assert_eq!(
            v,
            PressureVerdict {
                shedding: false,
                evict: 0
            }
        );
    }

    fn admit(usage_mb: u64, cap_mb: u64, line_mb: u64, budget_mb: u64) -> bool {
        admit_isolate(&AdmitFacts {
            usage_bytes: usage_mb * MB,
            run_cap_bytes: cap_mb * MB,
            hard_line_bytes: line_mb * MB,
            budget_bytes: budget_mb * MB,
        })
    }

    // Line 900 MB, budget 800 MB — the shipped 90/80 shape.

    #[test]
    fn a_capped_run_is_admitted_while_it_fits_under_the_line() {
        assert!(admit(700, 128, 900, 800));
        // Landing exactly ON the line still leaves the promised headroom.
        assert!(admit(772, 128, 900, 800));
    }

    #[test]
    fn a_capped_run_that_could_tip_the_container_is_refused() {
        assert!(!admit(773, 128, 900, 800));
        // Small runs stay admissible when big ones are not (#77 comment).
        assert!(admit(773, 64, 900, 800));
        assert!(!admit(2000, 1, 900, 800), "already over the line");
    }

    #[test]
    fn no_readable_limit_disables_the_line_for_capped_runs() {
        assert!(admit(u64::MAX / MB / 2, 128, 0, 800));
    }

    #[test]
    fn an_uncapped_run_is_refused_once_usage_reaches_the_budget() {
        assert!(admit(799, 0, 900, 800), "below the budget: admissible");
        assert!(!admit(800, 0, 900, 800), "at the budget: refused");
        assert!(
            !admit(850, 0, 900, 800),
            "above: refused even under the line"
        );
    }

    #[test]
    fn an_uncapped_run_with_watermarks_disabled_is_admitted() {
        // budget 0 = the embedder opted out of memory protection entirely.
        assert!(admit(10_000, 0, 900, 0));
    }

    fn spawn_facts(rate: f64, cpu: Option<f64>, live: usize) -> SpawnFacts {
        SpawnFacts {
            arrivals_per_sec: rate,
            cpu_ms_per_run: cpu,
            live_instances: live,
            cores: 8,
        }
    }

    #[test]
    fn compute_demand_beyond_the_instances_spawns() {
        // 100 runs/s × 20 ms CPU = 2.0 threads of demand: one instance
        // (0.8 absorbed) spawns, three (2.4) join.
        assert!(should_spawn(&spawn_facts(100.0, Some(20.0), 1)));
        assert!(!should_spawn(&spawn_facts(100.0, Some(20.0), 3)));
    }

    #[test]
    fn waiting_heavy_traffic_joins() {
        // 100 runs/s × 1 ms CPU = 0.1 threads — one instance absorbs it.
        assert!(!should_spawn(&spawn_facts(100.0, Some(1.0), 1)));
    }

    #[test]
    fn unknown_cpu_spawns_until_data_exists() {
        assert!(should_spawn(&spawn_facts(0.5, None, 3)));
    }

    #[test]
    fn the_cores_ceiling_stops_spawning_regardless_of_demand() {
        assert!(!should_spawn(&spawn_facts(10_000.0, Some(1_000.0), 8)));
        assert!(!should_spawn(&spawn_facts(1.0, None, 8)));
    }

    fn jf(in_flight: usize, util: u32) -> JoinFact {
        JoinFact {
            in_flight,
            util_permille: util,
        }
    }

    #[test]
    fn joins_pack_onto_the_fullest_unsaturated_instance() {
        // 5 runs but saturated → skipped; the 2-run instance beats the 1-run.
        let facts = [jf(5, 950), jf(2, 100), jf(1, 50)];
        assert_eq!(pick_join_target(&facts), Some(1));
    }

    #[test]
    fn all_saturated_spills_over() {
        let facts = [jf(5, 950), jf(2, 900)];
        assert_eq!(pick_join_target(&facts), None);
        // Fallback (no spawn possible): least-utilized takes it.
        assert_eq!(join_fallback(&facts), Some(1));
    }
}
