use side::{set_hook, Session, Storage};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use iso4_storage::faults::{use_small_sizes, Answer, Op};
use iso4_storage::{Error, Page, Save, StoreId, WorkerId, PAGE_SIZE};

const BLOCK: usize = PAGE_SIZE;
/// Where the first record of the log starts.
const FRONT: usize = 4 * BLOCK;

/// The size of the database after each save, and the pages of the save. With
/// the small sizes the log starts over after a few of them.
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
    /// The one that opening puts in the place of `log`.
    NewLog,
}

enum Event {
    Write(Name, usize, Vec<u8>),
    SetLen(Name, usize),
    Flush(Name),
    /// `log.new` becomes `log`.
    Rename,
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
        use_small_sizes();
        let root = in_memory().join(format!("iso4-damage-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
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
            Name::NewLog => "log.new",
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
    /// The same for `log.new`.
    new: Vec<u8>,
    new_flushed: Vec<u8>,
}

fn apply(event: &Event, to: &mut Vec<u8>) {
    match event {
        Event::Write(_, at, data) => {
            to.resize(to.len().max(at + data.len()), 0);
            to[*at..at + data.len()].copy_from_slice(data);
        }
        Event::SetLen(_, len) => to.resize(*len, 0),
        Event::Flush(_) | Event::Rename | Event::Confirmed => {}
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
    /// Of the present log; all zeros if it has none.
    newest: Newest,
}

/// The newest record of a save.
#[derive(Clone, Copy, Default)]
struct Newest {
    at: usize,
    len: usize,
    /// The number of its save.
    number: usize,
}

impl Moment<'_> {
    /// Whether the slots in `log` say that `pages` holds the newest save.
    fn covered(&self, log: &[u8]) -> bool {
        u64_at(log, newest_slot(log) + 8) as usize >= self.newest.number
    }

    /// The save that has to be found with this `log`: the newest one, or the one before
    /// it if the record is needed and not whole.
    fn last(&self, log: &[u8]) -> usize {
        let Newest { at, len, number } = self.newest;
        if len == 0 {
            return self.confirmed;
        }
        let whole = log.get(at..at + len) == self.disk.log.get(at..at + len);
        number - usize::from(!whole && !self.covered(log))
    }

    /// Whether `log` shows without the newest record that this one was whole: by a
    /// start of a record behind it or by the done sign.
    fn proven(&self, log: &[u8]) -> bool {
        let Newest { at, len, number } = self.newest;
        let slot = newest_slot(log);
        let round = [&log[slot..slot + 8], &log[slot + 20..slot + 36]].concat();
        let behind = log.get(at + len..at + len + BLOCK);
        let sign = &log[3 * BLOCK..FRONT];
        behind.is_some_and(|b| b.starts_with(b"SAVE") && b[36..60] == round)
            || sign.starts_with(b"DONE")
                && sign[4..28] == round
                && u64_at(sign, 28) as usize == number
    }
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

/// Where the slot of the present round lies. It starts with the number of the round.
fn newest_slot(log: &[u8]) -> usize {
    let slots = [BLOCK, 2 * BLOCK].into_iter();
    slots.max_by_key(|at| u64_at(log, *at)).unwrap()
}

/// Runs all saves on a new store, opening it again before those in `reopen` and
/// at the end. Then calls `check` for the moment before each change it recorded.
fn walk(name: &str, reopen: &[usize], mut check: impl FnMut(&Moment<'_>)) {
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

    let (mut confirmed, mut newest, mut newest_new) = (0, Newest::default(), Newest::default());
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
            Event::Write(name, at, data) if *name != Name::Pages && data.starts_with(b"SAVE") => {
                let count = u32::from_le_bytes(data[64..68].try_into().unwrap()) as usize;
                if count > 0 {
                    let newest = match name {
                        Name::NewLog => &mut newest_new,
                        _ => &mut newest,
                    };
                    *newest = Newest {
                        at: *at,
                        len: (1 + count) * BLOCK,
                        number: u64_at(data, 28) as usize,
                    };
                }
            }
            Event::Rename => newest = std::mem::take(&mut newest_new),
            Event::Confirmed => confirmed += 1,
            _ => {}
        }
        disk.change(event);
    }
    set_hook(None);
}

/// Keeps every write, length, flush and rename of the three files that this thread
/// makes from now on.
fn record() -> Arc<Mutex<Vec<Event>>> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&events);
    set_hook(Some(Box::new(move |op| {
        let name = |path: &Path| {
            if path.ends_with("pages") {
                Some(Name::Pages)
            } else if path.ends_with("log.new") {
                Some(Name::NewLog)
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
            Op::Rename { from, .. } => name(from).map(|_| Event::Rename),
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
            new: Vec::new(),
            new_flushed: Vec::new(),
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
            Event::Write(Name::NewLog, ..) | Event::SetLen(Name::NewLog, _) => {
                apply(&event, &mut self.new);
            }
            Event::Flush(Name::NewLog) => self.new_flushed.clone_from(&self.new),
            Event::Rename => {
                self.log = std::mem::take(&mut self.new);
                self.log_flushed = std::mem::take(&mut self.new_flushed);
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
                Name::NewLog => return out,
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

/// Runs `test` with one session that saves everything and with one that opens the
/// store again now and then, in two threads at the same time.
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
            let (disk, Newest { at, len, .. }) = (now.disk, now.newest);
            // The subsets of a later moment have all that is written to `pages`
            // until something else changes.
            if matches!(
                now.next,
                Event::Write(Name::Pages | Name::NewLog, ..)
                    | Event::SetLen(Name::Pages, _)
                    | Event::Flush(Name::NewLog)
                    | Event::Confirmed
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
                let expected = (now.covered(&log) || !now.proven(&log)).then(|| now.last(&log));
                for pages in &pages {
                    match now.store.state(pages, &log) {
                        Ok(last) => {
                            // Only the damaged save itself is gone, if it was still
                            // needed, and opening again gives the same save.
                            assert_eq!(Some(last), expected);
                            assert_eq!(now.store.look().unwrap(), last);
                            whole += 1;
                        }
                        Err(Error::Damaged { file, .. }) if file.ends_with("log") => {
                            assert_eq!(expected, None);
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
            let (all, _) = &now.disk.after_a_kill(None)[0];
            let some = now.disk.pages();
            let mut pages = BTreeSet::from([&now.disk.flushed, all]);
            pages.extend(some.first().into_iter().chain(some.last()));
            for log in now.disk.torn_logs() {
                for pages in &pages {
                    let last = now.store.state(pages, &log).unwrap();
                    assert_eq!(last, now.last(&log));
                    if last == now.confirmed {
                        without += 1;
                    } else {
                        with += 1;
                    }
                }
            }
        });
        println!("{name}: {without} without the save, {with} with it");
        assert!(without > 0 && with > 0);
    });
}

/// The save that makes the log start over is read back from the log then.
#[test]
fn a_save_damaged_before_the_log_starts_over_never_happened() {
    let store = Store::new("rollover");
    // Save 9 alone has more pages than the log takes.
    let mut session = store.open().unwrap();
    for i in 0..8 {
        save(&mut session, i);
    }
    let mut record = None;
    let damaged = Arc::new(Mutex::new(0));
    let hits = Arc::clone(&damaged);
    set_hook(Some(Box::new(move |op| {
        match *op {
            Op::Write { path, at, data } if path.ends_with("log") && data.starts_with(b"SAVE") => {
                record = Some(at as usize);
            }
            Op::Flush(path) if path.ends_with("log") => {
                if let Some(at) = record.take() {
                    let mut log = fs::read(path).unwrap();
                    log[at + BLOCK + 5] ^= 1;
                    fs::write(path, log).unwrap();
                    *hits.lock().unwrap() += 1;
                }
            }
            _ => {}
        }
        Answer::Skip
    })));
    let (size, pages) = SAVES[8];
    let page = [9; PAGE_SIZE];
    let saved = session.save(&Save {
        store: session.store(),
        owner: 1,
        last: 8,
        size,
        pages: pages.iter().map(|no| (*no, &page)).collect(),
    });
    set_hook(None);
    assert!(failed(&saved, DAMAGED_SINCE), "{saved:?}");
    assert_eq!(*damaged.lock().unwrap(), 1);
    drop(session);
    assert_eq!(store.look().unwrap(), 8);
}

/// As if the process was killed before each recorded change of the three files, and in the
/// middle of each write of the first two: while it saves, while the log starts over,
/// and while it opens the store after a kill. What is in `log.new` before it gets its
/// name is left out: `opening.rs` has that.
#[test]
fn a_kill_at_any_step_leaves_one_whole_save() {
    // Four moments at a time in each of both ways: each opens the store many times.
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
            // Half a header can complete a streamed save if only zero padding is missing.
            let mut expected = now.last(&log);
            if let Event::Write(Name::Log, at, data) = now.next {
                if data.starts_with(b"SAVE") && log.get(*at..*at + data.len()) == Some(data) {
                    expected = u64_at(data, 28) as usize;
                }
            }
            assert_eq!(last, expected);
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

/// Saves `pages` on top of the last save, all filled with the number of the save.
fn save_on_top(session: &mut Session, size: u32, pages: &[u32]) -> Result<u64, Error> {
    let last = session.last();
    let page = [last as u8 + 1; PAGE_SIZE];
    session.save(&Save {
        store: session.store(),
        owner: 1,
        last,
        size,
        pages: pages.iter().map(|no| (*no, &page)).collect(),
    })
}

/// Where the stores of these tests are: nothing here needs a real drive.
fn in_memory() -> PathBuf {
    let memory = Path::new("/dev/shm");
    if memory.is_dir() {
        memory.into()
    } else {
        env!("CARGO_TARGET_TMPDIR").into()
    }
}

/// Whether it failed as `text` says, and for no other reason.
fn failed<T>(result: &Result<T, Error>, text: &str) -> bool {
    matches!(result, Err(Error::Io(e)) if e.to_string() == text)
}

/// What the hook answers.
const INJECTED: &str = "injected fault";
/// The program's own error.
const DAMAGED_SINCE: &str = "a save was damaged in the log";

/// Fails the first change that `fails` names. All others are made, but no
/// flush is a real one.
fn fail_at(mut fails: impl FnMut(&Op<'_>) -> bool + Send + 'static) {
    let mut failed = false;
    fail_all(move |op| {
        let now = !failed && fails(op);
        failed |= now;
        now
    });
}

/// Fails every change that `fails` names.
fn fail_all(mut fails: impl FnMut(&Op<'_>) -> bool + Send + 'static) {
    set_hook(Some(Box::new(move |op| {
        if fails(op) {
            Answer::Fail
        } else {
            Answer::Skip
        }
    })));
}

/// Damages the pages of the last record in the log that has `count` of them.
fn damage_save_of(store: &Store, count: u32) {
    let mut log = fs::read(store.file(Name::Log)).unwrap();
    let at = (0..log.len())
        .step_by(BLOCK)
        .rfind(|at| log[*at..].starts_with(b"SAVE") && log[at + 64..at + 68] == count.to_le_bytes())
        .unwrap();
    log[at + BLOCK + 5] ^= 1;
    fs::write(store.file(Name::Log), log).unwrap();
}

/// The mark is the last thing in the log here, with nothing old behind it.
#[test]
fn a_mark_at_the_end_of_the_log_proves_the_save_before_it() {
    let store = Store::new("mark");
    let mut session = store.open().unwrap();
    save_on_top(&mut session, 4, &[1, 2, 3, 4]).unwrap();
    drop(session);
    let mut session = store.open().unwrap();
    save_on_top(&mut session, 8, &[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
    drop(session);

    // Opening copies the last save to `pages` and stops after its first page.
    let mut copied = 0;
    fail_at(move |op| {
        copied += usize::from(matches!(op, Op::Write { path, .. } if path.ends_with("pages")));
        copied == 2
    });
    assert!(failed(&store.open(), INJECTED));
    set_hook(None);
    damage_save_of(&store, 8);
    let opened = store.open();
    assert!(
        matches!(&opened, Err(Error::Damaged { file, .. }) if file.ends_with("log")),
        "{opened:?}"
    );
}

/// The pages a save cut off are needed again if that save turns out damaged.
#[test]
fn pages_cut_off_stay_until_the_next_save_exists() {
    let store = Store::new("cut-then-grow");
    let mut session = store.open().unwrap();
    save_on_top(&mut session, 6, &[1, 2, 3, 4, 5, 6]).unwrap();
    drop(session);
    let mut session = store.open().unwrap();
    save_on_top(&mut session, 3, &[1]).unwrap();
    fail_at(|op| matches!(op, Op::Write { path, .. } if path.ends_with("log")));
    let saved = save_on_top(&mut session, 5, &[2, 4]);
    assert!(failed(&saved, INJECTED), "{saved:?}");
    set_hook(None);
    drop(session);
    damage_save_of(&store, 1);
    assert_eq!(contents(&store.open().unwrap()), [1; 6]);
}

#[test]
fn a_damaged_save_that_cuts_off_pages_does_not_take_them_along() {
    let store = Store::new("cut-twice");
    let mut session = store.open().unwrap();
    save_on_top(&mut session, 6, &[1, 2, 3, 4, 5, 6]).unwrap();
    drop(session);
    let mut session = store.open().unwrap();
    save_on_top(&mut session, 4, &[1]).unwrap();
    save_on_top(&mut session, 2, &[1, 2]).unwrap();
    drop(session);
    damage_save_of(&store, 2);
    assert_eq!(contents(&store.open().unwrap()), [2, 1, 1, 1]);
}

/// Each change of the length can fail, so these saves make no needless one.
#[test]
fn the_length_of_pages_changes_only_when_the_size_does() {
    let store = Store::new("lengths");
    let mut session = store.open().unwrap();
    save_on_top(&mut session, 6, &[1]).unwrap();
    let empty = fs::metadata(store.file(Name::Pages)).unwrap().len() as usize - 7 * BLOCK;
    drop(session);
    let mut session = store.open().unwrap();
    let events = record();
    // One block more than needed. The length of a smaller size is set when the next
    // save exists, and as a change even if the file has it already.
    for (size, lengths) in [
        (6, &[][..]),
        (6, &[]),
        (4, &[]),
        (4, &[5, 4]),
        (4, &[]),
        (3, &[]),
        (4, &[5, 4, 3, 5]),
        (4, &[]),
        (5, &[6]),
    ] {
        save_on_top(&mut session, size, &[1]).unwrap();
        let set: Vec<usize> = std::mem::take(&mut *events.lock().unwrap())
            .iter()
            .filter_map(|e| match e {
                Event::SetLen(Name::Pages, len) => Some((len - empty) / BLOCK),
                _ => None,
            })
            .collect();
        assert_eq!(set, lengths, "size {size}, save {}", session.last());
    }
    set_hook(None);
}

#[test]
fn a_data_directory_that_cannot_be_made_is_reported() {
    let root = in_memory().join(format!("iso4-damage-data-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    fail_at(|op| matches!(op, Op::CreateDir(_)));
    let opened = Storage::open(&root);
    set_hook(None);
    assert!(failed(&opened, INJECTED), "{opened:?}");
    assert!(!root.join("data").exists());
    fs::remove_dir_all(&root).unwrap();
}

/// The next try has to create it again, or nothing would flush its name.
#[test]
fn a_data_directory_whose_name_is_not_flushed_is_removed_again() {
    let root = in_memory().join(format!("iso4-damage-root-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    fail_at(|op| matches!(op, Op::FlushDir(_)));
    let opened = Storage::open(&root);
    set_hook(None);
    assert!(failed(&opened, INJECTED), "{opened:?}");
    assert!(!root.join("data").exists());
    drop(Storage::open(&root).unwrap());
    // One that was there before stays.
    fail_at(|op| matches!(op, Op::FlushDir(_)));
    let opened = Storage::open(&root);
    set_hook(None);
    assert!(failed(&opened, INJECTED), "{opened:?}");
    assert!(root.join("data").exists());
    fs::remove_dir_all(&root).unwrap();
}

/// The file system takes no longer file than this many blocks.
fn longest(name: &'static str, blocks: usize) {
    let most = (blocks * BLOCK) as u64;
    // Opening makes the new `log` under the name `log.new`.
    let named = move |path: &Path| path.file_stem() == Some(name.as_ref());
    fail_all(move |op| match *op {
        Op::Write { path, at, data } => named(path) && at + data.len() as u64 > most,
        Op::SetLen { path, len } => named(path) && len > most,
        _ => false,
    });
}

/// Opening makes `pages` one block longer for a moment, and writes the log again
/// with a mark.
#[test]
fn a_save_that_opening_could_not_repair_is_refused() {
    // The head of `pages`, ten pages, one block. The front of the log, a save of
    // four pages, a mark.
    for (file, blocks, largest) in [("pages", 12, (10, 1)), ("log", 10, (4, 4))] {
        let store = Store::new("longest");
        let save = |(size, count): (u32, u32)| {
            let pages: Vec<u32> = (1..=count).collect();
            save_on_top(&mut store.open()?, size, &pages)
        };
        longest(file, blocks);
        let too_large = (largest.0 + 1, if file == "log" { largest.1 + 1 } else { 1 });
        assert!(failed(&save(too_large), INJECTED), "{file}");
        assert_eq!(store.open().unwrap().last(), 0);
        save(largest).unwrap();
        assert_eq!(store.open().unwrap().last(), 1, "{file}");
        set_hook(None);
    }
}

/// Each large save is answered with an error before the log can start over.
#[test]
fn a_new_log_never_needs_more_than_the_limit_and_one_save() {
    let store = Store::new("bound");
    let longest = Arc::new(Mutex::new(0));
    for no in 0..5 {
        let mut session = store.open().unwrap();
        let pages: Vec<u32> = (1..=40).collect();
        save_on_top(&mut session, 40, &pages[..15]).unwrap();
        fail_at(|op| {
            matches!(op, Op::Write { path, data, .. }
            if path.ends_with("log") && data.starts_with(b"SAVE") && data[64..68] == [0; 4])
        });
        let saved = save_on_top(&mut session, 40, &pages);
        assert!(failed(&saved, INJECTED), "{saved:?}");
        drop(session);
        let seen = Arc::clone(&longest);
        set_hook(Some(Box::new(move |op| {
            let (path, end) = match *op {
                Op::Write { path, at, data } => (path, at as usize + data.len()),
                Op::SetLen { path, len } => (path, len as usize),
                _ => return Answer::Skip,
            };
            if path.ends_with("log.new") {
                let mut seen = seen.lock().unwrap();
                *seen = (*seen).max(end);
            }
            Answer::Skip
        })));
        assert_eq!(store.open().unwrap().last(), 2 * (no + 1));
        set_hook(None);
        let files = fs::read_dir(store.file(Name::Log).parent().unwrap()).unwrap();
        assert_eq!(files.count(), 3, "`owner`, `pages` and `log`");
    }
    // The front, 16 blocks of saves, a head and 40 pages, the mark.
    assert_eq!(*longest.lock().unwrap(), FRONT + (16 + 41 + 1) * BLOCK);
}

/// The log is damaged after opening checked it.
#[test]
fn a_save_damaged_while_it_is_copied_never_gives_a_mix() {
    // Damages byte `at` of the last save, right before the first change that `when`
    // names, and opens the store twice.
    let open = |at: usize, mut when: Box<dyn FnMut(&Op<'_>) -> bool + Send>| {
        let store = Store::new("copy");
        save_on_top(&mut store.open().unwrap(), 3, &[1, 2, 3]).unwrap();
        save_on_top(&mut store.open().unwrap(), 3, &[1, 2]).unwrap();
        let file = store.file(Name::Log);
        let mut wait = true;
        set_hook(Some(Box::new(move |op| {
            if wait && when(op) {
                wait = false;
                let mut log = fs::read(&file).unwrap();
                let save = (0..log.len())
                    .step_by(BLOCK)
                    .rfind(|at| log[*at..].starts_with(b"SAVE") && log[at + 64] == 2);
                log[save.unwrap() + at] ^= 2;
                fs::write(&file, log).unwrap();
            }
            Answer::Go
        })));
        let first = store.open().map(|s| contents(&s));
        set_hook(None);
        (first, store.open().map(|s| contents(&s)))
    };
    // The number of its first page, and a byte of its second page.
    for at in [100, 2 * BLOCK + 5] {
        // Nothing is behind the save in the old log.
        let (first, again) = open(
            at,
            Box::new(|op| matches!(op, Op::Create(path) if path.ends_with("log.new"))),
        );
        assert!(failed(&first, DAMAGED_SINCE), "{first:?}");
        assert_eq!(again.unwrap(), [1; 3]);

        // In the new one there is a mark.
        let mut renamed = false;
        let after_the_rename = move |op: &Op<'_>| {
            renamed |= matches!(op, Op::Rename { .. });
            renamed && matches!(op, Op::FlushDir(_))
        };
        let (first, again) = open(at, Box::new(after_the_rename));
        assert!(failed(&first, DAMAGED_SINCE), "{first:?}");
        assert!(matches!(again, Err(Error::Damaged { .. })), "{again:?}");
    }
    // While its pages are copied. The page numbers were kept from the check.
    let copies = |op: &Op<'_>| matches!(op, Op::Write { path, .. } if path.ends_with("pages"));
    let (first, again) = open(2 * BLOCK + 5, Box::new(copies));
    assert!(failed(&first, DAMAGED_SINCE), "{first:?}");
    assert!(matches!(again, Err(Error::Damaged { .. })), "{again:?}");
    let (first, again) = open(100, Box::new(copies));
    assert_eq!(first.unwrap(), [2, 2, 1]);
    assert!(matches!(again, Err(Error::Damaged { .. })), "{again:?}");
}

/// A round number in a damaged record says nothing about the slots.
#[test]
fn a_last_save_with_a_damaged_round_number_never_happened() {
    let store = Store::new("round");
    let mut session = store.open().unwrap();
    save_on_top(&mut session, 2, &[1, 2]).unwrap();
    drop(session);
    let mut session = store.open().unwrap();
    save_on_top(&mut session, 2, &[1]).unwrap();
    drop(session);
    let mut log = fs::read(store.file(Name::Log)).unwrap();
    // Behind the first save and its mark.
    let second = FRONT + 4 * BLOCK;
    assert!(log[second..].starts_with(b"SAVE"));
    // The highest byte of the round number.
    log[second + 43] ^= 1;
    fs::write(store.file(Name::Log), log).unwrap();
    assert_eq!(contents(&store.open().unwrap()), [1, 1]);
}

/// Whichever of the two it is, at every recorded change of two lives of a store.
#[test]
fn one_damaged_slot_costs_nothing() {
    both_ways(|name, reopen| {
        let mut opened = 0;
        walk(&format!("slot-{name}"), reopen, |now| {
            let disk = now.disk;
            for slot in [BLOCK, 2 * BLOCK] {
                for whole in [&disk.log, &disk.log_flushed] {
                    let mut log = whole.clone();
                    log[slot + 5] ^= 1;
                    for pages in disk.pages() {
                        let last = now.store.state(&pages, &log).unwrap();
                        assert_eq!(last, now.store.state(&pages, whole).unwrap());
                        assert!(last == now.confirmed || last == now.confirmed + 1);
                        opened += 1;
                    }
                }
            }
        });
        println!("{name}: opened {opened} times");
        assert!(opened > 0);
    });
}

/// A block that the drive wrote to the wrong place.
#[test]
fn the_done_sign_in_the_place_of_a_slot_costs_nothing() {
    let store = Store::new("sign-as-slot");
    let mut session = store.open().unwrap();
    for i in 0..3 {
        save(&mut session, i);
    }
    drop(session);
    // Writes the sign of a new round.
    assert_eq!(store.look().unwrap(), 3);
    let pages = fs::read(store.file(Name::Pages)).unwrap();
    let log = fs::read(store.file(Name::Log)).unwrap();
    assert_eq!(&log[3 * BLOCK..][..4], b"DONE");
    for slot in [1, 2] {
        let mut log = log.clone();
        log.copy_within(3 * BLOCK..4 * BLOCK, slot * BLOCK);
        assert_eq!(store.state(&pages, &log).unwrap(), 3, "slot {slot}");
    }
}

/// Fails the given write of a slot, counted from now on.
fn fail_slot_write(no: usize) {
    let mut slots = 0;
    fail_at(move |op| {
        let slot = matches!(op, Op::Write { path, at, .. }
            if path.ends_with("log") && *at < 3 * BLOCK as u64);
        slots += usize::from(slot);
        slot && slots == no
    });
}

/// The newer slot counts: it no longer needs the records that the older one still
/// does.
#[test]
fn after_a_failed_write_of_the_second_slot_the_newer_one_counts() {
    let store = Store::new("between");
    let mut session = store.open().unwrap();
    save_on_top(&mut session, 4, &[1, 2, 3, 4]).unwrap();
    fail_slot_write(2);
    let all: Vec<u32> = (1..=16).collect();
    let saved = save_on_top(&mut session, 16, &all);
    assert!(failed(&saved, INJECTED), "{saved:?}");
    set_hook(None);
    drop(session);
    damage_save_of(&store, 16);
    assert_eq!(contents(&store.open().unwrap()), [2; 16]);
}

/// A save without pages is one block, here the last one of the log.
#[test]
fn a_save_of_only_a_size_at_the_end_of_the_log_is_there() {
    let store = Store::new("size");
    save_on_top(&mut store.open().unwrap(), 2, &[]).unwrap();
    // Behind it there is room for a mark.
    let log = fs::File::options()
        .write(true)
        .open(store.file(Name::Log))
        .unwrap();
    let end = (FRONT + BLOCK) as u64;
    assert_eq!(log.metadata().unwrap().len(), end + BLOCK as u64);
    log.set_len(end).unwrap();
    let session = store.open().unwrap();
    assert_eq!((session.last(), contents(&session)), (1, vec![0, 0]));
}

/// Four saves; the damage goes into the log. Behind the front there are
/// five blocks of save 1 and its mark, two of save 2, three of save 3 and two of
/// save 4.
fn four_saves(damage: impl FnOnce(&mut Vec<u8>)) -> Result<(u64, Vec<u8>), Error> {
    let store = Store::new("four");
    save_on_top(&mut store.open().unwrap(), 3, &[1, 2, 3]).unwrap();
    let mut session = store.open().unwrap();
    save_on_top(&mut session, 3, &[3]).unwrap();
    save_on_top(&mut session, 3, &[1, 2]).unwrap();
    save_on_top(&mut session, 3, &[3]).unwrap();
    drop(session);
    let file = store.file(Name::Log);
    let mut log = fs::read(&file).unwrap();
    damage(&mut log);
    fs::write(&file, log).unwrap();
    store.open().map(|s| (s.last(), contents(&s)))
}

const SAVE_3: usize = FRONT + 7 * BLOCK;
const SAVE_4: usize = SAVE_3 + 3 * BLOCK;

/// The pages of the save before the last are in `pages`, so without both of them
/// the store would hold parts of two saves.
#[test]
fn two_damaged_saves_at_the_end_are_noticed() {
    assert_eq!(four_saves(|_| ()).unwrap(), (4, vec![3, 3, 4]));
    let last = four_saves(|log| log[SAVE_4 + BLOCK + 7] ^= 1);
    assert_eq!(last.unwrap(), (3, vec![3, 3, 2]));
    // The number of the save, a page number, a page.
    for at in [30, 100, BLOCK + 7] {
        let both = four_saves(|log| {
            log[SAVE_3 + BLOCK + 7] ^= 1;
            log[SAVE_4 + at] ^= 1;
        });
        assert!(matches!(both, Err(Error::Damaged { .. })), "{both:?}");
    }
}

/// The known gap: nothing is left that tells of save 4, so save 3 looks like one
/// that a crash cut off. Page 1 and 2 are of save 3 already.
#[test]
fn a_lost_end_of_the_log_is_not_noticed() {
    let mix = (2, vec![3, 3, 2]);
    assert_eq!(four_saves(|log| log.truncate(SAVE_3)).unwrap(), mix);
    let no_start = four_saves(|log| {
        log[SAVE_3 + BLOCK + 7] ^= 1;
        log[SAVE_4..SAVE_4 + BLOCK].fill(0);
    });
    assert_eq!(no_start.unwrap(), mix);
}

/// Up to the save that the done sign names, a lost end is noticed.
#[test]
fn a_save_that_the_done_sign_names_cannot_go_missing() {
    let store = Store::new("sign");
    save_on_top(&mut store.open().unwrap(), 2, &[1, 2]).unwrap();
    drop(store.open().unwrap());
    let file = store.file(Name::Log);
    let mut log = fs::read(&file).unwrap();
    log.truncate(FRONT);
    fs::write(&file, &log).unwrap();
    let opened = store.open();
    assert!(
        matches!(&opened, Err(Error::Damaged { what, .. })
            if *what == "a save that was flushed is missing"),
        "{opened:?}"
    );
}

#[test]
fn the_log_gives_back_what_a_large_save_took() {
    let store = Store::new("shrink");
    let log = || fs::read(store.file(Name::Log)).unwrap();
    let usual = (4 + 16) * BLOCK;
    let all: Vec<u32> = (1..=40).collect();
    let mut session = store.open().unwrap();
    save_on_top(&mut session, 40, &all).unwrap();
    assert_eq!(log().len(), usual);
    drop(session);

    // Opening leaves the length of a log of the usual size alone. A large save right
    // after a large one stays whole too.
    fail_at(|op| matches!(op, Op::SetLen { path, .. } if path.ends_with("log")));
    let mut session = store.open().unwrap();
    set_hook(None);
    save_on_top(&mut session, 40, &all).unwrap();
    assert_eq!(contents(&session), [2; 40]);
    save_on_top(&mut session, 40, &[1]).unwrap();
    assert_eq!(log().len(), usual);
    drop(session);
    let mut session = store.open().unwrap();
    assert_eq!(session.last(), 3);
    let mut expected = [2; 40];
    expected[0] = 3;
    assert_eq!(contents(&session), expected);

    // Also at the next opening, if the save got no further than the log.
    fail_at(|op| matches!(op, Op::Write { path, .. } if path.ends_with("pages")));
    let saved = save_on_top(&mut session, 40, &all);
    assert!(failed(&saved, INJECTED), "{saved:?}");
    set_hook(None);
    drop(session);
    assert!(log().len() > usual);
    let session = store.open().unwrap();
    assert_eq!(contents(&session), [4; 40]);
    assert!(log().len() <= usual);
}

#[test]
fn a_log_that_is_exactly_full_is_still_used() {
    let store = Store::new("full-log");
    let mut session = store.open().unwrap();
    let all: Vec<u32> = (1..=40).collect();
    save_on_top(&mut session, 40, &all).unwrap();
    // The head, 14 pages and the room for a mark are what the log has. So its length
    // is right.
    fail_at(|op| matches!(op, Op::SetLen { path, .. } if path.ends_with("log")));
    save_on_top(&mut session, 40, &all[..14]).unwrap();
    set_hook(None);
    drop(session);

    // Opening copies the save, with a mark. The next one goes behind it, not over it.
    let mut session = store.open().unwrap();
    let events = record();
    save_on_top(&mut session, 40, &[1]).unwrap();
    set_hook(None);
    let record = events.lock().unwrap().iter().find_map(|event| match event {
        Event::Write(Name::Log, at, data) => Some((*at, data[..4].to_vec(), data[28])),
        _ => None,
    });
    let behind = FRONT + 16 * BLOCK;
    assert_eq!(record, Some((behind, b"SAVE".to_vec(), 3)));
    let log = fs::read(store.file(Name::Log)).unwrap();
    assert_eq!(log[FRONT + 28], 2);
    let mut expected = [1; 40];
    expected[..14].fill(2);
    expected[0] = 3;
    assert_eq!(contents(&session), expected);
    drop(session);
    assert_eq!(contents(&store.open().unwrap()), expected);
}

#[test]
fn a_session_of_a_lost_save_is_not_accepted_again() {
    let store = Store::new("again");
    let storage = Storage::open(&store.root).unwrap();
    let open = || storage.open_store(store.worker, store.store, 1).unwrap();
    let mut other = open();
    save_on_top(&mut other, 2, &[1, 2]).unwrap();
    save_on_top(&mut other, 2, &[1]).unwrap();
    let mut old = open();
    fail_at(|op| matches!(op, Op::Write { path, .. } if path.ends_with("log")));
    let saved = save_on_top(&mut other, 2, &[2]);
    assert!(failed(&saved, INJECTED), "{saved:?}");
    set_hook(None);
    damage_save_of(&store, 1);

    let mut new = open();
    assert_eq!(new.last(), 1);
    save_on_top(&mut new, 2, &[2]).unwrap();
    assert_eq!((new.last(), old.last()), (2, 2));
    let mut page = [0; PAGE_SIZE];
    assert!(matches!(old.read(1, &mut page), Err(Error::Broken)));
    assert!(matches!(save_on_top(&mut old, 2, &[1]), Err(Error::Broken)));
    assert_eq!(contents(&new), [1, 2]);
}

#[test]
fn a_failed_flush_of_the_owner_ends_the_sessions() {
    let store = Store::new("owner-flush");
    let storage = Storage::open(&store.root).unwrap();
    let other = storage.create_worker().unwrap();
    let mut page = [0; PAGE_SIZE];
    for directory in [false, true] {
        let mut session = storage.open_store(store.worker, store.store, 1).unwrap();
        save_on_top(&mut session, 1, &[1]).unwrap();
        // This asks for no flush, so it ends nothing.
        let unknown = storage.open_store(other, store.store, 1);
        assert!(matches!(unknown, Err(Error::NoSuchStore)), "{unknown:?}");
        session.read(1, &mut page).unwrap();

        fail_at(move |op| match op {
            Op::Flush(path) => !directory && path.ends_with("owner"),
            Op::FlushDir(_) => directory,
            _ => false,
        });
        let opened = storage.open_store(store.worker, store.store, 1);
        set_hook(None);
        assert!(failed(&opened, INJECTED), "{opened:?}");
        assert!(matches!(session.read(1, &mut page), Err(Error::Broken)));
        assert!(matches!(
            save_on_top(&mut session, 1, &[1]),
            Err(Error::Broken)
        ));
    }
}

#[test]
fn a_store_with_damaged_files_can_be_deleted() {
    for name in [Name::Pages, Name::Log] {
        for damage in ["missing", "a directory", "zeros", "empty", "wrong ids"] {
            let store = Store::new("delete");
            let file = store.file(name);
            let mut bytes = fs::read(&file).unwrap();
            fs::remove_file(&file).unwrap();
            let refused = |e: &Error| match e {
                Error::Damaged { file: named, what } => {
                    let expected = match damage {
                        "missing" => "it is missing",
                        "empty" => "it is too short",
                        "wrong ids" => "it belongs to something else",
                        _ => return false,
                    };
                    *named == file && *what == expected
                }
                Error::UnknownFormat {
                    file: named,
                    version,
                } => damage == "zeros" && *named == file && *version == 0,
                Error::Io(e) => {
                    damage == "a directory" && e.kind() == std::io::ErrorKind::IsADirectory
                }
                _ => false,
            };
            match damage {
                "missing" => {}
                "a directory" => fs::create_dir(&file).unwrap(),
                _ => {
                    match damage {
                        "zeros" => bytes[..BLOCK].fill(0),
                        "empty" => bytes.clear(),
                        _ => {
                            bytes[10] ^= 1;
                            bytes.truncate(BLOCK);
                        }
                    }
                    fs::write(&file, bytes).unwrap();
                }
            }
            let storage = Storage::open(&store.root).unwrap();
            let files =
                || [Name::Pages, Name::Log].map(|n| fs::read(store.file(n)).map_err(|e| e.kind()));
            let before = files();
            let claimed = storage.claim(store.worker, store.store).unwrap_err();
            assert!(refused(&claimed), "{name:?}, {damage}: {claimed:?}");
            assert!(files() == before, "{name:?}, {damage}");
            storage.delete_store(store.worker, store.store).unwrap();
            assert!(files() == before, "{damage}");
            assert!(matches!(
                storage.open_store(store.worker, store.store, 2),
                Err(Error::Refused(iso4_storage::Refusal::Deleted))
            ));
        }
    }
}

/// Else the system could hold all of it back for one long flush at the end.
#[test]
fn opening_flushes_while_it_copies_a_save() {
    let store = Store::new("between-pieces");
    let mut session = store.open().unwrap();
    save_on_top(&mut session, 12, &(1..=12).collect::<Vec<_>>()).unwrap();
    save_on_top(&mut session, 12, &[1]).unwrap();
    drop(session);
    let most = Arc::new(Mutex::new(0));
    let seen = Arc::clone(&most);
    let mut unflushed = 0;
    set_hook(Some(Box::new(move |op| {
        match op {
            Op::Write { path, data, .. } if path.ends_with("pages") => unflushed += data.len(),
            Op::Flush(path) if path.ends_with("pages") => unflushed = 0,
            _ => {}
        }
        let mut most = seen.lock().unwrap();
        *most = unflushed.max(*most);
        Answer::Go
    })));
    let session = store.open();
    set_hook(None);
    assert_eq!(contents(&session.unwrap())[..2], [2, 1]);
    assert_eq!(*most.lock().unwrap(), 8 * BLOCK);
}

/// The numbers of the pages alone are longer than a piece.
#[test]
fn page_numbers_go_on_in_the_next_piece() {
    let store = Store::new("numbers");
    let mut session = store.open().unwrap();
    // Neighbours differ, so a page under a wrong number is seen.
    let fills: Vec<Page> = (0..=250).map(|fill| [fill; PAGE_SIZE]).collect();
    let mut expected: Vec<u8> = (1..=4200u32).map(|no| (no % 251) as u8).collect();
    let saved = session.save(&Save {
        store: session.store(),
        owner: 1,
        last: 0,
        size: 4200,
        pages: (1..)
            .zip(&expected)
            .map(|(no, fill)| (no, &fills[usize::from(*fill)]))
            .collect(),
    });
    assert_eq!(saved.unwrap(), 1);
    assert!(contents(&session) == expected);
    save_on_top(&mut session, 4200, &[4200]).unwrap();
    expected[4199] = 2;
    assert!(contents(&session) == expected);
    drop(session);
    assert!(contents(&store.open().unwrap()) == expected);
}
