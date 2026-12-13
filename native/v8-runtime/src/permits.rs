//! CPU permits: at most `cores` run threads execute V8 at once. A run
//! thread holds one while it computes and gives it back while it parks.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

/// Runs that may wait for a permit before new ones are refused.
pub const MAX_WAITING: usize = 1024;

/// Who is waiting: runs coming back from a wait go before new work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    New,
    Return,
}

/// A fixed pool of permits; each class is served first come, first served.
pub struct Permits {
    state: Mutex<State>,
    changed: Condvar,
    waiting: AtomicUsize,
    max_waiting: usize,
}

struct State {
    free: usize,
    new_next: u64,
    new_serving: u64,
    return_next: u64,
    return_serving: u64,
    /// New tickets whose waiter left the queue before its turn.
    new_left: BTreeSet<u64>,
}

/// One held permit; dropping it gives it back.
pub struct Permit {
    pool: Arc<Permits>,
}

/// A run counted as waiting for its first permit, from dispatch until
/// [`Waiter::enroll`] gets one; dropping it uncounts the run.
pub struct Waiter {
    pool: Arc<Permits>,
    leave: Arc<Leave>,
}

/// Makes a [`Waiter`] still in the queue leave it at once.
pub struct Leave {
    pool: Arc<Permits>,
    set: AtomicBool,
}

impl Permits {
    pub fn new(count: usize) -> Arc<Self> {
        Self::with_max_waiting(count, MAX_WAITING)
    }

    pub fn with_max_waiting(count: usize, max_waiting: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                free: count.max(1),
                new_next: 0,
                new_serving: 0,
                return_next: 0,
                return_serving: 0,
                new_left: BTreeSet::new(),
            }),
            changed: Condvar::new(),
            waiting: AtomicUsize::new(0),
            max_waiting,
        })
    }

    /// Count one more run waiting for a permit; `None` once `max_waiting` wait.
    pub fn reserve(self: &Arc<Self>) -> Option<Waiter> {
        self.waiting
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.max_waiting).then_some(n + 1)
            })
            .ok()?;
        Some(Waiter {
            pool: Arc::clone(self),
            leave: Arc::new(Leave {
                pool: Arc::clone(self),
                set: AtomicBool::new(false),
            }),
        })
    }

    pub fn acquire(self: &Arc<Self>, class: Class) -> Permit {
        self.acquire_unless(class, None)
            .expect("no leave flag, so a permit")
    }

    /// [`Self::acquire`], or `None` once `leave` is set while still queued.
    fn acquire_unless(self: &Arc<Self>, class: Class, leave: Option<&Leave>) -> Option<Permit> {
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let ticket = match class {
            Class::New => {
                s.new_next += 1;
                s.new_next - 1
            }
            Class::Return => {
                s.return_next += 1;
                s.return_next - 1
            }
        };
        loop {
            let my_turn = match class {
                Class::New => s.new_serving == ticket && s.return_next == s.return_serving,
                Class::Return => s.return_serving == ticket,
            };
            if my_turn && s.free > 0 {
                break;
            }
            if leave.is_some_and(|l| l.set.load(Ordering::Acquire)) {
                debug_assert_eq!(class, Class::New, "only first permits can be left");
                s.new_left.insert(ticket);
                s.skip_left();
                drop(s);
                self.changed.notify_all();
                return None;
            }
            s = self.changed.wait(s).unwrap_or_else(|p| p.into_inner());
        }
        s.free -= 1;
        match class {
            Class::New => {
                s.new_serving += 1;
                s.skip_left();
            }
            Class::Return => s.return_serving += 1,
        }
        if s.free > 0 {
            self.changed.notify_all();
        }
        Some(Permit {
            pool: Arc::clone(self),
        })
    }

    #[cfg(test)]
    fn free(&self) -> usize {
        self.state.lock().unwrap().free
    }

    /// Tickets handed out so far: (new, return).
    #[cfg(test)]
    fn tickets(&self) -> (u64, u64) {
        let s = self.state.lock().unwrap();
        (s.new_next, s.return_next)
    }
}

impl State {
    fn skip_left(&mut self) {
        while self.new_left.remove(&self.new_serving) {
            self.new_serving += 1;
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut s = self.pool.state.lock().unwrap_or_else(|p| p.into_inner());
        s.free += 1;
        drop(s);
        self.pool.changed.notify_all();
    }
}

impl Waiter {
    /// Take this thread's permit, as [`enroll`]; the run stops counting as waiting.
    pub fn enroll(self) -> Enrolled {
        enroll(&self.pool)
    }

