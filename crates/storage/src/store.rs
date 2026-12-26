//! The files of one store and the order they are written in.

use std::io;
use std::path::{Path, PathBuf};

use crate::disk::{self, File};
use crate::error::{Error, Refusal};
use crate::format::{
    check_head, damaged, head, Block, Ids, Kind, Owner, Record, RecordSum, Slot, BLOCK, FRONT,
};
use crate::id::random_bytes;
use crate::{Page, StoreId};

/// Past this many bytes of records the log starts over. The tests that fail
/// every single write need that to happen after few of them.
const LOG_LIMIT: u64 = if cfg!(feature = "faults") { 16 } else { 1024 } * BLOCK as u64;

/// A set of pages that becomes the new state of a store, whole or not at all.
#[derive(Debug)]
pub struct Save<'a> {
    pub store: StoreId,
    pub owner: u64,
    /// The number of the save this one follows.
    pub last: u64,
    /// The size of the database after the save, in pages.
    pub size: u32,
    /// Page numbers start at 1.
    pub pages: Vec<(u32, &'a Page)>,
}

/// A loaded store. After any error from a method that writes it must be
/// dropped and loaded again: what reached the disk is then unknown.
#[derive(Debug)]
pub struct Store {
    ids: Ids,
    pub owner: Owner,
    pages: File,
    log: File,
    slot: Slot,
    /// Which of the two places `slot` is in.
    place: u64,
    /// Where the next record goes.
    end: u64,
    pub last: u64,
    pub size: u32,
}

/// Where page `no` lies in `pages`; its head takes the place of page 0.
fn page_at(no: u32) -> u64 {
    u64::from(no) * BLOCK as u64
}

fn pages_len(size: u32) -> u64 {
    page_at(size) + BLOCK as u64
}

fn slot_at(place: u64) -> u64 {
    (1 + place) * BLOCK as u64
}

/// Creates the files of a new store in a new directory. The owner file comes
/// last: a directory without one is no store.
pub fn create(dir: &Path, ids: Ids) -> Result<(), Error> {
    disk::create_dir(dir)?;
    let pages = File::create(&dir.join("pages"))?;
    pages.write(&head::<BLOCK>(Kind::Pages, ids), 0)?;
    pages.flush()?;
    let slot = Slot {
        seq: 1,
        last: 0,
        size: 0,
        salt: random_bytes()?,
    };
    let log = File::create(&dir.join("log"))?;
    log.write(&head::<BLOCK>(Kind::Log, ids), 0)?;
    log.write(&slot.encode(ids), slot_at(0))?;
    log.write(&[0; BLOCK], slot_at(1))?;
    log.flush()?;
    write_owner(
        dir,
        ids,
        Owner {
            number: 0,
            deleted: false,
        },
    )
}

/// Reads the owner file. It may be there without being on disk yet, after a
/// failed flush, so it is flushed before anyone relies on it.
pub fn read_owner(dir: &Path, ids: Ids) -> Result<Owner, Error> {
    let path = dir.join("owner");
    let bytes = std::fs::read(&path).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => Error::NoSuchStore,
        _ => Error::Io(e),
    })?;
    let owner = Owner::decode(&bytes, &path, ids)?;
    File::open(&path)?.flush()?;
    disk::flush_dir(dir)?;
    Ok(owner)
}

/// Replaces the owner file as a whole.
pub fn write_owner(dir: &Path, ids: Ids, owner: Owner) -> Result<(), Error> {
    let new = dir.join("owner.new");
    let file = File::create(&new)?;
    file.write(&owner.encode(ids), 0)?;
    file.flush()?;
    disk::rename(&new, &dir.join("owner"))?;
    disk::flush_dir(dir)?;
    Ok(())
}

fn open_file(path: &Path) -> Result<File, Error> {
    File::open(path).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => damaged(path, "it is missing"),
        _ => Error::Io(e),
    })
}

