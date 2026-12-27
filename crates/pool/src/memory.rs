//! What the container's memory lets the children hold, which of it they are asked
//! to give back, and who is ended if that is not enough, on one thread (DESIGN §17).

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::io;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use iso4_wire::frame::StatsPush;

use crate::container::ContainerUse;
use crate::decider::Request;
use crate::hang::{PAUSE, TICK};
use crate::log::log;
use crate::peer::Peer;
use crate::slot::LEASE;
use crate::{ChildId, ChildStats, ContainerMemory, Decider, Decision, GoneCause, PodReading};

/// How long a drop waits for a reading being made.
const STOP_WAIT: Duration = Duration::from_secs(2);
/// How often the thread looks whether the container is nearly full.
const LOOK: Duration = Duration::from_millis(10);
/// How long the end of one child is waited for before another is ended. Longer
/// than a stuck child gets to end by itself.
const GONE_WAIT: Duration = Duration::from_secs(3);

/// Shared by the reader and the threads of all keys. Never locked over I/O.
#[derive(Default)]
pub(crate) struct Memory(Mutex<State>);

#[derive(Default)]
struct State {
    decider: Decider,
    /// When the last good reading began, and what follows from it.
    last: Option<(Instant, Decision)>,
    /// The requests of that reading that nobody has sent yet.
    requests: Vec<Request>,
    /// When a child was last asked for memory, or that taken back as not sent.
    asked: Option<Instant>,
    /// The newest reading failed.
    failing: bool,
    /// The children whose process may be there.
    known: BTreeMap<ChildId, Known>,
    /// Who was last ended because the container was nearly full, until it is gone.
    ended: Option<(ChildId, Instant)>,
}

struct Known {
    /// `None` if it could not be read: then its pushes tell its memory.
    process: Option<Peer>,
    stand: Stand,
}

enum Stand {
    Ready(Ender),
    /// Since then it is looked at after a restart of the supervisor, or on its way
    /// out.
    Away(Instant),
}

/// Lets the thread of a ready child's key end it at once.
pub(crate) struct Ender {
    /// That thread ends the child once this is set.
    pub(crate) cause: Arc<OnceLock<GoneCause>>,
    /// Closed to end that thread's wait for a frame. Not held open by this.
    pub(crate) connection: Weak<UnixStream>,
}

/// A child, its memory now, and for how long it has been [`Stand::Away`].
type Seen = (ChildId, u64, Option<Duration>);

/// Who is ended, and its memory: always the child with the most. If that one is
/// away it is waited for, so nobody is; after [`GONE_WAIT`] it does not count.
fn biggest(children: &[Seen]) -> Option<(ChildId, u64)> {
    let counts = |away: Option<Duration>| away.is_none_or(|since| since < GONE_WAIT);
    let counted = children.iter().filter(|(_, _, away)| counts(*away));
    let (id, rss_bytes, away) = counted.max_by_key(|(_, rss_bytes, _)| *rss_bytes)?;
    (away.is_none() && *rss_bytes > 0).then_some((*id, *rss_bytes))
}

impl Memory {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn push(&self, id: ChildId, push: &StatsPush) {
        let stats = ChildStats {
            rss_bytes: push.rss_bytes,
            idle_bytes: push.idle_bytes,
            running: push.running,
        };
        self.state().decider.stats(id, stats);
    }

    /// The sum of the runs the children last reported.
    pub(crate) fn running(&self) -> u64 {
        self.state().decider.running()
    }

    /// This child's process is gone.
    pub(crate) fn remove(&self, id: ChildId) {
        let mut state = self.state();
        state.decider.remove(id);
        state.known.remove(&id);
        state.ended = state.ended.filter(|(ended, _)| *ended != id);
    }

    /// An earlier supervisor's child lives; nobody else is ended in its place until
    /// it had time to get [`Self::ready`]. That time runs from the first call.
    pub(crate) fn found(&self, id: ChildId, process: Peer) {
        let known = Known {
            process: Some(process),
            stand: Stand::Away(Instant::now()),
        };
        self.state().known.entry(id).or_insert(known);
    }

    /// From now on `ender` can end this child.
    pub(crate) fn ready(&self, id: ChildId, process: Option<Peer>, ender: Ender) {
        let stand = Stand::Ready(ender);
        self.state().known.insert(id, Known { process, stand });
    }

    /// This child is no longer ready, and its process may still be there.
    pub(crate) fn leaves(&self, id: ChildId) {
        if let Some(known) = self.state().known.get_mut(&id) {
            if matches!(known.stand, Stand::Ready(_)) {
                known.stand = Stand::Away(Instant::now());
            }
        }
    }

    /// What this child may hold: its own memory, once known, plus all free room,
    /// or 0 if there is none. `None` if the newest reading failed or is late.
    pub(crate) fn ceiling(&self, id: ChildId) -> Option<u64> {
        let state = self.state();
        let (at, decision) = state.last.as_ref().filter(|_| !state.failing)?;
        let own = decision.grants.iter().find(|(child, _)| *child == id);
        (at.elapsed() <= PAUSE).then_some(own.map_or(decision.free_bytes, |(_, max)| *max))
    }

