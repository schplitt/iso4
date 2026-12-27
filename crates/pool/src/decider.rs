//! The pod memory decider, sans IO: child stats and a pod reading in, the free
//! room, grant ceilings and shed targets out (DESIGN §17).

use std::collections::BTreeMap;

use crate::ChildId;

/// Pushes without the drop after which a shed is issued afresh; its room
/// stays held until a push shows the drop.
const SHED_TIMEOUT_PUSHES: u8 = 4;

/// The part of a child's `StatsPush` the decider reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildStats {
    pub rss_bytes: u64,
    /// Bytes held by idle sandboxes the child could evict now.
    pub idle_bytes: u64,
}

/// One tick's pod facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PodReading {
    pub working_set_bytes: u64,
    /// The admission line (90% of the limit): up to it there is room, and above
    /// it children shed (the mark).
    pub line_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Decision {
    /// The room up to the line. Without any, no other child starts.
    pub free_bytes: u64,
    /// `(child, max_bytes)` for every known child: its last reported RSS plus all
    /// of the free room, or 0 if there is none.
    pub grants: Vec<(ChildId, u64)>,
}

#[derive(Clone, Debug)]
struct PendingShed {
    target_bytes: u64,
    rss_at_shed: u64,
    pushes: u8,
}

#[derive(Clone, Debug)]
struct Child {
    stats: ChildStats,
    shed: Option<PendingShed>,
}

#[derive(Clone, Debug, Default)]
pub struct Decider {
    children: BTreeMap<ChildId, Child>,
}

impl Decider {
    pub fn new() -> Self {
        Self::default()
    }

    /// A child's `StatsPush` arrived; none comes after its [`Self::remove`].
    pub fn stats(&mut self, id: ChildId, stats: ChildStats) {
        let child = self
            .children
            .entry(id)
            .or_insert(Child { stats, shed: None });
        child.stats = stats;
        if let Some(shed) = &mut child.shed {
            shed.pushes = shed.pushes.saturating_add(1);
            if shed.rss_at_shed.saturating_sub(stats.rss_bytes) >= shed.target_bytes {
                child.shed = None;
            }
        }
    }

    pub fn remove(&mut self, id: ChildId) {
        self.children.remove(&id);
    }

    /// The sum of what the children last reported.
    pub fn rss_bytes(&self) -> u64 {
        let rss = self.children.values().map(|c| c.stats.rss_bytes);
        rss.fold(0, u64::saturating_add)
    }

    /// Room a pending shed frees is held back until a push shows the drop.
    pub fn decide(&self, pod: PodReading) -> Decision {
        let held: u64 = self
            .children
            .values()
            .filter_map(|c| c.shed.as_ref())
            .fold(0, |sum, s| sum.saturating_add(s.target_bytes));
        let free_bytes = pod
            .line_bytes
            .saturating_sub(pod.working_set_bytes)
            .saturating_sub(held);
        // The RSS may have fallen since its push, and another process filled that.
        let max_bytes = |c: &Child| match free_bytes {
            0 => 0,
            free => c.stats.rss_bytes.saturating_add(free).min(pod.line_bytes),
        };
        let grants = self.children.iter().map(|(id, c)| (*id, max_bytes(c)));
        let grants = grants.collect();
        Decision { free_bytes, grants }
    }