/// Opens `pages` and `log` and checks what they start with.
pub fn open_files(dir: &Path, ids: Ids) -> Result<(File, File), Error> {
    let open = |name: &str, kind| {
        let path = dir.join(name);
        let file = open_file(&path)?;
        if file.len()? < BLOCK as u64 {
            return Err(damaged(&path, "it is too short"));
        }
        let mut block = [0; BLOCK];
        file.read(&mut block, 0)?;
        check_head(&block, &path, kind, ids)?;
        Ok(file)
    };
    Ok((open("pages", Kind::Pages)?, open("log", Kind::Log)?))
}

/// The records of the log as they are found, before anything is written.
struct Found {
    slot: Slot,
    place: u64,
    /// Where each record starts.
    records: Vec<(u64, Record)>,
}

impl Store {
    /// Loads a store and brings `pages` up to date. Writes only after every
    /// check has passed.
    pub fn load(dir: &Path, ids: Ids, owner: Owner) -> Result<Self, Error> {
        let (pages, log) = open_files(dir, ids)?;
        let found = find_records(&log, &dir.join("log"), ids, owner)?;
        let (last, size) = found
            .records
            .last()
            .map_or((found.slot.last, found.slot.size), |(_, r)| {
                (r.number, r.size)
            });
        // `pages` is as long as the slot or a later save left it.
        let shortest = found
            .records
            .iter()
            .map(|(_, r)| r.size)
            .fold(found.slot.size, u32::min);
        if pages.len()? < pages_len(shortest) {
            return Err(damaged(&dir.join("pages"), "it is too short"));
        }

        let mut store = Self {
            ids,
            owner,
            pages,
            log,
            slot: found.slot,
            place: found.place,
            end: FRONT,
            last,
            size,
        };
        // After a failed flush the slot and the last record may be readable but
        // not on disk (DESIGN.md §18.3).
        store
            .log
            .write(&store.slot.encode(ids), slot_at(store.place))?;
        if let Some((at, record)) = found.records.last() {
            let mut bytes = vec![0; record.len() as usize];
            store.log.read(&mut bytes, *at)?;
            store.log.write(&bytes, *at)?;
        }
        store.log.flush()?;
        for (at, record) in &found.records {
            store.replay(*at, record)?;
        }
        store.start_log_over()?;
        Ok(store)
    }

    fn replay(&self, at: u64, record: &Record) -> io::Result<()> {
        let mut head = vec![0; record.head_len()];
        self.log.read(&mut head, at)?;
        let mut from = at + head.len() as u64;
        for no in record.page_numbers(&head) {
            let mut page = [0; BLOCK];
            self.log.read(&mut page, from)?;
            self.pages.write(&page, page_at(no))?;
            from += BLOCK as u64;
        }
        self.pages.set_len(pages_len(record.size))
    }

    /// Flushes `pages`, then notes in the other slot that the log is not needed
    /// up to here. Records are overwritten only after that slot is on disk.
    fn start_log_over(&mut self) -> io::Result<()> {
        self.pages.flush()?;
        let slot = Slot {
            seq: self.slot.seq + 1,
            last: self.last,
            size: self.size,
            salt: random_bytes()?,
        };
        let place = 1 - self.place;
        self.log.write(&slot.encode(self.ids), slot_at(place))?;
        self.log.flush()?;
        self.slot = slot;
        self.place = place;
        self.end = FRONT;
        Ok(())
    }

    pub fn read(&self, no: u32, out: &mut Page) -> Result<(), Error> {
        if no == 0 || no > self.size {
            return Err(Refusal::PageOutOfRange {
                page: no,
                size: self.size,
            }
            .into());
        }
        Ok(self.pages.read(out, page_at(no))?)
    }

