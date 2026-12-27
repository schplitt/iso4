//! A last save that is damaged on disk, and one that a crash cut off. Every
//! change on disk is recorded; for each moment the test builds the files as they
//! could be then, with every subset of the last save's pages in the file (of a
//! save of more than four pages, the ones from the fourth on count as one).
#![cfg(feature = "faults")]
#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use iso4_storage::faults::{set_hook, use_small_sizes, Answer, Op};
use iso4_storage::{Error, Page, Save, Session, Storage, StoreId, WorkerId, PAGE_SIZE};

const BLOCK: usize = PAGE_SIZE;

/// The size of the database after each save, and the pages of the save. With
/// the small sizes the log starts over after a few of them, and the large one
/// arrives in pieces.
const SAVES: [(u32, &[u32]); 12] = [
    (4, &[1, 2, 3, 4]),
    (4, &[1, 2]),
    (4, &[2, 3, 4]),
    (6, &[1, 5, 6]),
    (3, &[1, 3]),
    // Grows again, and page 4 was never written since.
    (5, &[2, 5]),
    (5, &[1, 3, 5]),
    (5, &[1, 2, 4]),
    (
        20,
        &[1, 3, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20],
    ),
    (20, &[1, 2, 20]),
    (4, &[1, 4]),
    (4, &[2, 3]),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Name {
    Pages,
    Log,
}

enum Event {
    Write(Name, usize, Vec<u8>),
    SetLen(Name, usize),
    Flush(Name),
    /// The save before was answered.
    Confirmed,
}

struct Store {
    root: PathBuf,
    worker: WorkerId,
    store: StoreId,
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Store {
    fn new(name: &str) -> Self {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("damage-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let storage = Storage::open(&root).unwrap();
        let worker = storage.create_worker().unwrap();
        let store = storage.create_store(worker).unwrap();
        storage.claim(worker, store).unwrap();
        Self {
            root,
            worker,
            store,
        }
    }

    fn file(&self, name: Name) -> PathBuf {
        let name = match name {
            Name::Pages => "pages",
            Name::Log => "log",
        };
        self.root
            .join(format!("data/{}/{}/{name}", self.worker, self.store))
    }

    fn open(&self) -> Result<Session, Error> {
        let storage = Storage::open(&self.root).unwrap();
        storage.open_store(self.worker, self.store, 1)
    }

    /// Opens the store on these files and says which save it is at, after
    /// checking that all of it and nothing else is there.
    fn state(&self, pages: &[u8], log: &[u8]) -> Result<usize, Error> {
        self.put(pages, log);
        self.look()
    }

    fn put(&self, pages: &[u8], log: &[u8]) {
        for (name, bytes) in [(Name::Pages, pages), (Name::Log, log)] {
            // Not emptied first: some file systems then flush it when it closes.
            let mut file = fs::File::options()
                .write(true)
                .open(self.file(name))
                .unwrap();
            file.write_all(bytes).unwrap();
            file.set_len(bytes.len() as u64).unwrap();
        }
    }

    fn look(&self) -> Result<usize, Error> {
        let session = self.open()?;
        let last = session.last() as usize;
        assert_eq!(contents(&session), expected(last), "a mix at save {last}");
        Ok(last)
    }
}

/// What the database holds after the first `last` saves: the fill of each page.
fn expected(last: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, (size, pages)) in SAVES[..last].iter().enumerate() {
        out.resize(*size as usize, 0);
        for no in *pages {
            out[*no as usize - 1] = i as u8 + 1;
        }
    }
    out
}

fn contents(session: &Session) -> Vec<u8> {
    (1..=session.size())
        .map(|no| {
            let mut page: Page = [0; PAGE_SIZE];
            session.read(no, &mut page).unwrap();
            assert!(page.iter().all(|b| *b == page[0]));
            page[0]
        })
        .collect()
}

fn save(session: &mut Session, i: usize) {
    let (size, pages) = SAVES[i];
    let page = [i as u8 + 1; PAGE_SIZE];
    session
        .save(&Save {
            store: session.store(),
            owner: 1,
            last: i as u64,
            size,
            pages: pages.iter().map(|no| (*no, &page)).collect(),
        })
        .unwrap();
}

/// The files at a moment: what is flushed, and the changes after it.
struct Disk {
    /// `pages` as of its last flush.
    flushed: Vec<u8>,
    /// The changes of `pages` since then.
    pending: Vec<Event>,
    /// All of `log`, and as of its last flush.
    log: Vec<u8>,
    log_flushed: Vec<u8>,
}

fn apply(event: &Event, to: &mut Vec<u8>) {
    match event {
        Event::Write(_, at, data) => {
            to.resize(to.len().max(at + data.len()), 0);
            to[*at..at + data.len()].copy_from_slice(data);
        }
        Event::SetLen(_, len) => to.resize(*len, 0),
        Event::Flush(_) | Event::Confirmed => {}
    }
}

/// A moment in a store's life, and everything a test needs to check it.
struct Moment<'a> {
    store: &'a Store,
    disk: &'a Disk,
    /// The change that comes next.
    next: &'a Event,
    /// How many saves were answered.
    confirmed: usize,
    /// Where the newest record of a save lies in the log, and its length.
    newest: (usize, usize),
}

/// Runs all saves on a new store, opening it again before those in `reopen` and
/// at the end. Then calls `check` for the moment before each change on disk.
fn walk(name: &str, reopen: &[usize], mut check: impl FnMut(&Moment<'_>)) {
    use_small_sizes();
    let store = Store::new(name);
    let mut disk = Disk::of(&store);
    let events = record();
    let mut session = store.open().unwrap();
    for i in 0..SAVES.len() {
        if reopen.contains(&i) {
            drop(session);
            session = store.open().unwrap();
        }
        save(&mut session, i);
        assert_eq!(contents(&session), expected(i + 1));
        events.lock().unwrap().push(Event::Confirmed);
    }
    drop(session);
    drop(store.open().unwrap());
    // From here on nothing is recorded. A real flush would only take time.
    set_hook(Some(Box::new(|_| Answer::Skip)));

    let (mut confirmed, mut newest) = (0, (0, 0));
    let events = std::mem::take(&mut *events.lock().unwrap());
    for event in events {
        check(&Moment {
            store: &store,
            disk: &disk,
            next: &event,
            confirmed,
            newest,
        });
        match &event {
            // A mark has no pages.
            Event::Write(Name::Log, at, data) if data.starts_with(b"SAVE") => {
                let count = u32::from_le_bytes(data[64..68].try_into().unwrap()) as usize;
                if count > 0 {
                    newest = (*at, (1 + count) * BLOCK);
                }
            }
            Event::Confirmed => confirmed += 1,
            _ => {}
        }
        disk.change(event);
    }
    set_hook(None);
}

/// Keeps every change that this thread makes on disk from now on.
fn record() -> Arc<Mutex<Vec<Event>>> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&events);
    set_hook(Some(Box::new(move |op| {
        let name = |path: &Path| {
            if path.ends_with("pages") {
                Some(Name::Pages)
            } else {
                path.ends_with("log").then_some(Name::Log)
            }
        };
        let event = match *op {
            Op::Write { path, at, data } => {
                name(path).map(|n| Event::Write(n, at as usize, data.into()))
            }
            Op::SetLen { path, len } => name(path).map(|n| Event::SetLen(n, len as usize)),
            Op::Flush(path) => name(path).map(Event::Flush),
            _ => None,
        };
        seen.lock().unwrap().extend(event);
        Answer::Skip
    })));
    events
}

