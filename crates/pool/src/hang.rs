//! Tells a stuck child from a busy one by its `StatsPush`es, without I/O.

use std::time::{Duration, Instant};

use iso4_wire::frame::TurnAge;

/// How often a child pushes; it gets this as `--tick-ms`.
pub(crate) const TICK: Duration = Duration::from_millis(250);
/// A child silent for this long is stuck.
const SILENT_AFTER: Duration = Duration::from_secs(5);
/// A turn this far over its wall cap is stuck.
const TURN_MARGIN: Duration = Duration::from_secs(2);
/// After a gap this long between two pushes the child, or this process, may
/// have been paused, and a turn's age includes the pause. A step this
/// long between two looks at the clock shows that this process was.
pub(crate) const PAUSE: Duration = Duration::from_secs(1);

/// Why a child counts as stuck.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hang {
    /// It sent no stats for 5 s.
    Silent,
    /// This turn is more than 2 s over its wall cap.
    Turn(TurnAge),
}

/// Watches one child. A healthy turn can pass its cap in one long native call,
/// or on a busy machine if only its CPU time is limited.
pub(crate) struct HangDetector {
    last_check: Instant,
    last_push: Instant,
    /// Time without a push, counted only while this process ran.
    silent: Duration,
    /// How long pushes must still come before an old turn counts.
    settle: Duration,
    /// The last push had an old turn.
    old_turn: bool,
}

impl HangDetector {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            last_check: now,
            last_push: now,
            silent: Duration::ZERO,
            // Needed for an adopted child, which may just have been paused.
            settle: TURN_MARGIN,
            old_turn: false,
        }
    }

    /// Call at least once a tick, and before every push.
    pub(crate) fn check(&mut self, now: Instant) -> Option<Hang> {
        // A longer step means this process did not run: the child may not have either.
        self.silent += now.saturating_duration_since(self.last_check).min(TICK);
        self.last_check = now;
        (self.silent >= SILENT_AFTER).then_some(Hang::Silent)
    }

    pub(crate) fn push(&mut self, now: Instant, turns: &[TurnAge]) -> Option<Hang> {
        let gap = now.saturating_duration_since(self.last_push);
        self.last_push = now;
        self.silent = Duration::ZERO;
        self.settle = self.settle.saturating_sub(gap.min(TICK));
        // Not again for a turn that stays old: gaps cannot put it off forever.
        if gap > PAUSE && !self.old_turn {
            self.settle = TURN_MARGIN;
        }
        let old = turns.iter().find(|t| {
            let cap = Duration::from_millis(t.wall_cap_ms.into());
            Duration::from_millis(t.age_ms.into()) > cap + TURN_MARGIN
        });
        self.old_turn = old.is_some();
        old.filter(|_| self.settle.is_zero())
            .map(|t| Hang::Turn(*t))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAP: Duration = Duration::from_secs(1);

    /// A child on a clock of the test's own.
    struct Child {
        detector: HangDetector,
        now: Instant,
    }

    impl Child {
        fn new() -> Self {
            let now = Instant::now();
            Self {
                detector: HangDetector::new(now),
                now,
            }
        }

        /// Time passes while this process checks as it should.
        fn quiet(&mut self, time: Duration) -> Option<Hang> {
            let end = self.now + time;
            while self.now < end {
                self.now += Duration::from_millis(50).min(end - self.now);
                if let Some(hang) = self.detector.check(self.now) {
                    return Some(hang);
                }
            }
            None
        }

        /// A push with one turn of this age.
        fn push(&mut self, age: Duration) -> Option<Hang> {
            let turn = TurnAge {
                age_ms: age.as_millis() as u32,
                wall_cap_ms: CAP.as_millis() as u32,
            };
            self.detector.push(self.now, &[turn])
        }

        /// Ticks with no turn running.
        fn idle(&mut self, time: Duration) {
            let end = self.now + time;
            while self.now < end {
                assert_eq!(self.quiet(TICK), None);
                assert_eq!(self.detector.push(self.now, &[]), None);
            }
        }
    }

    #[test]
    fn silence_counts_from_the_last_push() {
        let mut child = Child::new();
        child.idle(SILENT_AFTER * 3);
        let last = child.now;
        assert_eq!(child.quiet(SILENT_AFTER * 2), Some(Hang::Silent));
        assert_eq!(child.now - last, SILENT_AFTER);
    }

    #[test]
    fn a_turn_counts_once_it_is_over_its_cap_and_the_margin() {
        let mut child = Child::new();
        child.idle(TURN_MARGIN);
        let started = child.now;
        let hang = loop {
            assert_eq!(child.quiet(TICK), None);
            if let Some(hang) = child.push(child.now - started) {
                break hang;
            }
        };
        let age = child.now - started;
        assert!(age > CAP + TURN_MARGIN && age <= CAP + TURN_MARGIN + TICK);
        assert!(matches!(hang, Hang::Turn(t) if u128::from(t.age_ms) == age.as_millis()));
    }

    #[test]
    fn time_in_which_this_process_did_not_run_is_no_silence() {
        let mut child = Child::new();
        child.idle(TURN_MARGIN);
        child.now += Duration::from_secs(3600);
        assert_eq!(child.detector.check(child.now), None);
        assert_eq!(child.quiet(SILENT_AFTER - TICK * 2), None);
        assert_eq!(child.quiet(TICK * 2), Some(Hang::Silent));
    }

    #[test]
    fn a_turn_old_only_because_of_a_pause_is_given_time_to_end() {
        for pause in [Duration::from_secs(4), Duration::from_secs(3600)] {
            let mut child = Child::new();
            child.idle(TURN_MARGIN);
            assert_eq!(child.push(Duration::ZERO), None);
            child.now += pause;
            assert_eq!(child.detector.check(child.now), None);
            // Pushes from before the pause may be read first.
            assert_eq!(child.push(TICK), None);
            assert_eq!(child.push(pause), None);
            assert_eq!(child.quiet(TICK), None);
            assert_eq!(child.push(pause + TICK), None);
            child.idle(TURN_MARGIN);
        }
    }

    #[test]
    fn a_frozen_turn_is_caught_after_a_pause_and_despite_repeated_ones() {
        let secs = Duration::from_secs;
        // The gap between any two pushes, and how long after the first old
        // push the turn may still go.
        for (gap, within) in [(TICK, secs(2)), (secs(2), secs(16)), (secs(4), secs(32))] {
            let mut child = Child::new();
            child.idle(TURN_MARGIN);
            let started = child.now;
            // Interrupted already before the turn is old.
            assert_eq!(child.quiet(secs(2)), None);
            assert_eq!(child.push(secs(2)), None);
            let mut first_old = None;
            let caught = loop {
                assert_eq!(child.quiet(gap), None);
                let age = child.now - started;
                if age > CAP + TURN_MARGIN {
                    first_old.get_or_insert(child.now);
                }
                match child.push(age) {
                    Some(_) => break child.now,
                    None => assert!(age < secs(60), "never caught, gap {gap:?}"),
                }
            };
            assert!(caught - first_old.unwrap() <= within, "gap {gap:?}");
        }
    }
}
