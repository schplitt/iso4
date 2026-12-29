//! Opening a store when the power goes out, a flush fails or the disk is full, at
//! every step, and again at some steps of the next two. A model of the drive keeps
//! what can be read apart from what can be on it.
#![expect(clippy::unwrap_used, reason = "test helpers")]

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Mutex;

use iso4_storage::faults::{set_hook, use_small_sizes, Answer, Op};
use iso4_storage::{Error, Page, Save, Session, Storage, StoreId, WorkerId, PAGE_SIZE};

const BLOCK: usize = PAGE_SIZE;
/// Where the done sign and the first record lie in the log.
const DONE: usize = 3 * BLOCK;
const FRONT: usize = 4 * BLOCK;

/// Splitmix64.
#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Which version of what is not flushed for certain is read next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    Old,
    New,
    /// Random bytes where a write was under way, otherwise the new version.
    Garbage,
    /// Each block, length and name for itself.
    Mixed,
}

const PICKS: [Pick; 4] = [Pick::Old, Pick::New, Pick::Garbage, Pick::Mixed];

/// What can be read, and all versions that can be on the drive, oldest first. A
/// flush settles it only if it changed since the last flush, failed or not.
#[derive(Clone, Debug)]
struct Doubt<T> {
    read: T,
    drive: Vec<T>,
    changed: bool,
    /// Cannot be read for now. Stays in doubt until it is written.
    comes_back: bool,
}

impl<T: Clone + PartialEq> Doubt<T> {
    fn new(value: T) -> Self {
        Self {
            read: value.clone(),
            drive: vec![value],
            changed: false,
            comes_back: false,
        }
    }

    fn may_be(&mut self, value: T) {
        self.drive.retain(|v| *v != value);
        self.drive.push(value);
    }

    fn set(&mut self, value: T) {
        self.read = value.clone();
        self.may_be(value);
        self.changed = true;
        self.comes_back = false;
    }

    fn flush(&mut self, worked: bool) {
        if std::mem::take(&mut self.changed) && worked {
            self.drive = vec![self.read.clone()];
        }
    }

    fn pick(&mut self, pick: Pick, rng: &mut Rng) {
        let n = self.drive.len();
        let i = match pick {
            Pick::Old => 0,
            Pick::New => n - 1,
            // The random bytes come right before the new ones.
            Pick::Garbage => n.saturating_sub(2),
            Pick::Mixed => rng.below(n),
        };
        self.read = self.drive[i].clone();
    }

    /// The power was out: what is read now is what is on the drive.
    fn settle(&mut self) {
        self.changed = false;
        if !self.comes_back {
            self.drive = vec![self.read.clone()];
        }
    }
}

type Bytes = Rc<[u8]>;

#[derive(Clone, Debug)]
struct Inode {
    blocks: Vec<Doubt<Bytes>>,
    /// In blocks.
    len: Doubt<usize>,
    /// Blocks that take room on the disk.
    room: BTreeSet<usize>,
}

/// The files `log`, `log.new` and `pages` of one store.
#[derive(Clone)]
struct Drive {
    files: Vec<Inode>,
    names: BTreeMap<&'static str, Doubt<Option<usize>>>,
    zero: Bytes,
    rng: Rng,
}

impl Drive {
    fn of(dir: &Path) -> Self {
        let mut drive = Self {
            files: Vec::new(),
            names: BTreeMap::new(),
            zero: Rc::from([0; BLOCK]),
            rng: Rng(7),
        };
        for name in ["log", "pages"] {
            let bytes = fs::read(dir.join(name)).unwrap();
            let blocks: Vec<_> = bytes.chunks(BLOCK).map(|b| Doubt::new(b.into())).collect();
            drive
                .names
                .insert(name, Doubt::new(Some(drive.files.len())));
            drive.files.push(Inode {
                len: Doubt::new(blocks.len()),
                room: (0..blocks.len()).collect(),
                blocks,
            });
        }
        drive.names.insert("log.new", Doubt::new(None));
        drive
    }

    fn file(&mut self, name: &str) -> &mut Inode {
        let i = self.names[name].read.unwrap();
        &mut self.files[i]
    }

    fn set_len(&mut self, name: &str, len: usize) {
        let zero = Rc::clone(&self.zero);
        let file = self.file(name);
        let old = file.len.read;
        if old == len {
            return;
        }
        for i in old.min(len)..old.max(len) {
            if i == file.blocks.len() {
                file.blocks.push(Doubt::new(Rc::clone(&zero)));
            }
            file.blocks[i].set(Rc::clone(&zero));
        }
        file.room.retain(|i| *i < len);
        file.len.set(len);
    }

    fn write(&mut self, name: &str, at: usize, data: &[u8]) {
        assert!(at.is_multiple_of(BLOCK) && data.len().is_multiple_of(BLOCK));
        let (first, count) = (at / BLOCK, data.len() / BLOCK);
        if self.file(name).len.read < first + count {
            self.set_len(name, first + count);
        }
        for (i, block) in (first..).zip(data.chunks(BLOCK)) {
            let random = self.rng.next().to_le_bytes().repeat(BLOCK / 8);
            let cut = 1 + self.rng.below(BLOCK - 1);
            let file = self.file(name);
            file.room.insert(i);
            let torn = [&block[..cut], &file.blocks[i].read[cut..]].concat();
            file.blocks[i].may_be(torn.into());
            file.blocks[i].may_be(random.into());
            file.blocks[i].set(block.into());
        }
    }