impl Disk {
    /// The files as they are, all of it flushed.
    fn of(store: &Store) -> Self {
        let log = fs::read(store.file(Name::Log)).unwrap();
        Self {
            flushed: fs::read(store.file(Name::Pages)).unwrap(),
            pending: Vec::new(),
            log_flushed: log.clone(),
            log,
        }
    }

    fn change(&mut self, event: Event) {
        match event {
            Event::Flush(Name::Pages) => {
                for change in self.pending.drain(..) {
                    apply(&change, &mut self.flushed);
                }
            }
            Event::Flush(Name::Log) => self.log_flushed.clone_from(&self.log),
            Event::Write(Name::Log, ..) | Event::SetLen(Name::Log, _) => {
                apply(&event, &mut self.log);
            }
            Event::Write(Name::Pages, ..) | Event::SetLen(Name::Pages, _) => {
                self.pending.push(event);
            }
            Event::Confirmed => {}
        }
    }

    /// `pages` and `log` as a process that was killed now leaves them: with all
    /// that it wrote, flushed or not. If `next` is a write, also with half of it.
    fn after_a_kill(&self, next: Option<&Event>) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut whole = (self.flushed.clone(), self.log.clone());
        for change in &self.pending {
            apply(change, &mut whole.0);
        }
        let mut out = vec![whole];
        if let Some(Event::Write(name, at, data)) = next {
            let (mut pages, mut log) = out[0].clone();
            let file = match name {
                Name::Pages => &mut pages,
                Name::Log => &mut log,
            };
            let half = data[..data.len() / 2].into();
            apply(&Event::Write(*name, *at, half), file);
            out.push((pages, log));
        }
        out
    }

    /// `pages` with every subset of the pages of the save that was copied there
    /// last, with and without everything else that is not flushed. From its
    /// fourth page on, a large save counts as one.
    fn pages(&self) -> BTreeSet<Vec<u8>> {
        let fill = |e: &Event| match e {
            Event::Write(_, _, data) => Some(data[0]),
            _ => None,
        };
        let last = self.pending.iter().filter_map(fill).max();
        let mut out = BTreeSet::new();
        for others in [false, true] {
            for subset in 0..16 {
                let mut bytes = self.flushed.clone();
                let mut n = 0;
                for event in &self.pending {
                    let there = if last.is_some() && fill(event) == last {
                        n += 1;
                        subset >> (n - 1).min(3) & 1 == 1
                    } else {
                        others
                    };
                    if there {
                        apply(event, &mut bytes);
                    }
                }
                out.insert(bytes);
            }
        }
        out
    }

    /// `log` with every subset of the blocks that are not flushed. From the sixth
    /// one on they count as one.
    fn torn_logs(&self) -> BTreeSet<Vec<u8>> {
        let block = |bytes: &[u8], i: usize| {
            bytes
                .get(i * BLOCK..(i + 1) * BLOCK)
                .map_or(vec![0; BLOCK], <[u8]>::to_vec)
        };
        let blocks = self.log.len() / BLOCK;
        let changed: Vec<usize> = (0..blocks)
            .filter(|i| block(&self.log, *i) != block(&self.log_flushed, *i))
            .collect();
        let mut out = BTreeSet::new();
        for subset in 0..1 << changed.len().min(6) {
            let mut bytes = self.log.clone();
            let mut end = self.log_flushed.len();
            for (n, i) in changed.iter().enumerate() {
                if subset >> n.min(5) & 1 == 1 {
                    end = end.max((i + 1) * BLOCK);
                } else {
                    bytes[i * BLOCK..(i + 1) * BLOCK]
                        .copy_from_slice(&block(&self.log_flushed, *i));
                }
            }
            // The file may have got its new length or not.
            let short = bytes[..end.min(bytes.len())].to_vec();
            out.extend([bytes, short]);
        }
        out
    }
}

