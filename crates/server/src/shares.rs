//! The split of the running places: the engine works out one number for the
//! whole process, and each member (one sandbox object of Node) gets its part.
//! With one member nothing here runs but a few atomics.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use iso4_core::Engine;
use iso4_types::MemberId;
use iso4_wire::frame as ipc;

use crate::outbox::Outbox;

/// How often the split is looked at while a member of several runs something.
const TICK: Duration = Duration::from_millis(100);

/// The shortest time between two looks, so the most messages a member gets.
const GAP: Duration = Duration::from_millis(10);

/// A member counts with the most it ran in this window and the one before.
const WINDOW: Duration = Duration::from_millis(500);

/// What a member took up lately, for [`split`].
#[derive(Clone, Copy, Debug)]
struct Use {
    peak: u32,
    pinned: bool,
}

/// Each member's part of `total`; 0 for a pinned one, which has its own number.
///
/// A running member gets what the others leave: they keep their peak, but no
/// more than an even part. One that ran nothing gets the even part.
fn split(total: u32, uses: &[Use]) -> Vec<u32> {
    let pinned: u32 = uses
        .iter()
        .filter(|u| u.pinned)
        .fold(0, |sum, u| sum.saturating_add(u.peak));
    let left = total.saturating_sub(pinned);
    let mut peaks: Vec<(u32, usize)> = uses
        .iter()
        .enumerate()
        .filter(|(_, u)| !u.pinned)
        .map(|(i, u)| (u.peak, i))
        .collect();
    peaks.sort_unstable();
    let sharing = u32::try_from(peaks.len()).unwrap_or(u32::MAX).max(1);
    uses.iter()
        .enumerate()
        .map(|(i, own)| {
            if own.pinned {
                return 0;
            }
            let (mut left, mut sharing) = (left, sharing);
            if own.peak > 0 {
                for (peak, _) in peaks.iter().filter(|(_, other)| *other != i) {
                    if *peak > left / sharing {
                        break;
                    }
                    left -= peak;
                    sharing -= 1;
                }
            }
            (left / sharing).max(1)
        })
        .collect()
}

/// Whether a member told `told` hears of `now`: a step of an eighth of `told`, rounded down, or more.
fn worth_telling(told: u32, now: u32) -> bool {
    told != now && told.abs_diff(now) >= told / 8
}

/// The runs of one member, on all its connections.
#[derive(Default)]
struct Load {
    /// Runs without a `Result` yet: what holds a slot in Node.
    slots: AtomicU32,
    /// Runs from their start to their end, those past their `Result` with
    /// background work or an open stream included.
    runs: AtomicU32,
    /// The most `slots` was in this window; kept only with several members.
    peak: AtomicU32,
}

/// What a member was last told, and on which connection.
#[derive(Clone, Copy)]
struct Told {
    conn: u64,
    limit: u32,
    shared: bool,
}

struct Member {
    load: Arc<Load>,
    pinned: bool,
    conns: Vec<(u64, Outbox)>,
    told: Option<Told>,
    /// Told a share at some time: its Node goes by `SlotLimit` until released.
    was_shared: bool,
    last_peak: u32,
}

impl Member {
    /// Tell it on its first connection that still takes frames.
    fn tell(&mut self, limit: u32, shared: bool) {
        for (conn, outbox) in &self.conns {
            let payload = ipc::encode_slot_limit_payload(limit, shared);
            if outbox
                .post(ipc::RustToTsMessageType::SlotLimit, payload)
                .is_ok()
            {
                self.told = Some(Told {
                    conn: *conn,
                    limit,
                    shared,
                });
                self.was_shared |= shared;
                return;
            }
        }
    }

    /// Alone again, and its Node does not know yet.
    fn needs_release(&self) -> bool {
        self.was_shared && self.told.is_none_or(|told| told.shared)
    }
}

struct Table {
    members: HashMap<MemberId, Member>,
    /// The thread is up. It ends under this lock.
    running: bool,
    window: Instant,
}

/// What the thread does after a look.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// One member at most: end.
    Stop,
    /// Nothing ran lately: wait for a nudge.
    Sleep,
    /// Look again after [`TICK`], or on a nudge.
    Tick,
}

