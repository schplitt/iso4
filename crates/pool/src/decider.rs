//! The pod memory decider, sans IO: child stats and a pod reading in, grant
//! ceilings, shed targets and the spawn freeze out (DESIGN §17).

use std::collections::{BTreeMap, BTreeSet};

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
    /// The largest per-isolate memory cap the child holds or runs.
    pub max_cap_bytes: u64,
}

/// One tick's pod facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PodReading {
    pub working_set_bytes: u64,
    /// The admission line (90% of limit − reserve): grants are drawn under
    /// it, and above it children shed (the mark).
    pub line_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Decision {
    /// `(child, max_bytes)` for every known child; never below its last reported RSS.
    pub grants: Vec<(ChildId, u64)>,
    /// `(child, target_bytes)` to free, only while the pod is over its line.
    pub sheds: Vec<(ChildId, u64)>,
    /// No room for another child.
    pub spawn_frozen: bool,
}

#[derive(Debug)]
struct PendingShed {
    target_bytes: u64,
    rss_at_shed: u64,
    pushes: u8,
}

#[derive(Debug)]
struct Child {
    stats: ChildStats,
    shed: Option<PendingShed>,
}

#[derive(Debug, Default)]
pub struct Decider {
    children: BTreeMap<ChildId, Child>,
    removed: BTreeSet<ChildId>,
}

impl Decider {
    pub fn new() -> Self {
        Self::default()
    }

    /// A child's `StatsPush` arrived. Ignored for a removed child.
    pub fn stats(&mut self, id: ChildId, stats: ChildStats) {
        if self.removed.contains(&id) {
            return;
        }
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
        self.removed.insert(id);
    }

    /// Room a pending shed frees is held back until a push shows the drop.
    pub fn decide(&mut self, pod: PodReading) -> Decision {
        let held: u64 = self
            .children
            .values()
            .filter_map(|c| c.shed.as_ref())
            .fold(0, |sum, s| sum.saturating_add(s.target_bytes));
        let margin = self
            .children
            .values()
            .map(|c| c.stats.max_cap_bytes)
            .max()
            .unwrap_or(0);
        // Each child checks its grant against its own RSS, so growth stays
        // within `free` even when shared pages make Σ RSS exceed the pod reading.
        let free = pod
            .line_bytes
            .saturating_sub(pod.working_set_bytes)
            .saturating_sub(margin)
            .saturating_sub(held);
        let share = free / (self.children.len().max(1) as u64);
        let grants = self
            .children
            .iter()
            .map(|(id, c)| (*id, c.stats.rss_bytes.saturating_add(share)))
            .collect();

        // Each child without a shed in flight sheds min(idle, (pod − mark) × own_rss / pod).
        let mut sheds = Vec::new();
        let over = pod.working_set_bytes.saturating_sub(pod.line_bytes);
        let excess = over;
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

        Decision {
            grants,
            sheds,
            spawn_frozen: free == 0,
        }
    }
}

