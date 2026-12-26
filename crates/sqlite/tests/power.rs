//! What a power loss can leave behind. Every change on disk is recorded; for
//! many moments the test builds directories that a disk could hold if the power
//! went out right then, and opens them.
//!
//! The model: a flushed change is there. Any other may be there, be missing, or
//! be there in part. A flush that fails loses what it should have written,
//! though the running process still reads it.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use common::{check, in_four_parts, life, Known, Rng, TempDir};
use iso4_storage::faults::{set_hook, Answer, Op};
use iso4_storage::Storage;

/// Pieces of a write that survive on their own: half a page.
const PIECE: usize = 2048;
/// Where the records start in the log, behind its head and two slots.
const RECORDS: u64 = 3 * 4096;

enum Event {
    CreateDir(PathBuf),
    Create(PathBuf),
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
                    Self::Write(at + (i * PIECE) as u64, piece[..len].into()).apply(to);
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
                if let Some(file) = self.names.get(path) {
                    self.files[*file].pending.push(Change::SetLen(0));
                } else {
                    let file = self.files.len();
                    self.files.push(FileState::default());
                    self.names.insert(path.clone(), file);
                    self.pending.push(vec![(path.clone(), Entry::File(file))]);
                }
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
            // A failed one leaves the names pending.
            Event::FlushDir(_, false) | Event::Told(_) => {}
            Event::FlushDir(path, true) => {
                let flushed = &mut self.flushed;
                self.pending.retain(|step| {
                    let here = step[0].0.parent() == Some(path);
                    if here {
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
    let result = Storage::open(&dir.0)
        .map_err(|e| e.to_string())
        .and_then(|s| life(storage.insert(s), &mut known, &mut told));
    assert_eq!(result.is_err(), failing.is_some(), "{result:?}");
    if failing.is_some() {
        let storage = storage.unwrap_or_else(|| Storage::open(&dir.0).unwrap());
        check(&storage, &mut known, &mut told);
    }
    set_hook(None);
    events.take()
}

/// The moments for a power loss: before each change on disk, and the end.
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
fn cut(events: &[Event], from: &Path, moments: &[usize], keeps: &[Keep], rng: &mut Rng) {
    skip_flushes();
    let mut disk = Disk::default();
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
                "{:?} power loss after event {moment}, unflushed: {keep:?}, {known:?}",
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
        let mut rng = Rng(seed + part as u64);
        let dir = TempDir::new("power");
        let events = record(&dir, None);
        let moments = moments(&events);
        let mine: Vec<usize> = moments.iter().copied().skip(part).step_by(4).collect();
        let keeps = [Keep::Nothing, Keep::Everything, Keep::Some, Keep::Some];
        cut(&events, &dir.0, &mine, &keeps, &mut rng);
    });
}

#[test]
fn a_power_loss_after_a_failed_flush_loses_nothing_confirmed() {
    let seed = Rng::new().0;
    let flushes = record(&TempDir::new("trap"), None)
        .iter()
        .filter(|e| matches!(e, Event::Flush(..) | Event::FlushDir(..)))
        .count();
    in_four_parts(|part| {
        for failing in (part..flushes).step_by(4) {
            let mut rng = Rng(seed + failing as u64);
            println!("flush {failing} fails");
            let dir = TempDir::new("trap");
            let events = record(&dir, Some(failing));
            let failed = events
                .iter()
                .position(|e| matches!(e, Event::Flush(_, false) | Event::FlushDir(_, false)))
                .unwrap();
            // Up to four moments right before a flush while the store is opened
            // again, then the end.
            let mut moments = moments(&events);
            moments.retain(|m| *m > failed);
            let last = moments.pop().unwrap();
            moments.truncate(25);
            moments.retain(|m| matches!(events[*m], Event::Flush(..) | Event::FlushDir(..)));
            let mut keeps = vec![Keep::Nothing, Keep::Some, Keep::Some];
            let slot_lost = matches!(
                &events[failed - 1],
                Event::Change(path, Change::Write(at, _)) if path.ends_with("log") && *at < RECORDS
            );
            if slot_lost {
                // Few flushes are of a slot, and few tears hit one.
                keeps.extend([Keep::Some; 10]);
            } else {
                while moments.len() > 4 {
                    moments.remove(rng.below(moments.len() as u64) as usize);
                }
            }
            moments.push(last);
            cut(&events, &dir.0, &moments, &keeps, &mut rng);
        }
    });
}