    fn flush(&mut self, name: &str, worked: bool) {
        let zero = Rc::clone(&self.zero);
        let file = self.file(name);
        let settled = worked && file.len.changed;
        file.len.flush(worked);
        for block in &mut file.blocks {
            block.flush(worked);
        }
        if settled {
            // Behind a length that is on the drive nothing is left to come back.
            for block in file.blocks.iter_mut().skip(file.len.read) {
                *block = Doubt::new(Rc::clone(&zero));
            }
        }
    }

    fn flush_names(&mut self, worked: bool) {
        for name in self.names.values_mut() {
            name.flush(worked);
        }
    }

    fn set_name(&mut self, name: &str, to: Option<usize>) {
        let name = self.names.get_mut(name).unwrap();
        if name.read != to {
            name.set(to);
        }
    }

    /// Other versions are read from now on. What is on the drive stays in doubt.
    fn reread(&mut self, pick: Pick) {
        let rng = &mut self.rng;
        for name in self.names.values_mut() {
            name.pick(pick, rng);
        }
        for file in &mut self.files {
            file.len.pick(pick, rng);
            for block in &mut file.blocks {
                block.pick(pick, rng);
            }
        }
    }

    /// The first half of a write is made. The model has whole blocks only.
    fn write_half(&mut self, name: &str, at: usize, data: &[u8]) {
        let half = data.len() / 2;
        let mut some = data[..half.next_multiple_of(BLOCK)].to_vec();
        let zero = Rc::clone(&self.zero);
        if some.len() > half {
            let file = self.file(name);
            let i = (at + half) / BLOCK;
            let old = file.blocks.get(i).filter(|_| i < file.len.read);
            let old = old.map_or(&zero, |b| &b.read);
            some[half..].copy_from_slice(&old[half % BLOCK..]);
        }
        self.write(name, at, &some);
    }

    /// The power goes out and comes back.
    fn power_loss(&mut self, pick: Pick) {
        self.reread(pick);
        for name in self.names.values_mut() {
            name.settle();
        }
        for file in &mut self.files {
            file.len.settle();
            for block in &mut file.blocks {
                block.settle();
            }
        }
    }

    /// Blocks that files with a name take.
    fn room(&self) -> usize {
        let files: BTreeSet<_> = self.names.values().filter_map(|n| n.read).collect();
        files.iter().map(|i| self.files[*i].room.len()).sum()
    }

    fn bytes(&self, file: usize) -> Vec<u8> {
        let file = &self.files[file];
        let mut bytes = Vec::with_capacity(file.len.read * BLOCK);
        for block in &file.blocks[..file.len.read] {
            bytes.extend_from_slice(&block.read);
        }
        bytes
    }

    /// Makes the real files what can be read now.
    fn put(&self, dir: &Path) {
        let mut there: BTreeMap<usize, PathBuf> = BTreeMap::new();
        for (name, file) in &self.names {
            let path = dir.join(name);
            match fs::remove_file(&path) {
                Err(e) if e.kind() != ErrorKind::NotFound => panic!("{name}: {e}"),
                _ => {}
            }
            let Some(file) = file.read else { continue };
            if let Some(other) = there.get(&file) {
                // One file under both names.
                fs::hard_link(other, &path).unwrap();
            } else {
                fs::write(&path, self.bytes(file)).unwrap();
                there.insert(file, path);
            }
        }
    }

    fn agrees_with(&self, dir: &Path) {
        let mut inodes = BTreeMap::new();
        for (name, file) in &self.names {
            let path = dir.join(name);
            let real = match fs::read(&path) {
                Err(e) if e.kind() == ErrorKind::NotFound => None,
                bytes => Some(bytes.unwrap()),
            };
            assert!(real == file.read.map(|f| self.bytes(f)), "{name} differs");
            if let Some(file) = file.read {
                let inode = fs::metadata(&path).unwrap().ino();
                assert_eq!(*inodes.entry(file).or_insert(inode), inode, "{name}");
            }
        }
        let different: BTreeSet<_> = inodes.values().collect();
        assert_eq!(different.len(), inodes.len(), "one file for two");
    }
}

/// What goes wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Plan {
    Nothing,
    /// The power goes out after this change is made and before it is flushed.
    Loss(usize, Pick),
    /// This change fails; then other versions may be read, or the same.
    Fail(usize, Option<Pick>),
    /// This change fails because the disk is full.
    Full(usize),
    /// Half of this write is made, then it fails. Any other change just fails.
    Half(usize),
    /// The disk has room for this many more blocks.
    Room(usize),
}

/// The number of the last save and what each page is filled with.
type State = (u64, Vec<u8>);

/// A save: the size of the database after it, and its pages.
type Change<'a> = (u32, &'a [u32]);

#[derive(Clone)]
struct World {
    drive: Drive,
    /// The last save that was answered or found.
    known: State,
    /// Saves on top of it that were answered with an error.
    maybe: Vec<State>,
    /// Never the same twice in a row.
    fill: u8,
    /// What happened, for a failure.
    trace: Vec<String>,
    /// Whether a store may also be refused as damaged.
    may_refuse: bool,
}