    /// Asks this child, which must be ready, for memory if the last good reading
    /// says so. `send` returns whether the request with this target went out. Only
    /// on the thread that calls [`Self::push`] for the child.
    pub(crate) fn ask(&self, id: ChildId, send: impl FnOnce(u64) -> bool) {
        let mut state = self.state();
        let fresh = |(at, _): &(Instant, Decision)| at.elapsed() <= PAUSE;
        if state.failing || !state.last.as_ref().is_some_and(fresh) {
            return;
        }
        let Some(found) = state.requests.iter().position(|r| r.id == id) else {
            return;
        };
        let request = state.requests.swap_remove(found);
        let Some(target_bytes) = state.decider.ask(request) else {
            return;
        };
        state.asked = Some(Instant::now());
        drop(state);
        if !send(target_bytes) {
            let mut state = self.state();
            state.decider.not_asked(id);
            // A reading begun meanwhile still holds room back for it.
            state.asked = Some(Instant::now());
        }
    }

    /// Whether another child may start.
    pub(crate) fn has_room(&self) -> bool {
        let state = self.state();
        let last = state.last.as_ref();
        last.is_some_and(|(at, decision)| at.elapsed() <= LEASE && decision.free_bytes > 0)
    }

    /// Takes a reading; `read` gets the sum of what the children report.
    fn update(&self, read: impl FnOnce(u64) -> io::Result<PodReading>) {
        let at = Instant::now();
        // One copy for the sum and the ceilings: a push during the reading raises
        // no ceiling whose use does not count it.
        let decider = self.state().decider.clone();
        let reading = read(decider.rss_bytes());
        let mut state = self.state();
        let failed_before = std::mem::replace(&mut state.failing, reading.is_err());
        match reading {
            Ok(pod) => {
                // One during which a child was asked is left out: its copy does not
                // know that, so it would give the room away or ask for it again.
                if state.asked.is_none_or(|asked| asked < at) {
                    state.last = Some((at, decider.decide(pod)));
                    state.requests = decider.requests(pod);
                } else {
                    // Of an older reading, and this one may be under the line.
                    state.requests.clear();
                }
                if failed_before {
                    log(format_args!("the container's memory can be read again"));
                }
            }
            Err(e) if !failed_before => log(format_args!(
                "cannot read the container's memory, so no child gets room: {e}"
            )),
            Err(_) => {}
        }
    }

    /// Ends the child with the most memory if the container is nearly full.
    /// `rss_bytes` reads a process's memory now: a push may be a tick old.
    fn look(&self, container: &mut ContainerMemory, rss_bytes: impl Fn(&Peer) -> Option<u64>) {
        let ended = self.state().ended;
        if ended.is_some_and(|(_, at)| at.elapsed() < GONE_WAIT) {
            return;
        }
        // A failure ends nobody, and the next tick's reading logs it if it lasts.
        let mut nearly_full = || container.nearly_full().ok().flatten();
        if nearly_full().is_some() {
            self.end_biggest(rss_bytes, nearly_full);
        }
    }

    /// `nearly_full` reads the container once more after the children, since memory may
    /// have been freed meanwhile; `None` ends nobody.
    fn end_biggest(
        &self,
        rss_bytes: impl Fn(&Peer) -> Option<u64>,
        nearly_full: impl FnOnce() -> Option<ContainerUse>,
    ) {
        let processes: Vec<_> = {
            let state = self.state();
            let known = state.known.iter();
            known.map(|(id, k)| (*id, k.process.clone())).collect()
        };
        let read = |(id, process): (_, Option<Peer>)| (id, process.as_ref().and_then(&rss_bytes));
        let read: Vec<_> = processes.into_iter().map(read).collect();
        let seen: Vec<Seen> = {
            let state = self.state();
            let seen = |(id, read): (ChildId, Option<u64>)| {
                let away = match &state.known.get(&id)?.stand {
                    Stand::Ready(_) => None,
                    Stand::Away(since) => Some(since.elapsed()),
                };
                Some((id, read.or(state.decider.rss_of(id))?, away))
            };
            read.into_iter().filter_map(seen).collect()
        };
        let Some((id, rss_bytes)) = biggest(&seen) else {
            return;
        };
        let Some(container) = nearly_full() else {
            return;
        };
        let mut state = self.state();
        let stand = state.known.get_mut(&id).map(|known| &mut known.stand);
        // It may have begun to end, or be gone, since it was chosen.
        let Some(stand @ Stand::Ready(_)) = stand else {
            return;
        };
        let now = Instant::now();
        let Stand::Ready(ender) = std::mem::replace(stand, Stand::Away(now)) else {
            return;
        };
        state.ended = Some((id, now));
        // Under the lock: after `leaves` its thread sees whether this is set.
        let _ = ender.cause.set(GoneCause::ContainerFull {
            used_bytes: container.used_bytes,
            limit_bytes: container.limit_bytes,
            rss_bytes,
        });
        drop(state);
        if let Some(connection) = ender.connection.upgrade() {
            let _ = connection.shutdown(Shutdown::Both);
        }
    }
}