/// The members of this child and their parts, shared by all sessions.
pub(crate) struct Shares {
    table: Mutex<Table>,
    /// Several members: a `Result` carries no number, `SlotLimit` does.
    crowded: AtomicBool,
    nudge: Sender<()>,
    nudged: Receiver<()>,
}

impl Default for Shares {
    fn default() -> Self {
        let (nudge, nudged) = crossbeam_channel::bounded(1);
        Self {
            table: Mutex::new(Table {
                members: HashMap::new(),
                running: false,
                window: Instant::now(),
            }),
            crowded: AtomicBool::new(false),
            nudge,
            nudged,
        }
    }
}

impl Shares {
    /// Count connection `conn` for `member` until the returned guard drops.
    /// `None` (a supervisor) counts its runs for itself and takes no part.
    pub(crate) fn open(
        self: &Arc<Self>,
        engine: &Arc<Engine>,
        conn: u64,
        member: Option<MemberId>,
        pinned: bool,
        outbox: &Outbox,
    ) -> Share {
        let mut load = Arc::default();
        if let Some(id) = member {
            let mut table = self.lock();
            let entry = table.members.entry(id).or_insert_with(|| Member {
                load: Arc::clone(&load),
                pinned,
                conns: Vec::new(),
                told: None,
                was_shared: false,
                last_peak: 0,
            });
            entry.conns.push((conn, outbox.clone()));
            load = Arc::clone(&entry.load);
            self.wake(&mut table, engine);
        }
        Share {
            shares: Arc::clone(self),
            engine: Arc::clone(engine),
            load,
            member,
            conn,
        }
    }

    /// The number for a `Result`; 0 (no opinion) while there are several members.
    pub(crate) fn stamp(&self, engine: &Engine) -> u32 {
        if self.crowded.load(Ordering::SeqCst) {
            0
        } else {
            engine.slot_allowance()
        }
    }

    fn lock(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Have the thread look now, if there is anything to split or to release.
    fn wake(self: &Arc<Self>, table: &mut Table, engine: &Arc<Engine>) {
        let needed =
            table.members.len() > 1 || table.members.values().any(|member| member.needs_release());
        if !table.running && needed {
            let (shares, engine) = (Arc::clone(self), Arc::clone(engine));
            let spawned = std::thread::Builder::new()
                .name("iso4-shares".to_string())
                .spawn(move || shares.keep(&engine));
            match spawned {
                Ok(_) => table.running = true,
                // Then every member goes on with the whole number.
                Err(e) => iso4_core::log!("[iso4-v8] cannot split the running places: {e}"),
            }
        }
        if table.running {
            self.nudge.try_send(()).ok();
        }
    }

    /// The thread, while there are several members.
    fn keep(&self, engine: &Engine) {
        loop {
            match self.look(engine.slot_allowance(), Instant::now()) {
                Next::Stop => return,
                Next::Sleep => {
                    std::thread::sleep(GAP);
                    self.nudged.recv().ok();
                }
                Next::Tick => {
                    std::thread::sleep(GAP);
                    self.nudged.recv_timeout(TICK).ok();
                }
            }
        }
    }

    /// Work out every part of `total` and tell the members whose part moved.
    fn look(&self, total: u32, now: Instant) -> Next {
        let mut table = self.lock();
        if table.members.len() < 2 {
            self.crowded.store(false, Ordering::SeqCst);
            for member in table.members.values_mut() {
                if member.needs_release() {
                    member.tell(total, false);
                }
            }
            table.running = false;
            return Next::Stop;
        }
        // Before the counts are read, so a run that starts now is in them or nudges.
        if !self.crowded.swap(true, Ordering::SeqCst) {
            table.window = now;
            for member in table.members.values_mut() {
                member.load.peak.store(0, Ordering::SeqCst);
                member.last_peak = 0;
            }
        }
        let turn = now.saturating_duration_since(table.window) >= WINDOW;
        if turn {
            table.window = now;
        }
        let mut members: Vec<&mut Member> = table.members.values_mut().collect();
        let mut active = false;
        let uses: Vec<Use> = members
            .iter_mut()
            .map(|member| {
                let slots = member.load.slots.load(Ordering::SeqCst);
                let peak = if turn {
                    member.load.peak.swap(slots, Ordering::SeqCst)
                } else {
                    member.load.peak.load(Ordering::SeqCst)
                }
                .max(slots);
                let counted = peak.max(member.last_peak);
                if turn {
                    member.last_peak = peak;
                }
                active |= counted > 0;
                Use {
                    peak: counted,
                    pinned: member.pinned,
                }
            })
            .collect();
        for (member, limit) in members.iter_mut().zip(split(total, &uses)) {
            let known = member
                .told
                .is_some_and(|told| told.shared && !worth_telling(told.limit, limit));
            if !member.pinned && !known {
                member.tell(limit, true);
            }
        }
        // A run that started since the counts were read has nudged.
        if active {
            Next::Tick
        } else {
            Next::Sleep
        }
    }
}

/// One connection's place in [`Shares`]; with the last one of a member its
/// part goes back to the others.
pub(crate) struct Share {
    shares: Arc<Shares>,
    engine: Arc<Engine>,
    load: Arc<Load>,
    member: Option<MemberId>,
    conn: u64,
}

impl Share {
    /// Count a run that starts now, until the guard drops.
    pub(crate) fn run_started(&self) -> RunSlot {
        self.load.runs.fetch_add(1, Ordering::SeqCst);
        let slots = self.load.slots.fetch_add(1, Ordering::SeqCst) + 1;
        if self.shares.crowded.load(Ordering::SeqCst)
            && self.load.peak.fetch_max(slots, Ordering::SeqCst) == 0
        {
            // Its first run for a while; later ones wait for the next look.
            self.shares.nudge.try_send(()).ok();
        }
        RunSlot {
            load: Arc::clone(&self.load),
            in_grace: false,
        }
    }