/// Places in the first block of a record: its tag, owner, number, size, how many
/// pages, the checksum, a page number and the zeros behind them.
const IN_HEAD: [usize; 8] = [1, 20, 28, 60, 64, 70, 100, 3000];

/// Runs `test` with one process that saves everything and with one that opens
/// the store again now and then, at the same time.
fn both_ways(test: impl Fn(&str, &[usize]) + Sync) {
    std::thread::scope(|scope| {
        scope.spawn(|| test("run", &[]));
        scope.spawn(|| test("again", &[3, 4, 9]));
    });
}

#[test]
fn a_damaged_last_save_never_gives_a_mix() {
    both_ways(|name, reopen| {
        let (mut whole, mut refused, mut most) = (0, 0, 0);
        walk(&format!("mix-{name}"), reopen, |now| {
            let (disk, (at, len)) = (now.disk, now.newest);
            // The subsets of a later moment have all that is written to `pages`
            // until something else changes.
            if matches!(
                now.next,
                Event::Write(Name::Pages, ..) | Event::SetLen(Name::Pages, _) | Event::Confirmed
            ) {
                return;
            }
            // Only what was on disk can be damaged there. An older record may be
            // cut off by now.
            let record = disk.log_flushed.get(at..at + len);
            if len == 0 || record.is_none() || disk.log.get(at..at + len) != record {
                return;
            }
            let pages = disk.pages();
            most = most.max(pages.len());
            let blocks = (1..len / BLOCK).map(|b| b * BLOCK + 5);
            for flip in IN_HEAD.into_iter().chain(blocks) {
                let mut log = disk.log.clone();
                log[at + flip] ^= 1;
                for pages in &pages {
                    match now.store.state(pages, &log) {
                        Ok(last) => {
                            // At most the damaged save itself is gone, and
                            // opening again changes nothing.
                            assert!(last + 1 >= now.confirmed);
                            assert_eq!(now.store.look().unwrap(), last);
                            whole += 1;
                        }
                        Err(Error::Damaged { file, .. }) if file.ends_with("log") => {
                            let files = Disk::of(now.store);
                            assert!(files.flushed == *pages && files.log == log);
                            refused += 1;
                        }
                        Err(e) => panic!("{e:?}"),
                    }
                }
            }
        });
        println!("{name}: {whole} whole, {refused} refused, up to {most} versions of the pages");
        assert!(whole > 0 && refused > 0 && most > 8);
    });
}