/// Reads `container`, which `open` gives if there is none yet.
fn read(
    container: &mut Option<ContainerMemory>,
    open: &mut impl FnMut() -> io::Result<ContainerMemory>,
    children_rss_bytes: u64,
) -> io::Result<PodReading> {
    let container = match container {
        Some(container) => container,
        none => none.insert(open()?),
    };
    container.read(children_rss_bytes)
}

/// The thread that reads and looks. The drop stops it and waits for it, but not for long.
pub(crate) struct Reader {
    /// Dropped to stop the thread.
    stop: Option<Sender<Infallible>>,
    thread: JoinHandle<()>,
}

impl Reader {
    /// Takes the first reading before it returns. `open` is called at each reading
    /// until it gives a reader. Fails only if there is no thread.
    pub(crate) fn start(
        memory: Arc<Memory>,
        mut open: impl FnMut() -> io::Result<ContainerMemory> + Send + 'static,
    ) -> io::Result<Self> {
        let mut container: Option<ContainerMemory> = None;
        memory.update(|children| read(&mut container, &mut open, children));
        let (stop, stopped): (_, Receiver<Infallible>) = channel();
        let thread = std::thread::Builder::new()
            .name("iso4-memory".to_string())
            .spawn(move || {
                let mut updated = Instant::now();
                while stopped.recv_timeout(LOOK) == Err(RecvTimeoutError::Timeout) {
                    if updated.elapsed() >= TICK {
                        memory.update(|children| read(&mut container, &mut open, children));
                        updated = Instant::now();
                    }
                    if let Some(container) = &mut container {
                        memory.look(container, Peer::rss_bytes);
                    }
                }
            })?;
        Ok(Self {
            stop: Some(stop),
            thread,
        })
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop.take();
        let deadline = Instant::now() + STOP_WAIT;
        while !self.thread.is_finished() {
            if Instant::now() >= deadline {
                log(format_args!("a reading of the container's memory hangs"));
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::layout::tests::TempDir;
    use std::fs::File;
    use std::os::unix::fs::FileExt as _;

    /// The cgroup files of a container, written while a pool reads them.
    pub(crate) struct Container(TempDir);

    impl Container {
        /// With room up to `line` bytes, a multiple of 9, and nothing used.
        pub(crate) fn new(line: u64) -> Self {
            let container = Self(TempDir::new("memory"));
            container.set(
                "memory.stat",
                "file_dirty 0\nfile_writeback 0\ninactive_file 0\nactive_file 0",
            );
            container.uses(0);
            container.has_room_up_to(line);
            container
        }

        /// In one write and never shorter, so that no reading sees a part.
        fn set(&self, name: &str, text: &str) {
            let mut options = File::options();
            let file = options.create(true).truncate(false).write(true);
            let file = file.open(self.0 .0.join(name)).unwrap();
            file.write_all_at(format!("{text:<60}\n").as_bytes(), 0)
                .unwrap();
        }

        pub(crate) fn has_room_up_to(&self, line: u64) {
            self.set("memory.max", &(line / 9 * 10).to_string());
        }

        pub(crate) fn uses(&self, bytes: u64) {
            self.set("memory.current", &bytes.to_string());
        }

        /// Until the next [`Self::has_room_up_to`].
        pub(crate) fn cannot_be_read(&self) {
            self.set("memory.max", "lots");
        }

        pub(crate) fn reader(
            &self,
        ) -> impl FnMut() -> io::Result<ContainerMemory> + Send + 'static {
            let root = self.0 .0.clone();
            move || Ok(ContainerMemory::at(&root, b"0::/\n", None))
        }
    }

    const ONE: ChildId = ChildId {
        incarnation: 1,
        n: 1,
    };
    const TWO: ChildId = ChildId {
        incarnation: 1,
        n: 2,
    };

    fn rss(rss_bytes: u64) -> StatsPush {
        StatsPush {
            rss_bytes,
            ..Default::default()
        }
    }

    fn pod(used: u64, line: u64) -> io::Result<PodReading> {
        Ok(PodReading {
            working_set_bytes: used,
            line_bytes: line,
        })
    }

    fn failed() -> io::Result<PodReading> {
        Err(io::Error::other("a test"))
    }

    /// As if the last good reading had been made this long ago.
    fn age(memory: &Memory, by: Duration) {
        memory.state().last.as_mut().unwrap().0 -= by;
    }

    #[test]
    fn a_ceiling_is_the_childs_own_memory_and_all_free_room() {
        let memory = Memory::default();
        assert_eq!(memory.ceiling(ONE), None);
        assert!(!memory.has_room());
        memory.update(|_| pod(400, 1000));
        // No push yet: only the free room.
        assert_eq!([ONE, TWO].map(|id| memory.ceiling(id)), [Some(600); 2]);
        memory.push(ONE, &rss(100));
        assert_eq!(
            memory.ceiling(ONE),
            Some(600),
            "not before the next reading"
        );
        memory.update(|_| pod(400, 1000));
        assert_eq!(memory.ceiling(ONE), Some(700));
        assert_eq!(memory.ceiling(TWO), Some(600));
        memory.push(TWO, &rss(300));
        memory.update(|_| pod(400, 1000));
        assert_eq!(memory.ceiling(ONE), Some(700));
        assert_eq!(memory.ceiling(TWO), Some(900));
        assert!(memory.has_room());
        memory.update(|_| pod(1000, 1000));
        assert_eq!([ONE, TWO].map(|id| memory.ceiling(id)), [Some(0); 2]);
        assert!(!memory.has_room());
    }

    #[test]
    fn a_push_during_a_reading_counts_from_the_next_one() {
        let memory = Memory::default();
        memory.push(ONE, &rss(100));
        memory.update(|children| {
            memory.push(ONE, &rss(500));
            memory.push(TWO, &rss(300));
            pod(children, 1000)
        });
        assert_eq!(memory.ceiling(ONE), Some(1000));
        assert_eq!(memory.ceiling(TWO), Some(900));
        memory.update(|children| pod(children, 1000));
        assert_eq!(memory.ceiling(ONE), Some(700));
        assert_eq!(memory.ceiling(TWO), Some(500));
    }

    #[test]
    fn a_reading_gets_the_sum_of_the_newest_pushes_of_the_children_there() {
        let memory = Memory::default();
        let sum = || {
            let mut got = None;
            memory.update(|children| {
                got = Some(children);
                pod(children, 1000)
            });
            got.unwrap()
        };
        assert_eq!(sum(), 0);
        memory.push(ONE, &rss(100));
        memory.push(TWO, &rss(50));
        assert_eq!(sum(), 150);
        memory.push(ONE, &rss(70));
        assert_eq!(sum(), 120);
        assert_eq!(memory.ceiling(ONE), Some(950));
        memory.remove(ONE);
        assert_eq!(sum(), 50);
        // Nothing of it is left: as before its first push.
        assert_eq!(memory.ceiling(ONE), Some(950));
        assert_eq!(memory.ceiling(TWO), Some(1000));
    }

    #[test]
    fn a_push_without_an_rss_leaves_the_last_known_one() {
        let memory = Memory::default();
        let push = |rss_bytes, idle_bytes| StatsPush {
            idle_bytes,
            ..rss(rss_bytes)
        };
        memory.push(ONE, &push(800, 30));
        memory.push(ONE, &push(0, 90));
        memory.push(TWO, &push(0, 90));
        memory.update(|children| pod(children, 1000));
        assert_eq!(memory.ceiling(ONE), Some(1000));
        // Never known: only the free room.
        assert_eq!(memory.ceiling(TWO), Some(200));
        let requests = memory.state().decider.requests(pod(2000, 1000).unwrap());
        let [request] = requests[..] else {
            panic!("{requests:?}");
        };
        assert_eq!((request.id, request.target_bytes), (ONE, 90));
        memory.push(ONE, &push(100, 90));
        memory.update(|children| pod(children, 1000));
        assert_eq!(memory.ceiling(TWO), Some(900));
    }

    #[test]
    fn a_push_without_an_rss_counts_toward_the_end_of_a_request() {
        let memory = Memory::default();
        memory.push(ONE, &half_idle(1000));
        memory.update(|_| pod(2000, 1000));
        // Nothing is idle any more.
        memory.push(ONE, &rss(0));
        assert_eq!(asked(&memory, ONE, true), None);
        memory.push(ONE, &half_idle(1000));
        memory.update(|_| pod(2000, 1000));
        assert_eq!(asked(&memory, ONE, true), Some(500));
        for pushes in 1..=4 {
            memory.push(ONE, &rss(0));
            memory.update(|_| pod(400, 1000));
            let free = if pushes < 4 { 100 } else { 600 };
            assert_eq!(memory.ceiling(TWO), Some(free), "{pushes}");
        }
    }

    /// A push of a child with half of its memory idle.
    fn half_idle(rss_bytes: u64) -> StatsPush {
        StatsPush {
            idle_bytes: rss_bytes / 2,
            ..rss(rss_bytes)
        }
    }

    /// What this child is asked for now, if the request can be sent.
    fn asked(memory: &Memory, id: ChildId, sent: bool) -> Option<u64> {
        let mut asked = None;
        memory.ask(id, |target| {
            asked = Some(target);
            sent
        });
        asked
    }

    #[test]
    fn a_child_is_asked_once_and_its_room_waits_for_a_push() {
        let memory = Memory::default();
        memory.push(ONE, &half_idle(1000));
        memory.update(|_| pod(1000, 1000));
        assert_eq!(asked(&memory, ONE, true), None, "not over the line");
        memory.update(|_| pod(2000, 1000));
        // No push yet, so nothing to ask for.
        assert_eq!(asked(&memory, TWO, true), None);
        assert_eq!(asked(&memory, ONE, true), Some(500));
        assert_eq!(asked(&memory, ONE, true), None);
        memory.update(|_| pod(2000, 1000));
        assert_eq!(asked(&memory, ONE, true), None);
        memory.update(|_| pod(400, 1000));
        assert_eq!(memory.ceiling(TWO), Some(100));
        memory.push(ONE, &half_idle(500));
        memory.update(|_| pod(400, 1000));
        assert_eq!(memory.ceiling(TWO), Some(600));
    }

    #[test]
    fn a_request_that_cannot_be_sent_is_none() {
        let memory = Memory::default();
        memory.push(ONE, &half_idle(1000));
        for _ in 0..2 {
            memory.update(|_| pod(2000, 1000));
            assert_eq!(asked(&memory, ONE, false), Some(500));
        }
        memory.update(|_| pod(400, 1000));
        assert_eq!(memory.ceiling(TWO), Some(600), "no room is held back");
    }

    #[test]
    fn a_reading_begun_while_a_request_could_not_be_sent_does_not_count() {
        let memory = Memory::default();
        memory.push(ONE, &half_idle(1000));
        memory.update(|_| pod(2000, 1000));
        let (begun, begins) = channel();
        let (release, released) = channel::<()>();
        let reader = &memory;
        std::thread::scope(|scope| {
            // It begins with the request noted and ends once that is taken back.
            memory.ask(ONE, |_| {
                scope.spawn(move || {
                    reader.update(|_| {
                        begun.send(()).unwrap();
                        released.recv().unwrap();
                        pod(400, 1000)
                    });
                });
                begins.recv().unwrap();
                false
            });
            release.send(()).unwrap();
        });
        assert_eq!(memory.ceiling(TWO), Some(0), "still of the reading before");
        memory.update(|_| pod(400, 1000));
        assert_eq!(memory.ceiling(TWO), Some(600), "no room is held back");
    }

    #[test]
    fn a_failed_or_late_reading_and_a_gone_child_ask_nobody() {
        let memory = Memory::default();
        memory.push(ONE, &half_idle(1000));
        memory.update(|_| pod(2000, 1000));
        memory.update(|_| failed());
        assert_eq!(asked(&memory, ONE, true), None);
        memory.update(|_| pod(2000, 1000));
        age(&memory, PAUSE);
        assert_eq!(asked(&memory, ONE, true), None);
        memory.update(|_| pod(2000, 1000));
        memory.remove(ONE);
        // Another child of the key has another id.
        memory.push(TWO, &half_idle(1000));
        assert_eq!([ONE, TWO].map(|id| asked(&memory, id, true)), [None; 2]);
        memory.update(|_| pod(2000, 1000));
        assert_eq!(asked(&memory, TWO, true), Some(500));
    }

    #[test]
    fn a_reading_during_which_a_child_was_asked_does_not_count() {
        let memory = Memory::default();
        memory.push(ONE, &half_idle(1000));
        for used in [400, 2000] {
            memory.update(|_| pod(2000, 1000));
            memory.update(|_| {
                assert_eq!(asked(&memory, ONE, true), Some(500));
                pod(used, 1000)
            });
            assert_eq!(memory.ceiling(TWO), Some(0));
            assert_eq!(asked(&memory, ONE, true), None);
            // The next one does.
            memory.update(|_| pod(400, 1000));
            assert_eq!(memory.ceiling(TWO), Some(100));
            memory.push(ONE, &half_idle(500));
            memory.push(ONE, &half_idle(1000));
        }
    }

    #[test]
    fn a_reading_during_which_a_child_was_asked_ends_the_requests_before_it() {
        let memory = Memory::default();
        memory.push(ONE, &half_idle(1000));
        memory.push(TWO, &half_idle(1000));
        memory.update(|_| pod(2000, 1000));
        memory.update(|_| {
            assert_eq!(asked(&memory, ONE, true), Some(500));
            pod(400, 1000)
        });
        assert_eq!(asked(&memory, TWO, true), None, "no longer over the line");
        assert_eq!(memory.ceiling(TWO), Some(0));
    }

    #[test]
    fn after_a_failed_reading_there_is_no_ceiling_and_soon_no_room() {
        let memory = Memory::default();
        memory.update(|_| failed());
        assert_eq!((memory.ceiling(ONE), memory.has_room()), (None, false));
        memory.update(|_| pod(400, 1000));
        memory.update(|_| failed());
        assert_eq!((memory.ceiling(ONE), memory.has_room()), (None, true));
        age(&memory, LEASE - Duration::from_secs(1));
        assert!(memory.has_room());
        age(&memory, Duration::from_secs(1));
        assert!(!memory.has_room());
        memory.update(|_| pod(400, 1000));
        assert_eq!((memory.ceiling(ONE), memory.has_room()), (Some(600), true));
        // Good, but none came after it.
        age(&memory, PAUSE);
        assert_eq!((memory.ceiling(ONE), memory.has_room()), (None, true));
    }

    impl Memory {
        /// The children nobody can end now.
        pub(crate) fn away(&self) -> Vec<ChildId> {
            let state = self.state();
            let away = state.known.iter();
            let away = away.filter(|(_, known)| matches!(known.stand, Stand::Away(_)));
            away.map(|(id, _)| *id).collect()
        }

        /// As if the process of the last child ended had given up its memory and were
        /// not reaped yet: another one with its pid holds none for it.
        #[cfg(target_os = "linux")]
        fn empty_ended(&self) {
            let mut state = self.state();
            let (id, _) = state.ended.unwrap();
            let gone = Peer::from_parts(std::process::id(), 1);
            state.known.get_mut(&id).unwrap().process = gone;
        }

        /// As if the last child had been ended this long ago.
        #[cfg(target_os = "linux")]
        fn age_end(&self, by: Duration) {
            let mut state = self.state();
            let (id, at) = state.ended.as_mut().unwrap();
            *at -= by;
            let id = *id;
            let Stand::Away(since) = &mut state.known.get_mut(&id).unwrap().stand else {
                panic!("{id} was ended and is ready");
            };
            *since -= by;
        }
    }

    const THREE: ChildId = ChildId {
        incarnation: 1,
        n: 3,
    };

    /// A ready child of the pool as its key's thread sees it.
    struct Ready {
        cause: Arc<OnceLock<GoneCause>>,
        connection: Arc<UnixStream>,
        _child: UnixStream,
    }

    impl Ready {
        /// Its process has the pid `id.n`, for the function that reads its memory.
        fn new(memory: &Memory, id: ChildId) -> Self {
            Self::with(memory, id, Peer::from_parts(id.n as u32, 1))
        }

        fn with(memory: &Memory, id: ChildId, process: Option<Peer>) -> Self {
            let (connection, child) = UnixStream::pair().unwrap();
            connection.set_nonblocking(true).unwrap();
            let ready = Self {
                cause: Arc::default(),
                connection: Arc::new(connection),
                _child: child,
            };
            let ender = Ender {
                cause: Arc::clone(&ready.cause),
                connection: Arc::downgrade(&ready.connection),
            };
            memory.ready(id, process, ender);
            ready
        }

        /// The memory it was ended with, if it was; its thread is woken then.
        fn ended(&self) -> Option<u64> {
            let read = io::Read::read(&mut &*self.connection, &mut [0]);
            let woken = matches!(read, Ok(0));
            assert_eq!(woken, self.cause.get().is_some());
            self.cause.get().map(|cause| match cause {
                GoneCause::ContainerFull {
                    used_bytes: 96,
                    limit_bytes: 100,
                    rss_bytes,
                } => *rss_bytes,
                other => panic!("{other:?}"),
            })
        }
    }

    const NEARLY_FULL: ContainerUse = ContainerUse {
        used_bytes: 96,
        limit_bytes: 100,
    };

    #[test]
    fn the_biggest_child_is_ended_or_waited_for() {
        let now = Some(Duration::ZERO);
        let short = Some(GONE_WAIT - Duration::from_millis(1));
        let long = Some(GONE_WAIT);
        // Memory of ONE, TWO and THREE, and for how long each has been away.
        for (children, expected) in [
            ([(5, None), (9, None), (7, None)], Some((TWO, 9))),
            ([(9, None), (5, None), (7, None)], Some((ONE, 9))),
            // The biggest is on its way out or not ready yet: nobody else for it.
            ([(5, None), (9, now), (7, None)], None),
            ([(5, None), (9, short), (7, None)], None),
            ([(5, None), (9, long), (7, None)], Some((THREE, 7))),
            ([(5, None), (9, long), (7, short)], None),
            // A smaller one that is away keeps nobody.
            ([(5, now), (9, None), (7, now)], Some((TWO, 9))),
            ([(5, long), (9, long), (7, long)], None),
            ([(0, None), (0, None), (0, None)], None),
        ] {
            let ids = [ONE, TWO, THREE].into_iter();
            let seen: Vec<Seen> = ids
                .zip(children)
                .map(|(id, (rss, away))| (id, rss, away))
                .collect();
            assert_eq!(biggest(&seen), expected, "{children:?}");
        }
        assert_eq!(biggest(&[]), None);
    }

    #[test]
    fn the_memory_now_decides_and_the_last_push_only_where_it_cannot_be_read() {
        let memory = Memory::default();
        // The pushes name another order than the processes.
        for (id, pushed) in [(ONE, 900), (TWO, 200), (THREE, 300)] {
            memory.push(id, &rss(pushed));
        }
        let children = [ONE, TWO, THREE].map(|id| Ready::new(&memory, id));
        let ended = || children.each_ref().map(Ready::ended);
        let read = |peer: &Peer| [Some(100), Some(400), None][peer.pid() as usize - 1];
        memory.end_biggest(read, || Some(NEARLY_FULL));
        assert_eq!(ended(), [None, Some(400), None]);
        memory.remove(TWO);
        memory.end_biggest(read, || Some(NEARLY_FULL));
        assert_eq!(ended(), [None, Some(400), Some(300)]);
        // Neither read nor pushed.
        memory.remove(THREE);
        let unknown = Ready::with(&memory, THREE, None);
        memory.end_biggest(read, || Some(NEARLY_FULL));
        assert_eq!((children[0].ended(), unknown.ended()), (Some(100), None));
    }

    #[test]
    fn a_child_found_or_leaving_is_not_ended_and_no_other_in_its_place() {
        let memory = Memory::default();
        let read = |peer: &Peer| Some(u64::from(peer.pid()));
        let small = Ready::new(&memory, ONE);
        memory.found(TWO, Peer::from_parts(2, 1).unwrap());
        memory.end_biggest(read, || Some(NEARLY_FULL));
        assert_eq!(small.ended(), None);
        let big = Ready::new(&memory, TWO);
        memory.leaves(TWO);
        memory.end_biggest(read, || Some(NEARLY_FULL));
        assert_eq!((small.ended(), big.ended()), (None, None));
        let big = Ready::new(&memory, TWO);
        memory.end_biggest(read, || Some(NEARLY_FULL));
        assert_eq!((small.ended(), big.ended()), (None, Some(2)));
    }

    #[test]
    fn a_child_found_again_is_not_waited_for_anew() {
        let memory = Memory::default();
        let found = || memory.found(TWO, Peer::from_parts(2, 1).unwrap());
        let small = Ready::new(&memory, ONE);
        found();
        let since = Instant::now() - GONE_WAIT;
        memory.state().known.get_mut(&TWO).unwrap().stand = Stand::Away(since);
        found();
        memory.end_biggest(|peer| Some(u64::from(peer.pid())), || Some(NEARLY_FULL));
        assert_eq!(small.ended(), Some(1));
    }

    #[test]
    fn what_changes_while_the_biggest_is_looked_for_counts() {
        let container = Container::new(900);
        let mut files = container.reader()().unwrap();
        let memory = Memory::default();
        let small = Ready::new(&memory, ONE);
        let big = Ready::new(&memory, TWO);
        memory.update(|children| files.read(children));
        container.uses(1000);
        // `change` happens after the first reading of the container.
        let mut look = |change: &dyn Fn()| {
            memory.look(&mut files, |peer| {
                change();
                Some(u64::from(peer.pid()))
            });
            (small.cause.get().is_some(), big.cause.get().cloned())
        };
        assert_eq!(look(&|| container.uses(949)), (false, None), "freed");
        container.uses(1000);
        let unreadable = || container.set("memory.current", "lots");
        assert_eq!(look(&unreadable), (false, None), "it cannot be read");
        container.uses(1000);
        let cause = GoneCause::ContainerFull {
            used_bytes: 960,
            limit_bytes: 1000,
            rss_bytes: 2,
        };
        assert_eq!(look(&|| container.uses(960)), (false, Some(cause)));
    }

    #[test]
    fn a_child_that_leaves_after_it_was_chosen_is_not_ended_nor_waited_for_anew() {
        let memory = Memory::default();
        let read = |peer: &Peer| Some(u64::from(peer.pid()));
        let small = Ready::new(&memory, ONE);
        let big = Ready::new(&memory, TWO);
        let since = Instant::now() - GONE_WAIT;
        memory.end_biggest(read, || {
            memory.state().known.get_mut(&TWO).unwrap().stand = Stand::Away(since);
            Some(NEARLY_FULL)
        });
        assert_eq!((small.ended(), big.ended()), (None, None));
        assert!(memory.state().ended.is_none());
        memory.end_biggest(read, || Some(NEARLY_FULL));
        assert_eq!((small.ended(), big.ended()), (Some(1), None));
    }

    /// The process of this test: the only one a test can read the memory of.
    #[cfg(target_os = "linux")]
    fn own_process() -> Option<Peer> {
        Peer::of_child(std::process::id()).unwrap()
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn one_child_is_ended_at_a_time_and_only_in_a_nearly_full_container() {
        let container = Container::new(900);
        let mut files = container.reader()().unwrap();
        let memory = Memory::default();
        let children = [ONE, TWO].map(|id| Ready::with(&memory, id, own_process()));
        // The same process, so equal: which one goes first does not matter here.
        let count = || children.iter().filter(|c| c.cause.get().is_some()).count();
        memory.update(|children| files.read(children));
        container.uses(949);
        memory.look(&mut files, Peer::rss_bytes);
        assert_eq!(count(), 0, "under the mark");
        container.uses(1000);
        for cache in [
            "inactive_file 51\nactive_file 0",
            "inactive_file 0\nactive_file 51",
        ] {
            let stat = format!("file_dirty 0\nfile_writeback 0\n{cache}");
            container.set("memory.stat", &stat);
            memory.look(&mut files, Peer::rss_bytes);
            assert_eq!(count(), 0, "only with the file cache");
        }
        for part in ["", "\ninactive_file 0"] {
            let stat = format!("file_dirty 0\nfile_writeback 0{part}");
            container.set("memory.stat", &stat);
            memory.look(&mut files, Peer::rss_bytes);
        }
        container.uses(0);
        container.set("memory.current", "lots");
        memory.look(&mut files, Peer::rss_bytes);
        assert_eq!(count(), 0, "a reading failed");
        container.uses(950);
        container.set(
            "memory.stat",
            "file_dirty 0\nfile_writeback 0\ninactive_file 0\nactive_file 0",
        );
        memory.look(&mut files, Peer::rss_bytes);
        assert_eq!(count(), 1);
        memory.empty_ended();
        for _ in 0..3 {
            memory.look(&mut files, Peer::rss_bytes);
        }
        assert_eq!(count(), 1, "the first is still there");
        memory.age_end(GONE_WAIT - Duration::from_secs(1));
        memory.look(&mut files, Peer::rss_bytes);
        assert_eq!(count(), 1, "the first is still there");
        memory.age_end(Duration::from_secs(1));
        memory.look(&mut files, Peer::rss_bytes);
        assert_eq!(count(), 2, "it was waited for");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn after_the_first_is_gone_a_new_look_decides_about_the_next() {
        let container = Container::new(900);
        let mut files = container.reader()().unwrap();
        let memory = Memory::default();
        let children = [ONE, TWO].map(|id| Ready::with(&memory, id, own_process()));
        let count = || children.iter().filter(|c| c.cause.get().is_some()).count();
        memory.update(|children| files.read(children));
        container.uses(1000);
        memory.look(&mut files, Peer::rss_bytes);
        let [first] = memory.away()[..] else {
            panic!("{:?}", memory.away());
        };
        let other = if first == ONE { TWO } else { ONE };
        // The end of another child is not the one waited for.
        memory.remove(THREE);
        memory.look(&mut files, Peer::rss_bytes);
        assert_eq!(count(), 1);
        memory.remove(first);
        container.uses(500);
        memory.look(&mut files, Peer::rss_bytes);
        assert_eq!(count(), 1, "it freed enough");
        container.uses(1000);
        memory.look(&mut files, Peer::rss_bytes);
        assert_eq!((count(), memory.away()), (2, vec![other]));
    }

    #[test]
    fn a_container_that_cannot_be_opened_is_tried_again_at_each_reading() {
        let container = Container::new(900);
        let (mut good, mut left) = (container.reader(), 2);
        let open = move || match left {
            0 => good(),
            _ => {
                left -= 1;
                Err(io::Error::other("a test"))
            }
        };
        let memory = Arc::new(Memory::default());
        let since = Instant::now();
        let _reader = Reader::start(Arc::clone(&memory), open).unwrap();
        assert_eq!(memory.ceiling(ONE), None);
        while memory.ceiling(ONE) != Some(900) {
            assert!(since.elapsed() < Duration::from_secs(30), "never read");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(since.elapsed() >= TICK * 2);
    }

    #[test]
    fn the_thread_ends_with_its_reader() {
        let container = Container::new(900);
        for wait in [Duration::ZERO, TICK / 2, TICK, TICK * 2] {
            let memory = Arc::new(Memory::default());
            let reader = Reader::start(Arc::clone(&memory), container.reader()).unwrap();
            // Taken before the start returned.
            assert_eq!(memory.ceiling(ONE), Some(900));
            assert_eq!(Arc::strong_count(&memory), 2);
            std::thread::sleep(wait);
            let since = Instant::now();
            drop(reader);
            assert!(since.elapsed() < STOP_WAIT);
            assert_eq!(Arc::strong_count(&memory), 1, "the thread is still there");
        }
    }

    #[test]
    fn a_drop_waits_for_a_reading_being_made_but_not_without_end() {
        for hangs in [false, true] {
            let (begun, begins) = channel();
            let (release, released) = channel::<()>();
            let open = move || {
                let first = begun.send(Instant::now()).is_ok() && released.try_recv().is_ok();
                if !first {
                    let _ = released.recv();
                }
                Err(io::Error::other("a test"))
            };
            // For the reading of the start.
            release.send(()).unwrap();
            let memory = Arc::new(Memory::default());
            let reader = Reader::start(Arc::clone(&memory), open).unwrap();
            for _ in 0..2 {
                begins.recv_timeout(Duration::from_secs(30)).unwrap();
            }
            let since = Instant::now();
            if hangs {
                drop(reader);
                assert!(since.elapsed() >= STOP_WAIT);
                assert!(since.elapsed() < STOP_WAIT * 5);
                assert_eq!(Arc::strong_count(&memory), 2);
                continue;
            }
            std::thread::scope(|scope| {
                scope.spawn(move || {
                    std::thread::sleep(TICK);
                    drop(release);
                });
                drop(reader);
            });
            assert!((TICK..STOP_WAIT).contains(&since.elapsed()));
            assert_eq!(Arc::strong_count(&memory), 1, "the thread is still there");
        }
    }
}