/// The directory of one store, and the hook that keeps the model up to date.
struct Place {
    root: PathBuf,
    dir: PathBuf,
    worker: WorkerId,
    store: StoreId,
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[derive(Debug, Default)]
struct Seen {
    changes: usize,
    /// What each change was.
    ops: Vec<String>,
    /// There is a new log whose name is not flushed. `pages` has to wait for it.
    new_log: bool,
    /// Whether the plan came true.
    hit: bool,
    dead: bool,
    /// Changes of `log` and `pages`, not of `log.new`.
    in_place: usize,
    /// The last change that wrote into `pages`.
    copied: Option<usize>,
}

impl Place {
    fn new(name: &str) -> (Self, World) {
        use_small_sizes();
        // In memory where possible: the model is the drive, the files only show it.
        let memory = Path::new("/dev/shm");
        let root = if memory.is_dir() {
            memory
        } else {
            Path::new(env!("CARGO_TARGET_TMPDIR"))
        }
        .join(format!("iso4-opening-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        // The hook sees where the files really are.
        let root = fs::canonicalize(root).unwrap();
        let storage = Storage::open(&root).unwrap();
        let worker = storage.create_worker().unwrap();
        let store = storage.create_store(worker).unwrap();
        storage.claim(worker, store).unwrap();
        let dir = root.join(format!("data/{worker}/{store}"));
        let world = World {
            drive: Drive::of(&dir),
            known: (0, Vec::new()),
            maybe: Vec::new(),
            may_refuse: false,
            fill: 0,
            trace: Vec::new(),
        };
        let place = Self {
            root,
            dir,
            worker,
            store,
        };
        (place, world)
    }

    /// Runs `work` with the model next to the real files, and `plan` going wrong.
    fn run<T>(&self, world: &mut World, plan: Plan, work: impl FnOnce() -> T) -> (T, Seen) {
        let shared = Rc::new(RefCell::new((world.drive.clone(), Seen::default())));
        let (inside, dir) = (Rc::clone(&shared), self.dir.clone());
        let limit = match plan {
            Plan::Room(blocks) => world.drive.room() + blocks,
            _ => usize::MAX,
        };
        set_hook(Some(Box::new(move |op| {
            let (drive, seen) = &mut *inside.borrow_mut();
            on_change(op, &dir, plan, limit, drive, seen)
        })));
        let result = work();
        set_hook(None);
        let (drive, seen) = Rc::try_unwrap(shared)
            .unwrap_or_else(|_| panic!("the hook is gone"))
            .into_inner();
        world.drive = drive;
        // The real file may now end within a block.
        let half = seen.hit && matches!(plan, Plan::Half(_));
        if !seen.dead && !half {
            world.drive.agrees_with(&self.dir);
        }
        match plan {
            Plan::Half(_) if half => {}
            Plan::Loss(_, pick) => world.drive.power_loss(pick),
            Plan::Fail(_, Some(pick)) if seen.hit => world.drive.reread(pick),
            _ => return (result, seen),
        }
        world.drive.put(&self.dir);
        (result, seen)
    }

    /// Opens the store. What is found must be the last confirmed save, or one
    /// that the world says may be there, whole.
    fn open(&self, world: &mut World, plan: Plan) -> (Option<Session>, Seen) {
        world.trace.push(format!("open, {plan:?}"));
        let (opened, seen) = self.run(world, plan, || {
            Storage::open(&self.root)
                .unwrap()
                .open_store(self.worker, self.store, 1)
        });
        let session = match opened {
            Ok(session) => {
                assert!(!seen.hit, "an error got lost\n{:#?}", world.trace);
                // After a loss the files are other ones.
                if matches!(plan, Plan::Loss(..)) {
                    return (None, seen);
                }
                Some(session)
            }
            Err(Error::Damaged { .. }) if world.may_refuse => None,
            Err(e) => {
                assert!(seen.hit && plan.fails_with(&e), "{e:?}\n{:#?}", world.trace);
                None
            }
        };
        if let Some(session) = &session {
            world.found(state(session));
            if seen.in_place > 0 {
                // The new log has only what was found, so nothing else comes back.
                world.maybe.clear();
            }
        }
        (session, seen)
    }

    fn save(
        &self,
        world: &mut World,
        session: &mut Session,
        (size, pages): Change<'_>,
        plan: Plan,
    ) -> Seen {
        world.trace.push(format!("save {size} {pages:?}, {plan:?}"));
        world.fill = world.fill % 250 + 1;
        let mut after = world.known.clone();
        after.0 += 1;
        after.1.resize(size as usize, 0);
        for no in pages {
            after.1[*no as usize - 1] = world.fill;
        }
        let page = [world.fill; BLOCK];
        let last = session.last();
        let (saved, seen) = self.run(world, plan, || {
            session.save(&Save {
                store: self.store,
                owner: 1,
                last,
                size,
                pages: pages.iter().map(|no| (*no, &page)).collect(),
            })
        });
        if saved.is_ok() {
            assert!(!seen.hit, "an error got lost\n{:#?}", world.trace);
            world.known = after;
            world.maybe.clear();
        } else {
            let expected = saved.as_ref().is_err_and(|e| plan.fails_with(e));
            assert!(seen.hit && expected, "{saved:?}\n{:#?}", world.trace);
            // The first write and flush of the log are those of the record, and the last
            // change is the one that went wrong. After a loss that one was made.
            let first = |what| seen.ops.iter().position(|op| op == what);
            let (write, flush, last) = (first("Write log"), first("Flush log"), seen.ops.len() - 1);
            let made = write.is_some_and(|w| w < last || matches!(plan, Plan::Loss(..)));
            if flush.is_some_and(|f| f < last) {
                // It is on the drive, so it has to be found.
                world.known = after;
                world.maybe.clear();
            } else if made {
                world.maybe.push(after);
            }
        }
        seen
    }

    /// Opens the store and saves, with nothing going wrong.
    fn go_on(&self, world: &mut World, change: Change<'_>) {
        let mut session = self.open(world, Plan::Nothing).0.unwrap();
        self.save(world, &mut session, change, Plan::Nothing);
        assert_eq!(state(&session), world.known, "{:#?}", world.trace);
    }

    fn start(&self, world: &World) -> World {
        world.drive.put(&self.dir);
        world.clone()
    }
}

impl World {
    fn found(&mut self, state: State) {
        if state == self.known {
            return;
        }
        assert!(
            self.maybe.contains(&state),
            "found {state:?}, known {:?}, maybe {:?}\n{:#?}",
            self.known,
            self.maybe,
            self.trace
        );
        self.known = state;
        self.maybe.clear();
    }
}

fn on_change(
    op: &Op<'_>,
    dir: &Path,
    plan: Plan,
    limit: usize,
    drive: &mut Drive,
    seen: &mut Seen,
) -> Answer {
    if seen.dead {
        return Answer::Fail;
    }
    let name = |path: &Path| {
        let ours = path.parent() == Some(dir);
        ["log", "log.new", "pages"]
            .into_iter()
            .find(|name| ours && path.ends_with(name))
    };
    let known = match *op {
        Op::Create(path)
        | Op::Remove(path)
        | Op::Write { path, .. }
        | Op::SetLen { path, .. }
        | Op::Flush(path)
        | Op::Rename { from: path, .. } => name(path),
        Op::FlushDir(path) => (path == dir).then_some("names"),
        Op::CreateDir(_) => None,
    };
    let flush = matches!(op, Op::Flush(_) | Op::FlushDir(_));
    let Some(name) = known else {
        return if flush { Answer::Skip } else { Answer::Go };
    };
    let now = seen.changes;
    seen.changes += 1;
    let kind = match op {
        Op::CreateDir(_) => "CreateDir",
        Op::Create(_) => "Create",
        Op::Remove(_) => "Remove",
        Op::Write { .. } => "Write",
        Op::SetLen { .. } => "SetLen",
        Op::Flush(_) => "Flush",
        Op::Rename { .. } => "Rename",
        Op::FlushDir(_) => "FlushDir",
    };
    seen.ops.push(format!("{kind} {name}"));
    seen.in_place += usize::from(name == "log" || name == "pages" || kind == "Rename");
    assert!(!(seen.new_log && name == "pages"), "{:?}", seen.ops);
    seen.new_log |= kind == "Create";
    if name == "pages" && matches!(op, Op::Write { .. }) {
        seen.copied = Some(now);
    }
    if matches!(plan, Plan::Fail(n, _) | Plan::Full(n) if n == now) {
        seen.hit = true;
        match op {
            Op::Flush(_) => drive.flush(name, false),
            Op::FlushDir(_) => drive.flush_names(false),
            _ => {}
        }
        return if plan == Plan::Full(now) {
            Answer::Full
        } else {
            Answer::Fail
        };
    }
    if plan == Plan::Half(now) {
        seen.hit = true;
        if let Op::Write { at, data, .. } = *op {
            drive.write_half(name, at as usize, data);
        }
        return Answer::Half;
    }
    let dies = matches!(plan, Plan::Loss(n, _) if n == now);
    if limit < usize::MAX {
        let mut after = drive.clone();
        match *op {
            Op::Write { at, data, .. } => after.write(name, at as usize, data),
            // A name takes room too, but only if there is none at all.
            Op::Create(_) if drive.room() == limit => {
                seen.hit = true;
                return Answer::Full;
            }
            _ => {}
        }
        if after.room() > limit {
            seen.hit = true;
            return Answer::Full;
        }
    }
    match *op {
        Op::Create(_) => {
            drive.files.push(Inode {
                blocks: Vec::new(),
                len: Doubt::new(0),
                room: BTreeSet::new(),
            });
            let new = drive.files.len() - 1;
            drive.set_name(name, Some(new));
        }
        Op::Remove(_) => drive.set_name(name, None),
        Op::Write { at, data, .. } => drive.write(name, at as usize, data),
        Op::SetLen { len, .. } => drive.set_len(name, len as usize / BLOCK),
        Op::Rename { .. } => {
            let file = drive.names[name].read;
            drive.set_name("log", file);
            drive.set_name(name, None);
        }
        Op::Flush(_) if !dies => drive.flush(name, true),
        Op::FlushDir(_) if !dies => {
            drive.flush_names(true);
            seen.new_log = false;
        }
        _ => {}
    }
    if dies {
        seen.hit = true;
        seen.dead = true;
        return Answer::Fail;
    }
    if flush {
        Answer::Skip
    } else {
        Answer::Go
    }
}

fn state(session: &Session) -> State {
    let fill = |no| {
        let mut page: Page = [0; PAGE_SIZE];
        session.read(no, &mut page).unwrap();
        // No save has a page of 255.
        if page == [page[0]; PAGE_SIZE] {
            page[0]
        } else {
            255
        }
    };
    (session.last(), (1..=session.size()).map(fill).collect())
}

/// The stores that the tests start from.
fn starts(place: &Place, empty: &World) -> Vec<(&'static str, World)> {
    let saves = |changes: &[Change<'_>]| {
        let mut world = place.start(empty);
        let mut session = place.open(&mut world, Plan::Nothing).0.unwrap();
        for change in changes {
            place.save(&mut world, &mut session, *change, Plan::Nothing);
        }
        world
    };
    let several: &[Change<'_>] = &[(4, &[1, 2, 3, 4]), (4, &[2]), (4, &[1, 3])];
    let one = saves(&several[..1]);
    let mut done = place.start(&one);
    place.open(&mut done, Plan::Nothing).0.unwrap();

    // One more save on a store with nothing to repair.
    let then = |change: Change<'_>| {
        let mut world = place.start(&done);
        place.go_on(&mut world, change);
        world
    };
    let damaged = |at: usize, world: &World| {
        let mut world = world.clone();
        world.drive.file("log").blocks[at / BLOCK] = Doubt::new(Rc::from([0xA5; BLOCK]));
        world
    };
    // Cannot be read, but is on the drive and can be there again later.
    let unreadable = |at: usize, world: &World| {
        let mut world = world.clone();
        let block = &mut world.drive.file("log").blocks[at / BLOCK];
        block.read = Rc::from([0xA5; BLOCK]);
        block.drive.insert(0, Rc::clone(&block.read));
        block.comes_back = true;
        world
    };
    let mut unconfirmed = place.start(&done);
    let mut session = place.open(&mut unconfirmed, Plan::Nothing).0.unwrap();
    let change = (6, &[1, 5, 6][..]);
    let seen = place.save(
        &mut unconfirmed.clone(),
        &mut session,
        change,
        Plan::Nothing,
    );
    // The flush of the record.
    let last = seen.ops.iter().rposition(|op| op == "Flush log").unwrap();
    drop(session);
    let mut unconfirmed = place.start(&done);
    let mut session = place.open(&mut unconfirmed, Plan::Nothing).0.unwrap();
    let plan = Plan::Fail(last, Some(Pick::Mixed));
    assert!(place.save(&mut unconfirmed, &mut session, change, plan).hit);
    drop(session);

    // A large save whose mark was not written any more, so the log did not start over.
    let large: Vec<u32> = (1..=20).collect();
    let mut larger = place.start(&done);
    let mut session = place.open(&mut larger, Plan::Nothing).0.unwrap();
    let mut whole = larger.clone();
    let seen = place.save(&mut whole, &mut session, (20, &large), Plan::Nothing);
    let mut writes = (0..seen.ops.len()).filter(|i| seen.ops[*i] == "Write log");
    let mark = writes.nth(1).unwrap();
    drop(session);
    let mut larger = place.start(&larger);
    let mut session = place.open(&mut larger, Plan::Nothing).0.unwrap();
    let plan = Plan::Fail(mark, None);
    place.save(&mut larger, &mut session, (20, &large), plan);
    drop(session);
    assert_eq!(larger.known, whole.known);
    // The front and 16 blocks are what the log may keep.
    assert!(larger.drive.file("log").len.read > FRONT / BLOCK + 16);
    let seen = place.open(&mut place.start(&larger), Plan::Nothing).1;
    let renamed = seen.ops.iter().position(|op| op == "Rename log.new");
    let after = &seen.ops[renamed.unwrap()..];
    let times = |what| after.iter().filter(|op| *op == what).count();
    // Two slots and the sign.
    assert!(
        times("Write pages") > 0 && times("Write log") == 3,
        "{after:?}"
    );

    let full: Vec<Change<'_>> = (0..8).map(|_| (3, &[2][..])).collect();
    vec![
        ("empty", empty.clone()),
        ("nothing to repair", done.clone()),
        ("one", one.clone()),
        ("several", saves(several)),
        ("behind a mark", then((4, &[4]))),
        ("grows", then((9, &[2, 9]))),
        ("shrinks", then((2, &[2]))),
        (
            "shrinks and grows",
            saves(&[(6, &[1, 2, 3, 4, 5, 6]), (2, &[1]), (5, &[2, 4])]),
        ),
        ("full", saves(&full)),
        ("started over", then((20, &large))),
        ("larger than the log", larger),
        ("first slot damaged", damaged(BLOCK, &then((4, &[1, 2])))),
        ("second slot damaged", damaged(2 * BLOCK, &one)),
        ("no sign", damaged(DONE, &then((3, &[2])))),
        ("not confirmed", unconfirmed),
        ("sign may come back", unreadable(DONE, &then((3, &[2])))),
        ("slot may come back", unreadable(BLOCK, &then((4, &[1])))),
    ]
}

/// Runs `test` for every start, four at a time.
fn from_every_start(name: &str, test: impl Fn(&Place, &str, &World) + Sync) {
    std::thread::scope(|scope| {
        for part in 0..4 {
            let test = &test;
            scope.spawn(move || {
                let (place, empty) = Place::new(&format!("{name}-{part}"));
                for (start, world) in starts(&place, &empty).iter().skip(part).step_by(4) {
                    test(&place, start, world);
                }
            });
        }
    });
}

/// After everything that went wrong: the store opens, takes a save, and keeps it
/// through one more power loss.
fn still_works(place: &Place, world: &mut World, rng: &mut Rng) {
    let changes: [Change<'_>; 3] = [(4, &[1, 4]), (12, &[1, 12]), (1, &[1])];
    place.go_on(world, changes[rng.below(3)]);
    world.trace.push("power loss".into());
    world.drive.power_loss(PICKS[rng.below(4)]);
    world.drive.put(&place.dir);
    place.open(world, Plan::Nothing).0.unwrap();
}

impl Plan {
    fn fails_with(self, error: &Error) -> bool {
        match error {
            Error::DiskFull => matches!(self, Self::Full(_) | Self::Room(_)),
            Error::Io(e) => {
                e.to_string() == "injected fault" && !matches!(self, Self::Full(_) | Self::Room(_))
            }
            _ => false,
        }
    }
}

fn plans(change: usize) -> [Plan; 9] {
    let loss = |pick| Plan::Loss(change, pick);
    let fail = |pick| Plan::Fail(change, pick);
    [
        loss(Pick::Old),
        loss(Pick::New),
        loss(Pick::Garbage),
        loss(Pick::Mixed),
        fail(None),
        fail(Some(Pick::Old)),
        fail(Some(Pick::Mixed)),
        Plan::Half(change),
        Plan::Full(change),
    ]
}

/// Finds the stopping points itself: each change that an opening makes to `log`,
/// `log.new`, `pages` and the names in the store's directory, each in every way of
/// [`plans`]; then the same for the opening after it, then one of a third. One place
/// behind the last change is tried too, where the opening is not stopped. Of the
/// second ones it takes every 216th, from a place that a fixed seed picks for each
/// first one. OPENING_STEP=1 takes them all; so do nine runs with OPENING_STEP=9 and
/// OPENING_FROM=0 to 8. The seed also picks the third one and what a power loss leaves.
/// Every kind of change must come up as a third one.
#[test]
fn an_opening_stopped_anywhere_keeps_every_confirmed_save() {
    let step = std::env::var("OPENING_STEP").map_or(216, |step| step.parse().unwrap());
    let from = std::env::var("OPENING_FROM").map(|from| from.parse().unwrap());
    // Otherwise some second ones would be left out without a word.
    assert!(step > 0 && from.as_ref().map_or(true, |from| *from < step));
    let thirds = Mutex::new(BTreeMap::new());
    from_every_start("stops", |place, name, start| {
        let seed = name.len() as u64;
        println!("{name}: seed {seed}");
        let mut rng = Rng(seed);
        let count = |world: &World| {
            let mut world = place.start(world);
            place.open(&mut world, Plan::Nothing).1.changes
        };
        let (mut tried, changes) = (0, count(start));
        for (i, first) in (0..=changes).flat_map(|i| plans(i).map(|plan| (i, plan))) {
            let mut once = place.start(start);
            let hit = place.open(&mut once, first).1.hit;
            assert_eq!(hit, i < changes, "{name}, {first:?}");
            still_works(place, &mut place.start(&once), &mut rng);
            let changes = count(&once);
            let from = from.clone().unwrap_or_else(|_| rng.below(step));
            let seconds = (0..=changes).flat_map(|i| plans(i).map(|plan| (i, plan)));
            for (i, second) in seconds.skip(from).step_by(step) {
                let mut world = place.start(&once);
                let hit = place.open(&mut world, second).1.hit;
                assert_eq!(hit, i < changes, "{name}, {first:?}, {second:?}");
                let changes = count(&world);
                let third = rng.below(changes + 1);
                world.drive.put(&place.dir);
                let plan = plans(third)[rng.below(9)];
                let seen = place.open(&mut world, plan).1;
                assert_eq!(
                    seen.hit,
                    third < changes,
                    "{name}, {first:?}, {second:?}, {plan:?}"
                );
                if seen.hit {
                    let mut thirds = thirds.lock().unwrap();
                    *thirds.entry(seen.ops[third].clone()).or_insert(0) += 1;
                }
                still_works(place, &mut world, &mut rng);
                tried += 1;
            }
        }
        println!("{name}: {changes} changes, {tried} ways tried");
        assert!(tried > 0, "{name}: no second opening was tried");
    });
    let thirds = thirds.into_inner().unwrap();
    println!("stopped in a third opening: {thirds:?}");
    for kind in [
        "Create", "Remove", "Write", "SetLen", "Flush", "Rename", "FlushDir",
    ] {
        let hit = thirds.keys().any(|op| op.split(' ').next() == Some(kind));
        assert!(hit, "no third opening was stopped at {kind}");
    }
}

/// Long lives, drawn from a seed: saves, openings and planned errors in between.
#[test]
fn a_store_keeps_every_confirmed_save_whatever_happens() {
    // Set OPENING_SEED to the number of a failed run to see it again.
    let seed = std::env::var("OPENING_SEED").map_or_else(
        |_| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64
        },
        |seed| seed.parse().unwrap(),
    );
    println!("seed {seed}");
    std::thread::scope(|scope| {
        for part in 0..4 {
            scope.spawn(move || {
                let mut rng = Rng(seed.wrapping_add(part));
                let (place, empty) = Place::new(&format!("life-{part}"));
                for _ in 0..60 {
                    let mut world = place.start(&empty);
                    world.drive.rng = Rng(rng.next());
                    for _ in 0..25 {
                        live(&place, &mut world, &mut rng);
                    }
                    still_works(&place, &mut world, &mut rng);
                }
            });
        }
    });
}

/// One opening and up to five saves. About every second time something is planned to
/// go wrong, at a change that may not come.
fn live(place: &Place, world: &mut World, rng: &mut Rng) {
    let plan = |rng: &mut Rng, most: usize| {
        if rng.below(2) == 0 {
            return Plan::Nothing;
        }
        let change = rng.below(most);
        plans(change)[rng.below(9)]
    };
    let Some(mut session) = place.open(world, plan(rng, 30)).0 else {
        return;
    };
    for _ in 0..rng.below(6) {
        let most = if rng.below(8) == 0 { 24 } else { 6 };
        let size = 1 + rng.below(most) as u32;
        let some = 1 + rng.below(size as usize);
        let pages: BTreeSet<u32> = (0..some)
            .map(|_| 1 + rng.below(size as usize) as u32)
            .collect();
        let pages: Vec<u32> = pages.into_iter().collect();
        let plan = plan(rng, 12);
        let seen = place.save(world, &mut session, (size, &pages), plan);
        // After a loss, also one after the last change, the files are other ones.
        if seen.hit || matches!(plan, Plan::Loss(..)) {
            return;
        }
        assert_eq!(state(&session), world.known, "{:#?}", world.trace);
    }
}

/// Each number of blocks that is too few: the error says so, up to three times in a
/// row (a try may use what the one before it got), nothing adds up, and with room the
/// store is as it was. Blocks as the model counts them; a file system needs its own too.
#[test]
fn a_full_disk_while_opening_costs_nothing_and_takes_no_more_room() {
    from_every_start("full", |place, name, start| {
        let mut world = place.start(start);
        let (session, seen) = place.open(&mut world, Plan::Nothing);
        let (expected, clean) = (state(&session.unwrap()), seen.in_place == 0);
        // Blocks of `pages` that were holes, and of the saves in the log.
        let pages = expected.1.len();
        let mut log = start.clone();
        let log = log.drive.file("log").len.read - FRONT / BLOCK;
        let most = 5 + log + pages;
        for room in 0.. {
            assert!(room <= most, "{name}: does not open with {most} blocks");
            let mut world = place.start(start);
            let before = world.drive.room();
            let mut opened = false;
            for _ in 0..3 {
                let free = (before + room).saturating_sub(world.drive.room());
                if let Some(session) = place.open(&mut world, Plan::Room(free)).0 {
                    assert_eq!(state(&session), expected, "{name}, room {room}");
                    opened = true;
                    break;
                }
                assert!(world.drive.names["log.new"].read.is_none());
                assert!(world.drive.room() <= before + pages.min(room));
            }
            if opened {
                println!("{name}: opens with {room} blocks");
                assert!(if clean { room == 0 } else { room >= 4 });
                break;
            }
            let session = place.open(&mut world, Plan::Nothing).0.unwrap();
            assert_eq!(state(&session), expected, "{name}, room {room}");
        }
    });
}

/// Also a flush or a rename can find the disk full. Three openings in a row fail at
/// the change with the same number, if they get that far, then there is room.
#[test]
fn a_full_disk_at_any_change_costs_nothing() {
    from_every_start("full-at", |place, name, start| {
        let mut world = place.start(start);
        let before = world.drive.room();
        let (session, seen) = place.open(&mut world, Plan::Nothing);
        let expected = state(&session.unwrap());
        let pages = expected.1.len();
        let log = start.clone().drive.file("log").len.read;
        assert!(seen.changes >= 2);
        for change in 0..seen.changes {
            let mut world = place.start(start);
            for time in 0..3 {
                let (session, seen) = place.open(&mut world, Plan::Full(change));
                assert!(seen.hit || time > 0, "{name}, change {change}");
                assert_eq!(session.is_none(), seen.hit, "{name}, change {change}");
                if let Some(session) = &session {
                    assert_eq!(state(session), expected, "{name}, change {change}");
                }
                assert!(world.drive.names["log.new"].read.is_none());
                assert!(world.drive.room() <= before + log + 5 + pages);
            }
            let session = place.open(&mut world, Plan::Nothing).0.unwrap();
            assert_eq!(state(&session), expected, "{name}, change {change}");
        }
    });
}

/// Two openings fail, each at any change, and no power is lost between them. So
/// what the first one could not flush, like the new name of the log, may come back
/// after the second one.
#[test]
fn a_change_that_comes_back_after_two_failed_openings_costs_nothing() {
    let (place, mut world) = Place::new("back");
    place.go_on(&mut world, (3, &[1, 2, 3]));
    place.go_on(&mut world, (3, &[1, 2]));
    let mut rng = Rng(1);
    let mut look = place.start(&world);
    let changes = place.open(&mut look, Plan::Nothing).1.changes;
    let mut came_back = 0;
    for first in 0..changes {
        let mut once = place.start(&world);
        let plan = Plan::Fail(first, Some(Pick::Old));
        assert!(place.open(&mut once, plan).1.hit);
        let mut look = place.start(&once);
        let changes = place.open(&mut look, Plan::Nothing).1.changes;
        for second in 0..changes {
            for pick in [Pick::Old, Pick::New] {
                let mut twice = place.start(&once);
                let plan = Plan::Fail(second, Some(pick));
                assert!(place.open(&mut twice, plan).1.hit);
                for loss in PICKS {
                    let mut cut = twice.clone();
                    cut.trace.push(format!("power loss, {loss:?}"));
                    cut.drive.power_loss(loss);
                    // The log of the first opening, which the second one did not find.
                    let log = &once.drive.names["log"];
                    let of_first = log.drive.last().unwrap();
                    came_back += u32::from(
                        *of_first != log.read && *of_first == cut.drive.names["log"].read,
                    );
                    let mut cut = place.start(&cut);
                    still_works(&place, &mut cut, &mut rng);
                }
                let mut twice = place.start(&twice);
                still_works(&place, &mut twice, &mut rng);
            }
        }
    }
    assert!(came_back > 0);
}

/// Neither `log` nor `pages` is written, and a left-over `log.new` is removed.
#[test]
fn a_store_with_nothing_to_repair_is_not_written() {
    let (place, empty) = Place::new("read");
    let mut worlds: Vec<World> = starts(&place, &empty).into_iter().map(|s| s.1).collect();
    for world in &mut worlds {
        world.drive.put(&place.dir);
        place.open(world, Plan::Nothing).0.unwrap();
        let left_over = place.dir.join("log.new");
        fs::write(&left_over, "left over").unwrap();
        let (session, seen) = place.open(world, Plan::Nothing);
        session.unwrap();
        assert!(!left_over.exists());
        // The owner's folder is flushed and a left-over `log.new` removed.
        assert_eq!(seen.ops, ["FlushDir names", "Remove log.new"]);
    }
}

/// Cuts the power at each change of an opening, `times` openings in a row, and looks at
/// the store after each. What was not flushed is all old, all new or, where
/// the model allows them, random bytes.
fn cut_openings(place: &Place, start: &World, times: usize) {
    let mut look = place.start(start);
    let changes = place.open(&mut look, Plan::Nothing).1.changes;
    for change in 0..changes {
        for pick in [Pick::Garbage, Pick::Old, Pick::New] {
            let mut world = place.start(start);
            assert!(place.open(&mut world, Plan::Loss(change, pick)).1.hit);
            let opens = place.open(&mut world.clone(), Plan::Nothing).0.is_some();
            assert!(opens || world.may_refuse);
            if times > 1 {
                cut_openings(place, &world, times - 1);
            }
        }
    }
}

/// A last save that is written again over itself can be lost.
#[test]
fn a_power_loss_while_opening_does_not_lose_the_last_save() {
    let (place, mut world) = Place::new("last-save");
    place.go_on(&mut world, (3, &[1, 2, 3]));
    place.go_on(&mut world, (3, &[1, 2]));
    cut_openings(&place, &world, 1);
}

/// The only good slot must not be written again in place.
#[test]
fn a_power_loss_while_opening_next_to_a_damaged_slot_does_not_refuse_the_store() {
    let (place, mut world) = Place::new("slot");
    place.go_on(&mut world, (3, &[1, 2, 3]));
    for slot in [1, 2] {
        let mut world = world.clone();
        world.drive.file("log").blocks[slot] = Doubt::new(Rc::from([0xA5; BLOCK]));
        cut_openings(&place, &world, 1);
    }
}

/// If opening wrote over both, the first one could damage the last save and the
/// second one the save before it, whose pages are all in `pages` by then.
#[test]
fn two_power_losses_while_opening_do_not_mix_the_last_two_saves() {
    let (place, mut world, all) = large_save("two-saves");
    let mut session = place.open(&mut world, Plan::Nothing).0.unwrap();
    let mut older = vec![world.known.clone()];
    for pages in [&[3][..], &[1, 2], &[3]] {
        place.save(&mut world, &mut session, (all, pages), Plan::Nothing);
        older.push(world.known.clone());
    }
    drop(session);
    no_mix(&place, &world, older);
}

/// An opening is stopped while it copies the last save to `pages`. If the next ones
/// wrote over the log, the first power loss could damage the mark, the second one the
/// save before it.
#[test]
fn two_power_losses_while_opening_do_not_mix_a_save_behind_a_mark() {
    let (place, mut world, all) = large_save("mark");
    let older = world.known.clone();
    place.go_on(&mut world, (all, &[1, 2]));
    let copied = place.open(&mut place.start(&world), Plan::Nothing).1.copied;
    let mut world = place.start(&world);
    place.open(&mut world, Plan::Loss(copied.unwrap(), Pick::New));
    no_mix(&place, &world, vec![older]);
}

/// First only a mix fails: an older save as a whole or an error is no mix. Then
/// those fail too.
fn no_mix(place: &Place, start: &World, older: Vec<State>) {
    let lenient = World {
        maybe: older,
        may_refuse: true,
        ..start.clone()
    };
    cut_openings(place, &lenient, 2);
    cut_openings(place, start, 2);
}

/// A store whose one save was larger than the log, so the log no longer has it and
/// opening cannot put its pages back.
fn large_save(name: &str) -> (Place, World, u32) {
    let (place, mut world) = Place::new(name);
    let pages: Vec<u32> = (1..=20).collect();
    place.go_on(&mut world, (20, &pages));
    (place, world, 20)
}

/// The flush of a save fails. Its record cannot be read any more, the length it
/// gave the log can, but only the old one is on disk.
#[test]
fn a_length_that_never_reached_the_disk_does_not_cost_the_next_save() {
    let (place, mut world) = Place::new("length");
    place.go_on(&mut world, (3, &[1, 2, 3]));
    let mut session = place.open(&mut world, Plan::Nothing).0.unwrap();
    // The length, the write, the flush.
    let seen = place.save(&mut world, &mut session, (3, &[1, 2]), Plan::Fail(2, None));
    assert!(seen.hit && seen.ops[2] == "Flush log");
    drop(session);
    let records = FRONT / BLOCK;
    for block in &mut world.drive.file("log").blocks[records..] {
        block.pick(Pick::Old, &mut Rng(0));
    }
    let log = world.drive.file("log");
    assert!(log.len.drive.len() > 1 && log.len.read > log.len.drive[0]);
    world.drive.put(&place.dir);

    let (session, seen) = place.open(&mut world, Plan::Nothing);
    assert_eq!((session.as_ref().unwrap().last(), seen.in_place), (1, 0));
    let change = (3, &[2][..]);
    place.save(&mut world, &mut session.unwrap(), change, Plan::Nothing);
    world.drive.power_loss(Pick::Old);
    world.drive.put(&place.dir);
    let session = place.open(&mut world, Plan::Nothing).0.unwrap();
    assert_eq!(session.last(), 2);
}