    /// [`Self::enroll`], or `None` at once when [`Leave::now`] is called first.
    pub fn enroll_unless_left(self) -> Option<Enrolled> {
        let permit = self.pool.acquire_unless(Class::New, Some(&self.leave))?;
        SLOT.with(|s| *s.borrow_mut() = Slot::Held(permit));
        Some(Enrolled(PhantomData))
    }

    /// The handle that makes this waiter leave the queue.
    pub fn leave_handle(&self) -> Arc<Leave> {
        Arc::clone(&self.leave)
    }
}

impl Leave {
    /// Make the waiter leave the queue if it is still in it; no effect after.
    pub fn now(&self) {
        self.set.store(true, Ordering::Release);
        // Taking the lock orders the flag before a waiter's next check.
        drop(self.pool.state.lock().unwrap_or_else(|p| p.into_inner()));
        self.pool.changed.notify_all();
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        self.pool.waiting.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The child's pool: one permit per core.
pub fn global() -> Arc<Permits> {
    #[cfg(test)]
    if let Some(pool) = TEST_POOL.with(|p| p.borrow().clone()) {
        return pool;
    }
    static POOL: OnceLock<Arc<Permits>> = OnceLock::new();
    Arc::clone(POOL.get_or_init(|| Permits::new(crate::warm::cores())))
}

#[cfg(test)]
thread_local! {
    static TEST_POOL: RefCell<Option<Arc<Permits>>> = const { RefCell::new(None) };
}

/// Make [`global`] return `pool` on this thread (tests only).
#[cfg(test)]
pub fn set_test_pool(pool: Arc<Permits>) {
    TEST_POOL.with(|p| *p.borrow_mut() = Some(pool));
}

enum Slot {
    Idle,
    Held(Permit),
    Parked(Arc<Permits>),
}

thread_local! {
    static SLOT: RefCell<Slot> = const { RefCell::new(Slot::Idle) };
}

/// This thread's run work; dropping it gives the permit back on every path.
pub struct Enrolled(PhantomData<*const ()>);

/// Take a permit for this thread; [`park`] and [`resume`] act on it until
/// the returned guard drops.
pub fn enroll(pool: &Arc<Permits>) -> Enrolled {
    let permit = pool.acquire(Class::New);
    SLOT.with(|s| *s.borrow_mut() = Slot::Held(permit));
    Enrolled(PhantomData)
}

impl Drop for Enrolled {
    fn drop(&mut self) {
        let old = SLOT.with(|s| std::mem::replace(&mut *s.borrow_mut(), Slot::Idle));
        drop(old);
    }
}

/// Give this thread's permit back before it blocks. No-op when not enrolled.
pub fn park() {
    SLOT.with(|s| {
        let mut slot = s.borrow_mut();
        if let Slot::Held(p) = &*slot {
            let pool = Arc::clone(&p.pool);
            *slot = Slot::Parked(pool);
        }
    });
}

/// Take a permit again after [`park`]. No-op when not parked.
pub fn resume(class: Class) {
    let pool = SLOT.with(|s| match &*s.borrow() {
        Slot::Parked(pool) => Some(Arc::clone(pool)),
        _ => None,
    });
    if let Some(pool) = pool {
        let permit = pool.acquire(class);
        SLOT.with(|s| *s.borrow_mut() = Slot::Held(permit));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn cap_holds_at_count() {
        let pool = Permits::new(2);
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (pool, running, peak) =
                    (Arc::clone(&pool), Arc::clone(&running), Arc::clone(&peak));
                std::thread::spawn(move || {
                    let _p = pool.acquire(Class::New);
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(5));
                    running.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        assert_eq!(pool.free(), 2);
    }

    #[test]
    fn parked_holder_frees_its_permit() {
        let pool = Permits::new(1);
        let _enrolled = enroll(&pool);
        assert_eq!(pool.free(), 0);
        park();
        assert_eq!(pool.free(), 1);
        let other = Arc::clone(&pool);
        std::thread::spawn(move || drop(other.acquire(Class::New)))
            .join()
            .unwrap();
        resume(Class::Return);
        assert_eq!(pool.free(), 0);
    }

    /// Block until `pool` has handed out `want` tickets: (new, return).
    fn wait_for_tickets(pool: &Permits, want: (u64, u64)) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while pool.tickets() != want {
            assert!(
                std::time::Instant::now() < deadline,
                "tickets stuck at {:?}, wanted {want:?}",
                pool.tickets()
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn returning_waiters_go_before_new_ones() {
        let pool = Permits::new(1);
        let held = pool.acquire(Class::New);
        let (tx, rx) = mpsc::channel();
        let spawn_waiter = |class: Class, tag: &'static str| {
            let (pool, tx) = (Arc::clone(&pool), tx.clone());
            std::thread::spawn(move || {
                let _p = pool.acquire(class);
                tx.send(tag).unwrap();
            })
        };
        let new = spawn_waiter(Class::New, "new");
        wait_for_tickets(&pool, (2, 0));
        let ret = spawn_waiter(Class::Return, "return");
        wait_for_tickets(&pool, (2, 1));
        drop(held);
        new.join().unwrap();
        ret.join().unwrap();
        let order: Vec<_> = rx.try_iter().collect();
        assert_eq!(order, ["return", "new"]);
    }

    #[test]
    fn new_waiters_are_first_come_first_served() {
        let pool = Permits::new(1);
        let held = pool.acquire(Class::New);
        let (tx, rx) = mpsc::channel();
        let waiters: Vec<_> = (0..4u64)
            .map(|i| {
                let (waiter, tx) = (Arc::clone(&pool), tx.clone());
                let t = std::thread::spawn(move || {
                    let _p = waiter.acquire(Class::New);
                    tx.send(i).unwrap();
                });
                wait_for_tickets(&pool, (i + 2, 0));
                t
            })
            .collect();
        drop(held);
        for w in waiters {
            w.join().unwrap();
        }
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [0, 1, 2, 3]);
    }

    #[test]
    fn enrolled_guard_returns_the_permit_on_every_path() {
        let pool = Permits::new(1);
        {
            let _e = enroll(&pool);
        }
        assert_eq!(pool.free(), 1);
        {
            let _e = enroll(&pool);
            park();
        }
        assert_eq!(pool.free(), 1);
        let p = Arc::clone(&pool);
        let panicked = std::thread::spawn(move || {
            let _e = enroll(&p);
            panic!("run thread died");
        })
        .join();
        assert!(panicked.is_err());
        assert_eq!(pool.free(), 1);
    }

    #[test]
    fn waiters_are_refused_past_the_bound_until_one_leaves() {
        let pool = Permits::with_max_waiting(1, 2);
        let held = pool.acquire(Class::New);
        let first = pool.reserve().expect("first waiter fits");
        let second = pool.reserve().expect("second waiter fits");
        assert!(pool.reserve().is_none(), "a third waiter must be refused");

        // Early exit: a waiter dropped without a permit frees its place.
        drop(second);
        let second = pool.reserve().expect("room again after an early exit");
        assert!(pool.reserve().is_none());

        // Grant: a waiter stops counting once it holds its permit.
        drop(held);
        let enrolled = first.enroll();
        let third = pool.reserve().expect("room again after a grant");
        drop((enrolled, second, third));
        assert_eq!(pool.waiting.load(Ordering::SeqCst), 0);
        assert_eq!(pool.free(), 1);
    }

    #[test]
    fn a_waiter_that_leaves_frees_its_place_and_its_turn() {
        let pool = Permits::with_max_waiting(1, 3);
        let held = pool.acquire(Class::New);
        let (tx, rx) = mpsc::channel();
        let spawn_waiter = |tag: &'static str| {
            let (waiter, tx) = (pool.reserve().unwrap(), tx.clone());
            std::thread::spawn(move || {
                let _p = waiter.enroll();
                tx.send(tag).unwrap();
            })
        };
        let first = spawn_waiter("first");
        wait_for_tickets(&pool, (2, 0));
        // The middle waiter leaves: not at the head of the queue.
        let middle = pool.reserve().unwrap();
        let leave = middle.leave_handle();
        let middle = std::thread::spawn(move || middle.enroll_unless_left().is_some());
        wait_for_tickets(&pool, (3, 0));
        let last = spawn_waiter("last");
        wait_for_tickets(&pool, (4, 0));

        leave.now();
        assert!(
            !middle.join().unwrap(),
            "the waiter must leave without a permit"
        );
        assert_eq!(pool.waiting.load(Ordering::SeqCst), 2);
        drop(held);
        first.join().unwrap();
        last.join().unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), ["first", "last"]);
        assert_eq!(pool.free(), 1);
        drop(pool.acquire(Class::New));
    }

    #[test]
    fn park_and_resume_without_enroll_take_nothing() {
        let pool = Permits::new(1);
        park();
        resume(Class::Return);
        assert_eq!(pool.free(), 1);
    }
}
