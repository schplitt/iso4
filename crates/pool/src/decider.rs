//! The pod memory decider, sans IO: child stats and a pod reading in, the free
//! room, grant ceilings and shed requests out (DESIGN §17).

use std::collections::BTreeMap;

use crate::ChildId;

/// Pushes after which a request is forgotten, whether they showed the drop or not.
const SHED_FORGOTTEN_PUSHES: u8 = 4;

/// The part of a child's `StatsPush` the pool reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildStats {
    /// 0 if the child could not read it: its last known one stays.
    pub rss_bytes: u64,
    /// Bytes held by idle sandboxes the child could evict now.
    pub idle_bytes: u64,
    /// Its runs in flight. They count for no decision about memory.
    pub running: u32,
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

/// What a child is to be asked for after one reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Request {
    pub(crate) id: ChildId,
    pub(crate) target_bytes: u64,
    /// The child's RSS it was worked out from.
    rss_bytes: u64,
}

/// A request that was sent, until its drop is shown or it is forgotten.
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

/// Who is asked to free how much; to replace the rule, replace this function
/// alone. Each child: (use − line) × its RSS ÷ use, at most its idle bytes.
fn shares(children: &[(ChildId, ChildStats)], pod: PodReading) -> Vec<(ChildId, u64)> {
    let excess = pod.working_set_bytes.saturating_sub(pod.line_bytes);
    let share = |stats: ChildStats| {
        let share = u128::from(excess) * u128::from(stats.rss_bytes)
            / u128::from(pod.working_set_bytes.max(1));
        u64::try_from(share)
            .unwrap_or(u64::MAX)
            .min(stats.idle_bytes)
    };
    let shares = children.iter().map(|(id, stats)| (*id, share(*stats)));
    shares.collect()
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
        child.stats.idle_bytes = stats.idle_bytes;
        child.stats.running = stats.running;
        if stats.rss_bytes > 0 {
            child.stats.rss_bytes = stats.rss_bytes;
        }
        if let Some(shed) = &mut child.shed {
            shed.pushes = shed.pushes.saturating_add(1);
            let shown = shed.rss_at_shed.saturating_sub(child.stats.rss_bytes) >= shed.target_bytes;
            if shown || shed.pushes >= SHED_FORGOTTEN_PUSHES {
                child.shed = None;
            }
        }
    }

    pub fn remove(&mut self, id: ChildId) {
        self.children.remove(&id);
    }

    /// What this child last reported.
    pub(crate) fn rss_of(&self, id: ChildId) -> Option<u64> {
        self.children.get(&id).map(|c| c.stats.rss_bytes)
    }

    /// The sum of what the children last reported.
    pub fn rss_bytes(&self) -> u64 {
        let rss = self.children.values().map(|c| c.stats.rss_bytes);
        rss.fold(0, u64::saturating_add)
    }

    /// The sum of the runs in flight that the children last reported.
    pub(crate) fn running(&self) -> u64 {
        self.children
            .values()
            .map(|c| u64::from(c.stats.running))
            .sum()
    }

    /// Room a pending shed frees is held back: the pod may already show the drop
    /// while the child's last push does not.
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

    /// Whom to ask for memory, only while the pod is over its line. A child with a
    /// request pending is left out.
    pub(crate) fn requests(&self, pod: PodReading) -> Vec<Request> {
        if pod.working_set_bytes <= pod.line_bytes {
            return Vec::new();
        }
        let due = self.children.iter().filter(|(_, c)| c.shed.is_none());
        let due: Vec<_> = due.map(|(id, c)| (*id, c.stats)).collect();
        let request = |(id, target_bytes)| {
            let rss_bytes = self.children.get(&id)?.stats.rss_bytes;
            (target_bytes > 0).then_some(Request {
                id,
                target_bytes,
                rss_bytes,
            })
        };
        shares(&due, pod).into_iter().filter_map(request).collect()
    }

    /// Notes that this request goes out now, and returns what it asks for: less
    /// what the child has given back since, and no more than is idle by now.
    /// `None` if that is nothing. If it cannot be sent, call [`Self::not_asked`].
    pub(crate) fn ask(&mut self, request: Request) -> Option<u64> {
        let child = self.children.get_mut(&request.id)?;
        let rss_at_shed = child.stats.rss_bytes;
        let freed = request.rss_bytes.saturating_sub(rss_at_shed);
        let target = request.target_bytes.saturating_sub(freed);
        let target_bytes = target.min(child.stats.idle_bytes);
        if target_bytes == 0 {
            return None;
        }
        child.shed = Some(PendingShed {
            target_bytes,
            rss_at_shed,
            pushes: 0,
        });
        Some(target_bytes)
    }

    /// The request just noted did not go out.
    pub(crate) fn not_asked(&mut self, id: ChildId) {
        if let Some(child) = self.children.get_mut(&id) {
            child.shed = None;
        }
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
            running: 0,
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

    /// The room, then the requests of the same tick, all sent.
    fn both(d: &mut Decider, pod: PodReading) -> Both {
        let Decision { free_bytes, grants } = d.decide(pod);
        let requests = d.requests(pod);
        let ask = |request: Request| (request.id, d.ask(request).unwrap());
        Both {
            grants,
            sheds: requests.into_iter().map(ask).collect(),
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
    fn each_child_is_asked_by_its_memory_and_for_no_more_than_is_idle() {
        // RSS and idle part of the children, the pod's use, its line → the shares.
        for (children, used, line, expected) in [
            (&[(300, 300), (600, 600)][..], 1200, 900, &[75, 150][..]),
            (&[(300, 50), (600, 0)], 1200, 900, &[50, 0]),
            // The rest is not put on the others.
            (&[(500, 0), (500, 500)], 1000, 900, &[0, 50]),
            (&[(300, 300)], 900, 900, &[0]),
            (&[(300, 300)], 100, 900, &[0]),
            (&[], 1200, 900, &[]),
        ] {
            let children: Vec<_> = (0..)
                .zip(children)
                .map(|(n, (rss, idle))| {
                    let (rss_bytes, idle_bytes) = (rss * MB, idle * MB);
                    let stats = ChildStats {
                        rss_bytes,
                        idle_bytes,
                        running: 0,
                    };
                    (id(n), stats)
                })
                .collect();
            let shares: Vec<u64> = shares(&children, pod(used, line))
                .iter()
                .map(|(_, bytes)| bytes / MB)
                .collect();
            assert_eq!(shares, expected, "{children:?} {used} {line}");
        }
    }

    #[test]
    fn a_request_asks_for_less_if_less_is_there_when_it_goes_out() {
        let mut d = Decider::new();
        d.stats(id(1), stats(300));
        let request = d.requests(pod(2000, 1000))[0];
        assert_eq!(request.target_bytes, 150 * MB);
        for (rss, idle, target) in [
            (150, 150, None),
            (180, 180, Some(30)),
            (300, 300, Some(150)),
            (300, 20, Some(20)),
            (300, 0, None),
        ] {
            let stats = ChildStats {
                rss_bytes: rss * MB,
                idle_bytes: idle * MB,
                running: 0,
            };
            d.stats(id(1), stats);
            assert_eq!(d.ask(request).map(|bytes| bytes / MB), target);
            let held = 900 - d.decide(pod(100, 1000)).free_bytes / MB;
            assert_eq!(held, target.unwrap_or(0));
            d.not_asked(id(1));
            assert_eq!(d.decide(pod(100, 1000)).free_bytes, 900 * MB);
        }
        d.remove(id(1));
        assert!(d.ask(request).is_none());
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
                running: 0,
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
    fn a_shed_that_frees_nothing_is_forgotten_and_issued_again() {
        let mut d = after_shed();
        for _ in 1..SHED_FORGOTTEN_PUSHES {
            d.stats(id(1), stats(100));
        }
        assert!(
            both(&mut d, pod(2000, 1000)).sheds.is_empty(),
            "still pending"
        );
        d.stats(id(1), stats(100));
        assert_eq!(mb(&both(&mut d, pod(2000, 1000)).sheds), [(1, 50)]);
    }

    #[test]
    fn room_that_never_shows_is_free_for_all_after_four_pushes() {
        let mut d = after_shed();
        // One gives back less than asked, the other one grows.
        for pushes in 1..=4 {
            d.stats(id(1), stats(80));
            d.stats(id(2), stats(350));
            let out = both(&mut d, pod(800, 1000));
            assert!(out.sheds.is_empty());
            let grants = if pushes < 4 {
                [(1, 0), (2, 0)]
            } else {
                [(1, 280), (2, 550)]
            };
            assert_eq!(mb(&out.grants), grants, "{pushes}");
            assert_eq!(out.spawn_frozen, pushes < 4);
        }
    }

    #[test]
    fn a_reissue_is_a_new_share_of_the_newest_numbers() {
        // What it holds and has idle after a shed of 150, the pod's use → its share.
        for (rss, idle, used, share) in [
            (300, 300, 1200, 50),
            (240, 240, 1200, 40),
            (300, 20, 2000, 20),
            (300, 0, 2000, 0),
        ] {
            let mut d = Decider::new();
            d.stats(id(1), stats(300));
            assert_eq!(mb(&both(&mut d, pod(2000, 1000)).sheds), [(1, 150)]);
            let stats = ChildStats {
                rss_bytes: rss * MB,
                idle_bytes: idle * MB,
                running: 0,
            };
            for _ in 0..SHED_FORGOTTEN_PUSHES {
                d.stats(id(1), stats);
            }
            let sheds = mb(&both(&mut d, pod(used, 1000)).sheds);
            let expected: &[_] = if share > 0 { &[(1, share)] } else { &[] };
            assert_eq!(sheds, expected, "{rss} {idle} {used}");
            // Only the new share is held.
            let free = d.decide(pod(500, 1000)).free_bytes / MB;
            assert_eq!(free, 500 - share);
        }
    }

    #[test]
    fn a_reissue_after_growth_can_still_be_cleared() {
        let mut d = Decider::new();
        d.stats(id(1), stats(100));
        assert_eq!(mb(&both(&mut d, pod(2000, 1000)).sheds), [(1, 50)]);
        for _ in 0..SHED_FORGOTTEN_PUSHES {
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
            running: 0,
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