    /// `(child, target_bytes)` to free, only while the pod is over its line: each
    /// child without a shed in flight sheds min(idle, (pod − mark) × own_rss / pod).
    /// Each one returned must be sent, since [`Self::decide`] holds its room back.
    pub fn shed(&mut self, pod: PodReading) -> Vec<(ChildId, u64)> {
        let mut sheds = Vec::new();
        let excess = pod.working_set_bytes.saturating_sub(pod.line_bytes);
        if excess > 0 {
            let due = |c: &Child| {
                c.shed
                    .as_ref()
                    .is_none_or(|s| s.pushes >= SHED_TIMEOUT_PUSHES)
            };
            for (id, c) in self.children.iter_mut().filter(|(_, c)| due(c)) {
                let share = u128::from(excess) * u128::from(c.stats.rss_bytes)
                    / u128::from(pod.working_set_bytes);
                let target = u64::try_from(share)
                    .unwrap_or(u64::MAX)
                    .min(c.stats.idle_bytes);
                // A re-issue starts from the current RSS and keeps what the
                // old shed has not yet shown freed.
                let rss = c.stats.rss_bytes;
                let unfreed = c.shed.as_ref().map_or(0, |old| {
                    old.target_bytes
                        .saturating_sub(old.rss_at_shed.saturating_sub(rss))
                });
                let target = target.max(unfreed);
                if target > 0 {
                    c.shed = Some(PendingShed {
                        target_bytes: target,
                        rss_at_shed: rss,
                        pushes: 0,
                    });
                    sheds.push((*id, target));
                }
            }
        }
        sheds
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1024 * 1024;

    fn id(n: u64) -> ChildId {
        ChildId { incarnation: 1, n }
    }

    /// All of the RSS idle.
    fn stats(rss_mb: u64) -> ChildStats {
        ChildStats {
            rss_bytes: rss_mb * MB,
            idle_bytes: rss_mb * MB,
        }
    }

    fn pod(ws_mb: u64, line_mb: u64) -> PodReading {
        PodReading {
            working_set_bytes: ws_mb * MB,
            line_bytes: line_mb * MB,
        }
    }

    fn mb(pairs: &[(ChildId, u64)]) -> Vec<(u64, u64)> {
        pairs.iter().map(|(c, b)| (c.n, b / MB)).collect()
    }

    struct Both {
        grants: Vec<(ChildId, u64)>,
        sheds: Vec<(ChildId, u64)>,
        spawn_frozen: bool,
    }

    /// The room, then the sheds of the same tick.
    fn both(d: &mut Decider, pod: PodReading) -> Both {
        let Decision { free_bytes, grants } = d.decide(pod);
        Both {
            grants,
            sheds: d.shed(pod),
            spawn_frozen: free_bytes == 0,
        }
    }

    /// Two children, rss 100 and 300, after a shed of 50 and 150 (pod 2000, mark 1000).
    fn after_shed() -> Decider {
        let mut d = Decider::new();
        d.stats(id(1), stats(100));
        d.stats(id(2), stats(300));
        let out = both(&mut d, pod(2000, 1000));
        assert_eq!(mb(&out.sheds), [(1, 50), (2, 150)]);
        d
    }

    #[test]
    fn each_child_may_hold_what_it_has_and_all_free_room() {
        // RSS of the children, the pod's use, its line → free room and grants.
        for (rss, used, line, free, grants) in [
            (&[][..], 400, 1000, 600, &[][..]),
            (&[100], 400, 1000, 600, &[700]),
            (&[100, 200], 400, 1000, 600, &[700, 800]),
            (&[0, 100, 200], 999, 1000, 1, &[1, 101, 201]),
            // Pages the children share count once in the pod.
            (&[500, 500], 600, 1000, 400, &[900, 900]),
            // The first child gave memory back since its push.
            (&[500, 50], 100, 1000, 900, &[1000, 950]),
            // At the line and above it nobody starts anything.
            (&[300, 500], 1000, 1000, 0, &[0, 0]),
            (&[300, 500], 1200, 1000, 0, &[0, 0]),
        ] {
            let mut d = Decider::new();
            for (n, rss) in rss.iter().enumerate() {
                d.stats(id(n as u64), stats(*rss));
            }
            assert_eq!(d.rss_bytes(), rss.iter().sum::<u64>() * MB);
            // Again without a push in between: nothing is held back for a shed.
            for _ in 0..2 {
                let out = d.decide(pod(used, line));
                assert_eq!(out.free_bytes, free * MB, "{rss:?} {used} {line}");
                let max: Vec<u64> = out.grants.iter().map(|(_, b)| b / MB).collect();
                assert_eq!(max, grants, "{rss:?} {used} {line}");
            }
        }
    }

    #[test]
    fn a_pending_shed_is_not_repeated() {
        let mut d = after_shed();
        let out = both(&mut d, pod(2000, 1000));
        assert!(out.sheds.is_empty(), "both still pending");
        assert_eq!(mb(&out.grants), [(1, 0), (2, 0)]);
        assert!(out.spawn_frozen);
    }

    #[test]
    fn a_shed_is_the_childs_share_of_the_pod_excess_capped_at_its_idle_bytes() {
        // 200 over at pod 1200: a 300 child's share is 50, but only 10 is idle.
        let mut d = Decider::new();
        d.stats(
            id(1),
            ChildStats {
                rss_bytes: 300 * MB,
                idle_bytes: 10 * MB,
            },
        );
        assert_eq!(mb(&both(&mut d, pod(1200, 1000)).sheds), [(1, 10)]);
        let mut d = Decider::new();
        d.stats(id(1), stats(300));
        assert_eq!(mb(&both(&mut d, pod(1200, 1000)).sheds), [(1, 50)]);
    }

    #[test]
    fn nothing_is_shed_at_or_under_the_mark() {
        let mut d = Decider::new();
        d.stats(id(1), stats(300));
        assert!(both(&mut d, pod(1000, 1000)).sheds.is_empty());
    }

    #[test]
    fn freed_room_waits_for_a_push_showing_the_drop() {
        let mut d = after_shed();
        // The pod reading drops before either child reports: held back.
        let out = both(&mut d, pod(800, 1000));
        assert_eq!(mb(&out.grants), [(1, 0), (2, 0)]);
        assert!(out.spawn_frozen);

        // Child 1 shows its drop; child 2 does not: its 150 stays held.
        d.stats(id(1), stats(50));
        d.stats(id(2), stats(300));
        let out = both(&mut d, pod(800, 1000));
        assert_eq!(mb(&out.grants), [(1, 100), (2, 350)]);

        // Child 2 shows its drop: free 200.
        d.stats(id(2), stats(150));
        let out = both(&mut d, pod(800, 1000));
        assert_eq!(mb(&out.grants), [(1, 250), (2, 350)]);
        assert!(!out.spawn_frozen);
    }

    #[test]
    fn unchanged_pushes_keep_the_room_held() {
        let mut d = after_shed();
        for _ in 0..2 {
            d.stats(id(1), stats(100));
            d.stats(id(2), stats(300));
        }
        let out = both(&mut d, pod(800, 1000));
        assert_eq!(mb(&out.grants), [(1, 0), (2, 0)], "200 still held");
    }

    #[test]
    fn a_shed_that_frees_nothing_is_issued_again_and_its_room_stays_held() {
        let mut d = after_shed();
        for _ in 1..SHED_TIMEOUT_PUSHES {
            d.stats(id(1), stats(100));
        }
        assert!(
            both(&mut d, pod(2000, 1000)).sheds.is_empty(),
            "still pending"
        );
        d.stats(id(1), stats(100));
        assert_eq!(mb(&both(&mut d, pod(2000, 1000)).sheds), [(1, 50)]);

        // Under the mark nothing is issued, and nothing is released either.
        for _ in 0..SHED_TIMEOUT_PUSHES {
            d.stats(id(1), stats(100));
            d.stats(id(2), stats(300));
        }
        let out = both(&mut d, pod(800, 1000));
        assert!(out.sheds.is_empty());
        assert_eq!(mb(&out.grants), [(1, 0), (2, 0)], "200 still held");
    }

    #[test]
    fn a_smaller_reissue_keeps_what_is_not_yet_freed() {
        let mut d = Decider::new();
        d.stats(id(1), stats(300));
        assert_eq!(mb(&both(&mut d, pod(2000, 1000)).sheds), [(1, 150)]);
        for _ in 0..SHED_TIMEOUT_PUSHES {
            d.stats(id(1), stats(300));
        }
        // The pod now asks for 50, but 150 is still unfreed.
        assert_eq!(mb(&both(&mut d, pod(1200, 1000)).sheds), [(1, 150)]);
        let out = both(&mut d, pod(900, 1000));
        assert_eq!(mb(&out.grants), [(1, 0)], "150 still held");
        assert!(out.spawn_frozen);
        d.stats(id(1), stats(250));
        assert_eq!(mb(&both(&mut d, pod(900, 1000)).grants), [(1, 0)]);
        d.stats(id(1), stats(150));
        assert_eq!(mb(&both(&mut d, pod(900, 1000)).grants), [(1, 250)]);
    }

    #[test]
    fn a_reissue_after_a_partial_drop_asks_for_the_rest() {
        let mut d = Decider::new();
        d.stats(id(1), stats(300));
        assert_eq!(mb(&both(&mut d, pod(2000, 1000)).sheds), [(1, 150)]);
        for _ in 0..SHED_TIMEOUT_PUSHES {
            d.stats(id(1), stats(240));
        }
        // 60 shown freed; the pod's share at 1200 is 40, the rest is 90.
        assert_eq!(mb(&both(&mut d, pod(1200, 1000)).sheds), [(1, 90)]);
        d.stats(id(1), stats(150));
        assert_eq!(mb(&both(&mut d, pod(900, 1000)).grants), [(1, 250)]);
    }

    #[test]
    fn a_reissue_after_growth_can_still_be_cleared() {
        let mut d = Decider::new();
        d.stats(id(1), stats(100));
        assert_eq!(mb(&both(&mut d, pod(2000, 1000)).sheds), [(1, 50)]);
        for _ in 0..SHED_TIMEOUT_PUSHES {
            d.stats(id(1), stats(300));
        }
        assert_eq!(mb(&both(&mut d, pod(2000, 1000)).sheds), [(1, 150)]);
        d.stats(id(1), stats(150));
        let out = both(&mut d, pod(900, 1000));
        assert_eq!(mb(&out.grants), [(1, 250)], "released by the drop from 300");
        assert!(!out.spawn_frozen);
    }

    #[test]
    fn a_pending_child_does_not_block_sheds_of_the_others() {
        let mut d = Decider::new();
        d.stats(id(1), stats(400));
        let _ = both(&mut d, pod(1200, 1000));
        // Child 1 hangs with its shed pending; child 2 grows the pod to 1500.
        d.stats(id(2), stats(300));
        let out = both(&mut d, pod(1500, 1000));
        assert_eq!(mb(&out.sheds), [(2, 100)]);
    }

    #[test]
    fn a_removed_child_settles_its_shed() {
        let mut d = after_shed();
        d.stats(id(1), stats(50));
        d.remove(id(2));
        let out = both(&mut d, pod(500, 1000));
        assert_eq!(mb(&out.grants), [(1, 550)]);
    }

    #[test]
    fn no_children_means_no_grants_and_spawns_allowed_while_there_is_room() {
        let mut d = Decider::new();
        let out = both(&mut d, pod(100, 1000));
        assert!(out.grants.is_empty() && out.sheds.is_empty());
        assert!(!out.spawn_frozen);
        assert!(both(&mut d, pod(1000, 1000)).spawn_frozen);
        assert!(
            both(&mut d, pod(1200, 1000)).sheds.is_empty(),
            "nothing to shed from"
        );
    }

    #[test]
    fn extreme_values_saturate_instead_of_wrapping() {
        let huge = ChildStats {
            rss_bytes: u64::MAX,
            idle_bytes: u64::MAX,
        };
        let mut d = Decider::new();
        d.stats(id(1), huge);
        d.stats(id(2), huge);
        let out = both(
            &mut d,
            PodReading {
                working_set_bytes: u64::MAX,
                line_bytes: 0,
            },
        );
        assert_eq!(out.grants, [(id(1), 0), (id(2), 0)]);
        assert_eq!(out.sheds, [(id(1), u64::MAX), (id(2), u64::MAX)]);
        assert!(out.spawn_frozen);
        let roomy = PodReading {
            working_set_bytes: 0,
            line_bytes: u64::MAX,
        };
        let mut d = Decider::new();
        d.stats(id(1), huge);
        assert_eq!(d.decide(roomy).grants, [(id(1), u64::MAX)]);
    }
}