pub fn is_full(used: u64, limit: u64) -> bool {
    used >= limit
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn is_full_at_the_limit() { // trial
        assert!(is_full(5, 5)); // trial
        assert!(!is_full(4, 5)); // trial
    } // trial

    const MB: u64 = 1024 * 1024;

    fn id(n: u64) -> ChildId {
        ChildId { incarnation: 1, n }
    }

    /// All of the RSS idle.
    fn stats(rss_mb: u64, cap_mb: u64) -> ChildStats {
        ChildStats {
            rss_bytes: rss_mb * MB,
            idle_bytes: rss_mb * MB,
            max_cap_bytes: cap_mb * MB,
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

    /// Two children, rss 100 and 300, after a shed of 50 and 150 (pod 2000, mark 1000).
    fn after_shed() -> Decider {
        let mut d = Decider::new();
        d.stats(id(1), stats(100, 0));
        d.stats(id(2), stats(300, 0));
        let out = d.decide(pod(2000, 1000));
        assert_eq!(mb(&out.sheds), [(1, 50), (2, 150)]);
        d
    }

    #[test]
    fn free_room_less_the_largest_cap_is_split_evenly() {
        // line 1000, pod 400, largest cap 128 → free 472, 236 each.
        let mut d = Decider::new();
        d.stats(id(1), stats(100, 128));
        d.stats(id(2), stats(200, 64));
        let out = d.decide(pod(400, 1000));
        assert_eq!(mb(&out.grants), [(1, 336), (2, 436)]);
        assert!(out.sheds.is_empty());
        assert!(!out.spawn_frozen);
    }

    #[test]
    fn a_full_pod_grants_each_child_its_rss_and_freezes_spawns() {
        // free = 1000 − 900 − 128 saturates at 0.
        let mut d = Decider::new();
        d.stats(id(1), stats(300, 128));
        d.stats(id(2), stats(500, 32));
        let out = d.decide(pod(900, 1000));
        assert_eq!(mb(&out.grants), [(1, 300), (2, 500)]);
        assert!(out.sheds.is_empty(), "under the line: no shed");
        assert!(out.spawn_frozen);
    }

    #[test]
    fn shared_pages_counted_per_child_do_not_freeze_a_pod_with_room() {
        // Pod reads 600, children report 500 each (shared pages), margin 100:
        // free 300, so each may grow 150 of its own RSS.
        let mut d = Decider::new();
        d.stats(id(1), stats(500, 100));
        d.stats(id(2), stats(500, 0));
        let out = d.decide(pod(600, 1000));
        assert_eq!(mb(&out.grants), [(1, 650), (2, 650)]);
        assert!(!out.spawn_frozen);
    }

    #[test]
    fn a_pending_shed_is_not_repeated() {
        let mut d = after_shed();
        let out = d.decide(pod(2000, 1000));
        assert!(out.sheds.is_empty(), "both still pending");
        assert_eq!(mb(&out.grants), [(1, 100), (2, 300)]);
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
                max_cap_bytes: 0,
            },
        );
        assert_eq!(mb(&d.decide(pod(1200, 1000)).sheds), [(1, 10)]);
        let mut d = Decider::new();
        d.stats(id(1), stats(300, 0));
        assert_eq!(mb(&d.decide(pod(1200, 1000)).sheds), [(1, 50)]);
    }

    #[test]
    fn nothing_is_shed_at_or_under_the_mark() {
        let mut d = Decider::new();
        d.stats(id(1), stats(300, 0));
        assert!(d.decide(pod(1000, 1000)).sheds.is_empty());
    }

    #[test]
    fn freed_room_waits_for_a_push_showing_the_drop() {
        let mut d = after_shed();
        // The pod reading drops before either child reports: held back.
        let out = d.decide(pod(800, 1000));
        assert_eq!(mb(&out.grants), [(1, 100), (2, 300)]);
        assert!(out.spawn_frozen);

        // Child 1 shows its drop; child 2 does not: its 150 stays held.
        d.stats(id(1), stats(50, 0));
        d.stats(id(2), stats(300, 0));
        let out = d.decide(pod(800, 1000));
        assert_eq!(mb(&out.grants), [(1, 75), (2, 325)]);

        // Child 2 shows its drop: free 200, 100 each.
        d.stats(id(2), stats(150, 0));
        let out = d.decide(pod(800, 1000));
        assert_eq!(mb(&out.grants), [(1, 150), (2, 250)]);
        assert!(!out.spawn_frozen);
    }

    #[test]
    fn unchanged_pushes_keep_the_room_held() {
        let mut d = after_shed();
        for _ in 0..2 {
            d.stats(id(1), stats(100, 0));
            d.stats(id(2), stats(300, 0));
        }
        let out = d.decide(pod(800, 1000));
        assert_eq!(mb(&out.grants), [(1, 100), (2, 300)], "200 still held");
    }

    #[test]
    fn a_shed_that_frees_nothing_is_issued_again_and_its_room_stays_held() {
        let mut d = after_shed();
        for _ in 1..SHED_TIMEOUT_PUSHES {
            d.stats(id(1), stats(100, 0));
        }
        assert!(d.decide(pod(2000, 1000)).sheds.is_empty(), "still pending");
        d.stats(id(1), stats(100, 0));
        assert_eq!(mb(&d.decide(pod(2000, 1000)).sheds), [(1, 50)]);

        // Under the mark nothing is issued, and nothing is released either.
        for _ in 0..SHED_TIMEOUT_PUSHES {
            d.stats(id(1), stats(100, 0));
            d.stats(id(2), stats(300, 0));
        }
        let out = d.decide(pod(800, 1000));
        assert!(out.sheds.is_empty());
        assert_eq!(mb(&out.grants), [(1, 100), (2, 300)], "200 still held");
    }

    #[test]
    fn a_smaller_reissue_keeps_what_is_not_yet_freed() {
        let mut d = Decider::new();
        d.stats(id(1), stats(300, 0));
        assert_eq!(mb(&d.decide(pod(2000, 1000)).sheds), [(1, 150)]);
        for _ in 0..SHED_TIMEOUT_PUSHES {
            d.stats(id(1), stats(300, 0));
        }
        // The pod now asks for 50, but 150 is still unfreed.
        assert_eq!(mb(&d.decide(pod(1200, 1000)).sheds), [(1, 150)]);
        let out = d.decide(pod(900, 1000));
        assert_eq!(mb(&out.grants), [(1, 300)], "150 still held");
        assert!(out.spawn_frozen);
        d.stats(id(1), stats(250, 0));
        assert_eq!(mb(&d.decide(pod(900, 1000)).grants), [(1, 250)]);
        d.stats(id(1), stats(150, 0));
        assert_eq!(mb(&d.decide(pod(900, 1000)).grants), [(1, 250)]);
    }

    #[test]
    fn a_reissue_after_a_partial_drop_asks_for_the_rest() {
        let mut d = Decider::new();
        d.stats(id(1), stats(300, 0));
        assert_eq!(mb(&d.decide(pod(2000, 1000)).sheds), [(1, 150)]);
        for _ in 0..SHED_TIMEOUT_PUSHES {
            d.stats(id(1), stats(240, 0));
        }
        // 60 shown freed; the pod's share at 1200 is 40, the rest is 90.
        assert_eq!(mb(&d.decide(pod(1200, 1000)).sheds), [(1, 90)]);
        d.stats(id(1), stats(150, 0));
        assert_eq!(mb(&d.decide(pod(900, 1000)).grants), [(1, 250)]);
    }

    #[test]
    fn a_reissue_after_growth_can_still_be_cleared() {
        let mut d = Decider::new();
        d.stats(id(1), stats(100, 0));
        assert_eq!(mb(&d.decide(pod(2000, 1000)).sheds), [(1, 50)]);
        for _ in 0..SHED_TIMEOUT_PUSHES {
            d.stats(id(1), stats(300, 0));
        }
        assert_eq!(mb(&d.decide(pod(2000, 1000)).sheds), [(1, 150)]);
        d.stats(id(1), stats(150, 0));
        let out = d.decide(pod(900, 1000));
        assert_eq!(mb(&out.grants), [(1, 250)], "released by the drop from 300");
        assert!(!out.spawn_frozen);
    }

    #[test]
    fn a_pending_child_does_not_block_sheds_of_the_others() {
        let mut d = Decider::new();
        d.stats(id(1), stats(400, 0));
        let _ = d.decide(pod(1200, 1000));
        // Child 1 hangs with its shed pending; child 2 grows the pod to 1500.
        d.stats(id(2), stats(300, 0));
        let out = d.decide(pod(1500, 1000));
        assert_eq!(mb(&out.sheds), [(2, 100)]);
    }

    #[test]
    fn a_removed_child_settles_its_shed_and_stays_gone() {
        let mut d = after_shed();
        d.stats(id(1), stats(50, 0));
        d.remove(id(2));
        d.stats(id(2), stats(300, 0));
        let out = d.decide(pod(500, 1000));
        assert_eq!(mb(&out.grants), [(1, 550)]);
    }

    #[test]
    fn no_children_means_no_grants_and_spawns_allowed_while_there_is_room() {
        let mut d = Decider::new();
        let out = d.decide(pod(100, 1000));
        assert!(out.grants.is_empty() && out.sheds.is_empty());
        assert!(!out.spawn_frozen);
        assert!(d.decide(pod(1000, 1000)).spawn_frozen);
        assert!(
            d.decide(pod(1200, 1000)).sheds.is_empty(),
            "nothing to shed from"
        );
    }

    #[test]
    fn extreme_values_saturate_instead_of_wrapping() {
        let huge = ChildStats {
            rss_bytes: u64::MAX,
            idle_bytes: u64::MAX,
            max_cap_bytes: u64::MAX,
        };
        let mut d = Decider::new();
        d.stats(id(1), huge);
        d.stats(id(2), huge);
        let out = d.decide(PodReading {
            working_set_bytes: u64::MAX,
            line_bytes: 0,
        });
        assert_eq!(out.grants, [(id(1), u64::MAX), (id(2), u64::MAX)]);
        assert_eq!(out.sheds, [(id(1), u64::MAX), (id(2), u64::MAX)]);
        assert!(out.spawn_frozen);
    }
}