    /// Writes a save that passed every check.
    pub fn save(&mut self, save: &Save<'_>) -> io::Result<()> {
        // A length the file system refuses fails here, before the save exists.
        // It takes no room yet: a full disk shows at the log write.
        if save.size > self.size {
            self.pages.set_len(pages_len(save.size))?;
        }
        let record = Record {
            store: self.ids.store,
            owner: self.owner.number,
            number: self.last + 1,
            seq: self.slot.seq,
            salt: self.slot.salt,
            size: save.size,
            count: u32::try_from(save.pages.len()).map_err(io::Error::other)?,
        };
        self.log.write(&record.encode(&save.pages), self.end)?;
        self.log.flush()?;
        self.end += record.len();
        for (no, page) in &save.pages {
            self.pages.write(*page, page_at(*no))?;
        }
        if save.size < self.size {
            self.pages.set_len(pages_len(save.size))?;
        }
        self.last = record.number;
        self.size = save.size;
        if self.end - FRONT > LOG_LIMIT {
            self.start_log_over()?;
        }
        Ok(())
    }
}

/// Finds the newest slot and the whole records that follow it without a gap.
/// A torn record is a save that never happened, but only at the end.
fn find_records(log: &File, path: &Path, ids: Ids, owner: Owner) -> Result<Found, Error> {
    let path: PathBuf = path.into();
    let len = log.len()?;
    if len < FRONT {
        return Err(damaged(&path, "it is too short"));
    }
    let mut block = [0; BLOCK];
    let mut best: Option<(Slot, u64)> = None;
    let mut bad = 0;
    for place in [0, 1] {
        log.read(&mut block, slot_at(place))?;
        match Slot::decode(&block, ids) {
            Some(slot) if best.is_none_or(|(b, _)| slot.seq > b.seq) => best = Some((slot, place)),
            Some(_) => {}
            None => bad += 1,
        }
    }
    let Some((slot, place)) = best else {
        return Err(damaged(&path, "both slots have a wrong checksum"));
    };
    if bad > 0 && len >= FRONT + BLOCK as u64 {
        log.read(&mut block, FRONT)?;
        if Record::decode(&block, ids).is_some_and(|r| r.seq > slot.seq) {
            return Err(damaged(&path, "the newest slot has a wrong checksum"));
        }
    }

    let mut records: Vec<(u64, Record)> = Vec::new();
    let mut at = FRONT;
    let mut number = slot.last;
    let mut oldest = 0;
    while let Some(record) = whole_record(log, at, len, ids, &slot)? {
        if record.number != number + 1 {
            break;
        }
        if record.owner < oldest || record.owner > owner.number {
            return Err(damaged(&path, "a save has an impossible owner number"));
        }
        records.push((at, record));
        at += record.len();
        number = record.number;
        oldest = record.owner;
    }
    while at + BLOCK as u64 <= len {
        if whole_record(log, at, len, ids, &slot)?.is_some_and(|r| r.number > number) {
            return Err(damaged(&path, "a save in the middle is not whole"));
        }
        at += BLOCK as u64;
    }
    Ok(Found {
        slot,
        place,
        records,
    })
}

/// The record at `at` if it belongs to `slot` and its checksum is right.
fn whole_record(
    log: &File,
    at: u64,
    len: u64,
    ids: Ids,
    slot: &Slot,
) -> io::Result<Option<Record>> {
    if at + BLOCK as u64 > len {
        return Ok(None);
    }
    let mut block: Block = [0; BLOCK];
    log.read(&mut block, at)?;
    let Some(record) = Record::decode(&block, ids) else {
        return Ok(None);
    };
    if record.seq != slot.seq || record.salt != slot.salt || at + record.len() > len {
        return Ok(None);
    }
    let mut head = vec![0; record.head_len()];
    log.read(&mut head, at)?;
    let mut sum = RecordSum::new(&head);
    let mut from = at + head.len() as u64;
    for _ in 0..record.count {
        log.read(&mut block, from)?;
        sum.add(&block);
        from += BLOCK as u64;
    }
    Ok(sum.matches().then_some(record))
}
