//! What the container's memory lets the children hold, from one reading per tick
//! on a thread of its own (DESIGN §17).

use std::convert::Infallible;
use std::io;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use iso4_wire::frame::StatsPush;

use crate::hang::{PAUSE, TICK};
use crate::log::log;
use crate::slot::LEASE;
use crate::{ChildId, ChildStats, ContainerMemory, Decider, Decision, PodReading};

/// How long a drop waits for a reading being made.
const STOP_WAIT: Duration = Duration::from_secs(2);

/// Shared by the reader and the threads of all keys. Never locked over I/O.
#[derive(Default)]
pub(crate) struct Memory(Mutex<State>);

#[derive(Default)]
struct State {
    decider: Decider,
    /// When the last good reading began, and what follows from it.
    last: Option<(Instant, Decision)>,
    /// The newest reading failed.
    failing: bool,
}

impl Memory {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn push(&self, id: ChildId, push: &StatsPush) {
        // The child could not read its RSS: what it said before still counts.
        if push.rss_bytes == 0 {
            return;
        }
        let stats = ChildStats {
            rss_bytes: push.rss_bytes,
            idle_bytes: push.idle_bytes,
        };
        self.state().decider.stats(id, stats);
    }

    /// This child's process is gone.
    pub(crate) fn remove(&self, id: ChildId) {
        self.state().decider.remove(id);
    }

    /// What this child may hold: its own memory, once known, plus all free room,
    /// or 0 if there is none. `None` if the newest reading failed or is late.
    pub(crate) fn ceiling(&self, id: ChildId) -> Option<u64> {
        let state = self.state();
        let (at, decision) = state.last.as_ref().filter(|_| !state.failing)?;
        let own = decision.grants.iter().find(|(child, _)| *child == id);
        (at.elapsed() <= PAUSE).then_some(own.map_or(decision.free_bytes, |(_, max)| *max))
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
                state.last = Some((at, decider.decide(pod)));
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
}

/// The thread that reads. The drop stops it and waits for it, but not for long.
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
        let mut read = move |children_rss_bytes| {
            let container = match &mut container {
                Some(container) => container,
                none => none.insert(open()?),
            };
            container.read(children_rss_bytes)
        };
        memory.update(&mut read);
        let (stop, stopped): (_, Receiver<Infallible>) = channel();
        let thread = std::thread::Builder::new()
            .name("iso4-memory".to_string())
            .spawn(move || {
                while stopped.recv_timeout(TICK) == Err(RecvTimeoutError::Timeout) {
                    memory.update(&mut read);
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
                "file_dirty 0\nfile_writeback 0\ninactive_file 0",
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
    fn a_push_without_an_rss_leaves_what_was_known() {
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
        let sheds = memory.state().decider.shed(pod(2000, 1000).unwrap());
        assert_eq!(sheds, [(ONE, 30)]);
        memory.push(ONE, &push(100, 90));
        memory.update(|children| pod(children, 1000));
        assert_eq!(memory.ceiling(TWO), Some(900));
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