    /// The member's runs now, on all its connections, those in grace included.
    pub(crate) fn active_runs(&self) -> u32 {
        self.load.runs.load(Ordering::SeqCst)
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        let Some(id) = self.member else { return };
        let mut table = self.shares.lock();
        if let Some(member) = table.members.get_mut(&id) {
            member.conns.retain(|(conn, _)| *conn != self.conn);
            // It may have ended before Node read what was sent on it.
            if member.told.is_some_and(|told| told.conn == self.conn) {
                member.told = None;
            }
            if member.conns.is_empty() {
                table.members.remove(&id);
            }
        }
        self.shares.wake(&mut table, &self.engine);
    }
}

/// One run in its member's count.
pub(crate) struct RunSlot {
    load: Arc<Load>,
    in_grace: bool,
}

impl RunSlot {
    /// Its `Result` goes out, and Node's slot is free; the run goes on.
    pub(crate) fn result_out(&mut self) {
        if !self.in_grace {
            self.in_grace = true;
            self.load.slots.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl Drop for RunSlot {
    fn drop(&mut self) {
        self.result_out();
        self.load.runs.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    /// `split` for members with these peaks; `Err` is a pinned one.
    fn parts(total: u32, peaks: &[Result<u32, u32>]) -> Vec<u32> {
        let uses: Vec<Use> = peaks
            .iter()
            .map(|p| Use {
                peak: p.unwrap_or_else(|pinned| pinned),
                pinned: p.is_err(),
            })
            .collect();
        split(total, &uses)
            .into_iter()
            .zip(peaks)
            .filter(|(_, p)| p.is_ok())
            .map(|(limit, _)| limit)
            .collect()
    }

    #[test]
    fn the_split() {
        for (total, peaks, expected) in [
            // One member has it all, whatever it runs.
            (100, &[Ok(0)][..], &[100][..]),
            (100, &[Ok(1)], &[100]),
            (100, &[Ok(100)], &[100]),
            // Nobody runs: even parts.
            (100, &[Ok(0), Ok(0)], &[50, 50]),
            // One floods: it has all, the idle one its even part.
            (100, &[Ok(100), Ok(0)], &[100, 50]),
            // Two that want everything, also right after one had it all.
            (100, &[Ok(50), Ok(50)], &[50, 50]),
            (100, &[Ok(100), Ok(50)], &[50, 50]),
            (100, &[Ok(100), Ok(100)], &[50, 50]),
            // One that wants little leaves the rest.
            (100, &[Ok(100), Ok(3)], &[97, 50]),
            (100, &[Ok(100), Ok(100), Ok(10)], &[45, 45, 33]),
            (100, &[Ok(100), Ok(20), Ok(10)], &[70, 45, 40]),
            // What a pinned one runs is gone, not its number.
            (100, &[Ok(100), Err(0)], &[100]),
            (100, &[Ok(0), Err(1)], &[99]),
            (100, &[Ok(100), Err(30)], &[70]),
            (100, &[Ok(100), Ok(100), Err(30)], &[35, 35]),
            // Pinned ones at and above the total: one place each.
            (100, &[Ok(100), Ok(0), Err(100)], &[1, 1]),
            (100, &[Ok(5), Err(80), Err(80)], &[1]),
            (100, &[Err(u32::MAX), Err(u32::MAX), Ok(1)], &[1]),
            // More members than places.
            (2, &[Ok(1), Ok(1), Ok(1), Ok(0)], &[1, 1, 1, 1]),
            (0, &[Ok(1), Ok(0)], &[1, 1]),
            // Only pinned ones, and none at all.
            (100, &[Err(5), Err(5)], &[]),
            (100, &[], &[]),
        ] {
            assert_eq!(parts(total, peaks), expected, "{total} {peaks:?}");
        }
    }

    #[test]
    fn small_steps_are_not_told() {
        for (told, now, tell) in [
            (100, 100, false),
            (100, 95, false),
            (100, 111, false),
            (100, 88, true),
            (100, 112, true),
            (10, 11, true),
            (1, 2, true),
            (2, 1, true),
        ] {
            assert_eq!(worth_telling(told, now), tell, "{told} to {now}");
        }
    }

    /// Several members without the thread: each look is made by the test.
    struct Bench {
        shares: Arc<Shares>,
        engine: Arc<Engine>,
        start: Instant,
        conns: u64,
    }

    struct Peer {
        share: Share,
        outbox: Outbox,
        host: UnixStream,
    }

    impl Bench {
        fn new() -> Self {
            let shares = Arc::new(Shares::default());
            shares.lock().running = true;
            Self {
                shares,
                engine: Arc::new(iso4_core::testing::engine(0, 0)),
                start: Instant::now(),
                conns: 0,
            }
        }

        fn join(&mut self, member: u8, pinned: bool) -> Peer {
            let (host, runtime) = UnixStream::pair().unwrap();
            host.set_nonblocking(true).unwrap();
            let outbox = Outbox::spawn(&runtime).unwrap();
            self.conns += 1;
            let id = Some(MemberId([member; 16]));
            let share = self
                .shares
                .open(&self.engine, self.conns, id, pinned, &outbox);
            Peer {
                share,
                outbox,
                host,
            }
        }

        fn look(&self, total: u32, ms: u64) -> Next {
            self.shares
                .look(total, self.start + Duration::from_millis(ms))
        }
    }

    impl Peer {
        fn start(&self, runs: usize) -> Vec<RunSlot> {
            (0..runs).map(|_| self.share.run_started()).collect()
        }

        /// The one frame sent since the last call, if any.
        fn told(&mut self) -> Option<(u32, bool)> {
            self.outbox.flush();
            let frame = match ipc::read_rust_to_ts_frame(&mut self.host) {
                Ok(frame) => frame,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return None,
                Err(e) => panic!("{e}"),
            };
            assert_eq!(frame.message_type, ipc::RustToTsMessageType::SlotLimit);
            assert_eq!(frame.payload.len(), 5);
            let limit = u32::from_be_bytes(*frame.payload.first_chunk().unwrap());
            Some((limit, frame.payload[4] == 1))
        }
    }

    #[test]
    fn a_member_keeps_its_peak_for_a_window_and_then_gives_it_back() {
        let mut bench = Bench::new();
        let (mut a, mut b) = (bench.join(1, false), bench.join(2, false));
        let _a_runs = a.start(100);
        assert_eq!(bench.look(100, 0), Next::Tick);
        assert_eq!((a.told(), b.told()), (Some((100, true)), Some((50, true))));

        // Many short runs of the other: one message, for the most at once.
        for _ in 0..1000 {
            drop(b.start(20));
        }
        assert_eq!(bench.look(100, 100), Next::Tick);
        assert_eq!((a.told(), b.told()), (Some((80, true)), None));
        for ms in [200, 300, 400, 500, 900] {
            assert_eq!(bench.look(100, ms), Next::Tick);
            assert_eq!((a.told(), b.told()), (None, None), "after {ms} ms");
        }
        bench.look(100, 1000);
        bench.look(100, 1500);
        assert_eq!((a.told(), b.told()), (Some((100, true)), None));
    }

    #[test]
    fn nothing_running_needs_no_more_looks() {
        let mut bench = Bench::new();
        let (a, _b) = (bench.join(1, false), bench.join(2, false));
        assert_eq!(bench.look(100, 0), Next::Sleep);
        bench.shares.nudged.try_recv().unwrap();
        let runs = a.start(3);
        assert!(bench.shares.nudged.try_recv().is_ok(), "the first run");
        drop(a.start(3));
        assert!(bench.shares.nudged.try_recv().is_err(), "not every run");
        drop(runs);
        assert_eq!(bench.look(100, 100), Next::Tick);
        for ms in [600, 1200, 1800] {
            bench.look(100, ms);
        }
        assert_eq!(bench.look(100, 1900), Next::Sleep);
    }

    #[test]
    fn a_member_is_told_again_when_the_connection_it_was_told_on_ends() {
        let mut bench = Bench::new();
        let (mut a, b) = (bench.join(1, false), bench.join(2, false));
        let mut second = bench.join(1, false);
        bench.look(100, 0);
        assert_eq!((a.told(), second.told()), (Some((50, true)), None));
        drop(a.share);
        bench.look(100, 100);
        assert_eq!(second.told(), Some((50, true)));

        // Alone again: told once, and again when that may have been lost.
        let mut third = bench.join(1, false);
        drop(b.share);
        assert_eq!(bench.look(100, 200), Next::Stop);
        assert_eq!((second.told(), third.told()), (Some((100, false)), None));
        bench.look(100, 300);
        assert_eq!((second.told(), third.told()), (None, None));
        // So that no real thread starts, which would look as well.
        bench.shares.lock().running = true;
        drop(second.share);
        bench.look(100, 400);
        assert_eq!(third.told(), Some((100, false)));
    }

    #[test]
    fn a_member_that_does_not_read_holds_up_nobody() {
        let mut bench = Bench::new();
        let (a, mut b) = (bench.join(1, false), bench.join(2, false));
        for _ in 0..20 {
            let full = vec![0; 1024 * 1024];
            a.outbox.post(ipc::RustToTsMessageType::Log, full).unwrap();
        }
        bench.look(100, 0);
        assert_eq!(b.told(), Some((50, true)));
        // Waiting for room in its queue would have ended the connection.
        a.outbox
            .post(ipc::RustToTsMessageType::Log, Vec::new())
            .unwrap();
    }

    #[test]
    fn a_run_on_its_way_into_grace_is_counted_once() {
        let mut bench = Bench::new();
        let a = bench.join(1, false);
        let over = AtomicBool::new(false);
        let most = std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..200_000 {
                    a.share.run_started().result_out();
                }
                over.store(true, Ordering::SeqCst);
            });
            let mut most = 0;
            while !over.load(Ordering::SeqCst) {
                most = most.max(a.share.active_runs());
            }
            most
        });
        assert!(most <= 1, "{most} for one run at a time");
    }

    #[test]
    fn a_run_in_grace_holds_no_slot_but_is_active() {
        let mut bench = Bench::new();
        let a = bench.join(1, false);
        let mut runs = a.start(2);
        runs[0].result_out();
        assert_eq!(a.share.load.slots.load(Ordering::SeqCst), 1);
        assert_eq!(a.share.active_runs(), 2);
        drop(runs);
        assert_eq!(a.share.active_runs(), 0);
        assert_eq!(a.share.load.slots.load(Ordering::SeqCst), 0);
    }
}