#[test]
fn a_save_cut_off_at_the_end_never_happened() {
    both_ways(|name, reopen| {
        let (mut without, mut with) = (0, 0);
        walk(&format!("torn-{name}"), reopen, |now| {
            if !matches!(now.next, Event::Flush(Name::Log)) {
                return;
            }
            let pages = now.disk.pages();
            for log in now.disk.torn_logs() {
                for pages in [pages.first(), pages.last()].into_iter().flatten() {
                    let last = now.store.state(pages, &log).unwrap();
                    if last == now.confirmed {
                        without += 1;
                    } else {
                        assert_eq!(last, now.confirmed + 1);
                        with += 1;
                    }
                }
            }
        });
        println!("{name}: {without} without the save, {with} with it");
        assert!(without > 0 && with > 0);
    });
}

/// Kills the process before and in the middle of each change on disk: while it
/// saves, while the log starts over, and while it opens the store after a kill.
#[test]
fn a_kill_at_any_step_leaves_one_whole_save() {
    // Four moments at a time: each of them opens the store many times.
    let parts = |name: &str, reopen: &[usize]| {
        std::thread::scope(|scope| {
            for part in 0..4 {
                scope.spawn(move || kill_at_each_step(name, reopen, part));
            }
        });
    };
    both_ways(parts);
}

/// Every fourth moment, from `part` on.
fn kill_at_each_step(name: &str, reopen: &[usize], part: usize) {
    let (mut moment, mut kills, mut again) = (0, 0, 0);
    walk(&format!("kill-{name}-{part}"), reopen, |now| {
        moment += 1;
        if moment % 4 != part {
            return;
        }
        for (pages, log) in now.disk.after_a_kill(Some(now.next)) {
            now.store.put(&pages, &log);
            let mut disk = Disk::of(now.store);
            let events = record();
            let last = now.store.look().unwrap();
            set_hook(Some(Box::new(|_| Answer::Skip)));
            assert!(last == now.confirmed || last == now.confirmed + 1);
            kills += 1;
            let events = std::mem::take(&mut *events.lock().unwrap());
            for event in events {
                for (pages, log) in disk.after_a_kill(Some(&event)) {
                    assert_eq!(now.store.state(&pages, &log).unwrap(), last);
                    again += 1;
                }
                // The power goes out in place of the kill.
                if !disk.pending.is_empty() || disk.log != disk.log_flushed {
                    let flushed = now.store.state(&disk.flushed, &disk.log_flushed);
                    assert_eq!(flushed.unwrap(), last);
                }
                disk.change(event);
            }
            for (pages, log) in disk.after_a_kill(None) {
                assert_eq!(now.store.state(&pages, &log).unwrap(), last);
            }
        }
    });
    println!("{name} {part}: {kills} kills, {again} more while opening after one");
    assert!(kills > 25 && again > 250);
}
