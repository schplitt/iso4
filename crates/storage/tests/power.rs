//! What a power loss can leave behind. Every change on disk is recorded; for
//! many moments the test builds directories that a disk could hold if the power
//! went out right then, and opens them.
//!
//! The model: a flushed change is there. Any other may be there, be missing, or
//! be there in part. A flush that fails writes some or none of what it should
//! have written; what is missing then never comes back, though the running process
//! still reads it. A failed flush of a directory is tried both ways: all changed names
//! are there, or none ever is. A rename is one step. The model in `opening.rs` also
//! has changes that come back later.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::hash::{BuildHasher as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{check, in_four_parts, life, Known, TempDir};
use iso4_storage::faults::{set_hook, Answer, Op};
use iso4_storage::Storage;

/// SplitMix64.
struct Rng(u64);

impl Rng {
    /// Seeded anew each time; the seed is printed for a failed test.
    fn new() -> Self {
        let seed = std::hash::RandomState::new().build_hasher().finish();
        println!("seed {seed:#x}");
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Pieces of a write that survive on their own: half a page.
const PIECE: usize = 2048;
/// Where the two slots lie in the log, behind its head.
const SLOTS: [u64; 2] = [4096, 2 * 4096];

enum Event {
    CreateDir(PathBuf),
    Create(PathBuf),
    Remove(PathBuf),
    Change(PathBuf, Change),
    /// Whether it worked.
    Flush(PathBuf, bool),
    Rename(PathBuf, PathBuf),
    FlushDir(PathBuf, bool),
    Told(Known),
}

#[derive(Clone)]
enum Change {
    Write(u64, Rc<[u8]>),
    SetLen(u64),
}

impl Change {
    fn apply(&self, to: &mut Vec<u8>) {
        match self {
            Self::Write(at, data) => {
                let end = *at as usize + data.len();
                to.resize(to.len().max(end), 0);
                to[*at as usize..end].copy_from_slice(data);
            }
            Self::SetLen(len) => to.resize(*len as usize, 0),
        }
    }

    fn apply_some(&self, to: &mut Vec<u8>, rng: &mut Rng) {
        match self {
            Self::Write(at, data) => {
                for (i, piece) in data.chunks(PIECE).enumerate() {
                    // Whole, not at all, or torn near its start, where the
                    // heads are.
                    let len = match rng.below(4) {
                        0 => piece.len(),
                        1 => continue,
                        _ => piece.len().min(rng.below(128) as usize),
                    };
                    // A write of no bytes makes no file longer.
                    if len > 0 {
                        Self::Write(at + (i * PIECE) as u64, piece[..len].into()).apply(to);
                    }
                }
            }
            Self::SetLen(_) if rng.below(2) == 0 => self.apply(to),
            Self::SetLen(_) => {}
        }
    }
}

/// How much of what was not flushed is there.
#[derive(Clone, Copy, Debug)]
enum Keep {
    Nothing,
    Everything,
    Some,
}

#[derive(Default)]
struct FileState {
    flushed: Vec<u8>,
    pending: Vec<Change>,
}

#[derive(Clone)]
enum Entry {
    Dir,
    /// An index into the files.
    File(usize),
    Gone,
}

/// The disk after some of the events.
#[derive(Default)]
struct Disk {
    /// Whether the names reach the disk although the flush of their directory failed.
    names_kept: bool,
    files: Vec<FileState>,
    /// The names as the running process sees them.
    names: BTreeMap<PathBuf, usize>,
    flushed: BTreeMap<PathBuf, Entry>,
    /// Changed names in order; a rename is one step.
    pending: Vec<Vec<(PathBuf, Entry)>>,
}

impl Disk {
    fn apply(&mut self, event: &Event, rng: &mut Rng) {
        match event {
            Event::CreateDir(path) => self.pending.push(vec![(path.clone(), Entry::Dir)]),
            Event::Create(path) => {
                let file = self.files.len();
                self.files.push(FileState::default());
                self.names.insert(path.clone(), file);
                self.pending.push(vec![(path.clone(), Entry::File(file))]);
            }
            Event::Remove(path) => {
                self.names.remove(path);
                self.pending.push(vec![(path.clone(), Entry::Gone)]);
            }
            Event::Change(path, change) => {
                self.files[self.names[path]].pending.push(change.clone());
            }
            Event::Flush(path, worked) => {
                let file = &mut self.files[self.names[path]];
                let some = !worked && rng.below(2) == 0;
                for change in file.pending.drain(..) {
                    if *worked {
                        change.apply(&mut file.flushed);
                    } else if some {
                        change.apply_some(&mut file.flushed, rng);
                    }
                }
            }
            Event::Rename(from, to) => {
                let file = self.names.remove(from).unwrap();
                self.names.insert(to.clone(), file);
                self.pending.push(vec![
                    (from.clone(), Entry::Gone),
                    (to.clone(), Entry::File(file)),
                ]);
            }
            Event::Told(_) => {}
            // After a failed one a later one does nothing for these names.
            Event::FlushDir(path, worked) => {
                let there = *worked || self.names_kept;
                let flushed = &mut self.flushed;
                self.pending.retain(|step| {
                    let here = step[0].0.parent() == Some(path);
                    if here && there {
                        flushed.extend(step.iter().cloned());
                    }
                    !here
                });
            }
        }
    }

    /// Writes the directory a power loss could leave now.
    fn build(&self, from: &Path, to: &Path, keep: Keep, rng: &mut Rng) {
        let mut names = self.flushed.clone();
        let steps = match keep {
            Keep::Nothing => 0,
            Keep::Everything => self.pending.len(),
            Keep::Some => rng.below(self.pending.len() as u64 + 1) as usize,
        };
        names.extend(self.pending[..steps].iter().flatten().cloned());
        // Parents sort before what is in them.
        for (path, entry) in names {
            let path = to.join(path.strip_prefix(from).unwrap());
            if !path.parent().unwrap().exists() {
                continue;
            }
            let file = match entry {
                Entry::Gone => continue,
                Entry::Dir => {
                    fs::create_dir(path).unwrap();
                    continue;
                }
                Entry::File(file) => &self.files[file],
            };
            let mut bytes = file.flushed.clone();
            for change in &file.pending {
                match keep {
                    Keep::Nothing => {}
                    Keep::Everything => change.apply(&mut bytes),
                    Keep::Some => change.apply_some(&mut bytes, rng),
                }
            }
            fs::write(path, bytes).unwrap();
        }
    }
}

/// A store's life with all its changes. The flush with number `failing` fails;
/// then the store is opened again and saves more.
fn record(dir: &TempDir, failing: Option<usize>) -> Vec<Event> {
    let events = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&events);
    let mut flushes = 0;
    set_hook(Some(Box::new(move |op| {
        let mut worked = true;
        if matches!(op, Op::Flush(_) | Op::FlushDir(_)) {
            worked = failing != Some(flushes);
            flushes += 1;
        }
        seen.borrow_mut().push(match *op {
            Op::CreateDir(path) => {
                // Opening a data directory again tries to create it.
                if path.exists() {
                    return Answer::Go;
                }
                Event::CreateDir(path.into())
            }
            Op::Create(path) => Event::Create(path.into()),
            Op::Remove(path) => {
                if !path.exists() {
                    return Answer::Go;
                }
                Event::Remove(path.into())
            }
            Op::Write { path, at, data } => {
                Event::Change(path.into(), Change::Write(at, data.into()))
            }
            Op::SetLen { path, len } => Event::Change(path.into(), Change::SetLen(len)),
            Op::Flush(path) => Event::Flush(path.into(), worked),
            Op::Rename { from, to } => Event::Rename(from.into(), to.into()),
            Op::FlushDir(path) => Event::FlushDir(path.into(), worked),
        });
        if worked {
            Answer::Skip
        } else {
            Answer::Fail
        }
    })));
    let mut told = |known| events.borrow_mut().push(Event::Told(known));
    let mut known = Known::default();
    let mut storage = None;
    let result = Storage::open(&dir.0).and_then(|s| life(storage.insert(s), &mut known, &mut told));
    assert_eq!(result.is_err(), failing.is_some(), "{result:?}");
    if let Err(e) = &result {
        assert!(e.to_string().contains("injected fault"), "{e}");
    }
    if failing.is_some() {
        let storage = storage.unwrap_or_else(|| Storage::open(&dir.0).unwrap());
        // A deletion fails after its rename only at the flush of the directory.
        // Then the store may come back, though it was refused as deleted since.
        let unsure = known.deleting;
        check(&storage, &mut known, &mut |mut now| {
            now.deleted &= !unsure;
            told(now);
        });
    }
    set_hook(None);
    events.take()
}

/// The moments for a power loss: before each change on disk but the first, and the
/// end.
fn moments(events: &[Event]) -> Vec<usize> {
    (1..=events.len())
        .filter(|i| !matches!(events.get(*i), Some(Event::Told(_))))
        .collect()
}

/// Flushes for real do nothing for these tests but take time: the model says
/// what a flush keeps.
fn skip_flushes() {
    set_hook(Some(Box::new(|_| Answer::Skip)));
}

/// Cuts the power at each of `moments` and checks what is left.
fn cut(
    events: &[Event],
    from: &Path,
    moments: &[usize],
    keeps: &[Keep],
    names_kept: bool,
    rng: &mut Rng,
) {
    skip_flushes();
    let mut disk = Disk {
        names_kept,
        ..Disk::default()
    };
    let mut known = Known::default();
    let mut done = 0;
    for moment in moments {
        for event in &events[done..*moment] {
            disk.apply(event, rng);
            if let Event::Told(now) = event {
                known = *now;
            }
        }
        done = *moment;
        for keep in keeps {
            println!(
                "{:?} power loss after event {moment}, unflushed: {keep:?}, names kept: {names_kept}, {known:?}",
                std::thread::current().id()
            );
            let dir = TempDir::new("cut");
            disk.build(from, &dir.0, *keep, rng);
            let storage = Storage::open(&dir.0).unwrap();
            check(&storage, &mut known.clone(), &mut |_| ());
        }
    }
}

#[test]
fn a_power_loss_at_any_moment_loses_nothing_confirmed() {
    let seed = Rng::new().0;
    in_four_parts(|part| {
        let mut rng = Rng(seed.wrapping_add(part as u64));
        let dir = TempDir::new("power");
        let events = record(&dir, None);
        let moments = moments(&events);
        assert!(moments.len() > 4);
        let mine: Vec<usize> = moments.iter().copied().skip(part).step_by(4).collect();
        let keeps = [Keep::Nothing, Keep::Everything, Keep::Some, Keep::Some];
        cut(&events, &dir.0, &mine, &keeps, true, &mut rng);
    });
}

#[test]
fn a_power_loss_after_a_failed_flush_loses_nothing_confirmed() {
    let seed = Rng::new().0;
    let flushes = record(&TempDir::new("trap"), None)
        .iter()
        .filter(|e| matches!(e, Event::Flush(..) | Event::FlushDir(..)))
        .count();
    assert!(flushes > 0);
    let between = AtomicUsize::new(0);
    in_four_parts(|part| {
        for failing in (part..flushes).step_by(4) {
            let mut rng = Rng(seed.wrapping_add(failing as u64));
            println!("flush {failing} fails");
            let dir = TempDir::new("trap");
            let events = record(&dir, Some(failing));
            let failed = events
                .iter()
                .position(|e| matches!(e, Event::Flush(_, false) | Event::FlushDir(_, false)))
                .unwrap();
            // Of the first 25 moments after the failure those right before a flush, four
            // of them at random or all after a lost slot, then the end.
            let mut moments = moments(&events);
            moments.retain(|m| *m > failed);
            let last = moments.pop().unwrap();
            moments.truncate(25);
            moments.retain(|m| matches!(events[*m], Event::Flush(..) | Event::FlushDir(..)));
            let mut keeps = vec![Keep::Nothing, Keep::Everything, Keep::Some, Keep::Some];
            let slot_lost = matches!(
                &events[failed - 1],
                Event::Change(path, Change::Write(at, _)) if path.ends_with("log") && SLOTS.contains(at)
            );
            if slot_lost {
                // Few flushes are of a slot, and few tears hit one.
                keeps.extend([Keep::Some; 10]);
            } else {
                while moments.len() > 4 {
                    moments.remove(rng.below(moments.len() as u64) as usize);
                }
            }
            between.fetch_add(moments.len(), Ordering::Relaxed);
            moments.push(last);
            cut(&events, &dir.0, &moments, &keeps, true, &mut rng);
            if matches!(events[failed], Event::FlushDir(..)) {
                cut(&events, &dir.0, &moments, &keeps, false, &mut rng);
            }
        }
    });
    let between = between.into_inner();
    println!("{flushes} failed flushes, {between} moments after them");
    assert!(between > flushes);
}
