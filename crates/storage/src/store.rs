//! The files of one store and the order they are written in.

use std::collections::HashMap;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::disk::{self, File};
use crate::error::{Error, Refusal};
use crate::format::{
    block_sum, check_head, damaged, head, u32_at, Block, Done, Ids, Kind, Owner, Record, RecordSum,
    Salt, Slot, BLOCK, DONE, FRONT, OWNER_FILE, RECORD_HEAD, SUM, VERSION,
};
use crate::Page;

/// Past this many bytes of records the log starts over.
pub(crate) fn log_limit() -> u64 {
    BLOCK as u64 * if small() { 16 } else { 1024 }
}

/// Piece buffer limit in bytes, in whole blocks. A save can also keep its first
/// block. Only records that fit in an empty log keep validated page numbers.
pub fn piece_len() -> usize {
    BLOCK * if small() { 4 } else { 64 }
}

/// A large save is flushed each time it wrote this much: one flush of all of it
/// would keep every other store on the disk waiting.
pub fn flush_len() -> usize {
    BLOCK * if small() { 8 } else { 1024 }
}

/// Tests that fail every single write need all of this to happen after few.
fn small() -> bool {
    #[cfg(feature = "faults")]
    return crate::faults::small_sizes();
    #[cfg(not(feature = "faults"))]
    false
}

/// A failed commit or flush requires reloading. An uncommitted piece can be retried.
#[derive(Debug)]
pub struct Store {
    ids: Ids,
    /// Differs each time a store is loaded. A session of an earlier loading may
    /// know a last save that was dropped since, under a number used again.
    pub loading: u64,
    pub owner: Owner,
    pages: File,
    log: File,
    /// In both places, and flushed there.
    slot: Slot,
    /// Where the next record goes.
    end: u64,
    /// After a failed flush the log can look longer than it is on disk.
    log_len_unsure: bool,
    pub last: u64,
    pub size: u32,
    /// The last save, while `pages` does not have it.
    waiting: Option<Waiting>,
}

/// The last save in the log. If its record were damaged now, nothing would tell
/// that from a save cut off by a crash, and it would be dropped. So none of its
/// pages may be in `pages` before something flushed behind it proves that it was
/// whole: the next save or a mark.
#[derive(Debug)]
struct Waiting {
    /// Where its record starts.
    at: u64,
    record: Record,
    /// Whether `pages` may be longer than the database is after this save.
    cuts: bool,
    /// Where in the log each of its pages lies.
    places: HashMap<u32, u64>,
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
        salt: Salt::random()?,
    };
    let log = File::create(&dir.join("log"))?;
    log.write(&log_front(ids, &slot), 0)?;
    log.flush()?;
    write_owner(
        dir,
        ids,
        Owner {
            number: 0,
            deleted: false,
        },
    )?;
    log.write(&done(&slot, 0).encode(ids), DONE)?;
    Ok(())
}

/// The start of a new log, without a done sign.
fn log_front(ids: Ids, slot: &Slot) -> Vec<u8> {
    let slot = slot.encode(ids);
    [head(Kind::Log, ids), slot, slot, [0; BLOCK]].concat()
}

fn done(slot: &Slot, last: u64) -> Done {
    Done {
        seq: slot.seq,
        salt: slot.salt,
        last,
    }
}

/// Reads the owner file. [`flush_owner`] comes before anyone relies on it.
pub fn read_owner(dir: &Path, ids: Ids) -> Result<Owner, Error> {
    let path = dir.join("owner");
    let file = std::fs::File::open(&path).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => Error::NoSuchStore,
        _ => e.into(),
    })?;
    let mut bytes = Vec::new();
    // One byte more shows a file that is too long.
    file.take(OWNER_FILE as u64 + 1).read_to_end(&mut bytes)?;
    Owner::decode(&bytes, &path, ids)
}

/// After a failed flush the owner file may be there without being on disk yet.
pub fn flush_owner(dir: &Path) -> io::Result<()> {
    File::open(&dir.join("owner"))?.flush()?;
    disk::flush_dir(dir)
}

/// Replaces the owner file as a whole.
pub fn write_owner(dir: &Path, ids: Ids, owner: Owner) -> Result<(), Error> {
    let new = dir.join("owner.new");
    disk::remove_file(&new)?;
    let file = File::create(&new)?;
    file.write(&owner.encode(ids), 0)?;
    file.flush()?;
    file.rename(&new, &dir.join("owner"))?;
    disk::flush_dir(dir)?;
    Ok(())
}

fn open_file(path: &Path) -> Result<File, Error> {
    File::open(path).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => damaged(path, "it is missing"),
        _ => e.into(),
    })
}

/// Opens `pages` and `log` and checks what they start with.
pub fn open_files(dir: &Path, ids: Ids) -> Result<(File, File), Error> {
    let open = |name: &str, kind| {
        let path = dir.join(name);
        let file = open_file(&path)?;
        let mut block = [0; BLOCK];
        let there = file.len()?.min(BLOCK as u64) as usize;
        file.read(&mut block[..there], 0)?;
        // Another version may have shorter files.
        if there < 4 || (there < BLOCK && u32_at(&block, 0) == VERSION) {
            return Err(damaged(&path, "it is too short"));
        }
        check_head(&block, &path, kind, ids)?;
        Ok(file)
    };
    Ok((open("pages", Kind::Pages)?, open("log", Kind::Log)?))
}

/// What the log holds, before anything is written.
struct Found {
    slot: Slot,
    /// Every whole save.
    records: Vec<(u64, Record)>,
    /// How many of them `pages` is known to hold, flushed.
    done: usize,
    /// Behind the last save and its mark.
    end: u64,
    /// Nothing has to be written before the store is used.
    clean: bool,
}

/// A log that opening wrote, flushed, but still under another name.
struct NewLog {
    file: File,
    /// Where each save starts in it.
    records: Vec<(u64, Record)>,
    end: u64,
}

impl Store {
    /// Loads a store and brings `pages` up to date. Writes only after the files it found
    /// passed every check. What it copies then is checked once more on the way.
    pub fn load(dir: &Path, ids: Ids, owner: Owner) -> Result<Self, Error> {
        let (pages, log) = open_files(dir, ids)?;
        let found = find_records(&log, &dir.join("log"), ids, owner)?;
        // The number and size after the first `count` saves.
        let state = |count: usize| {
            let before = count.checked_sub(1).map(|i| found.records[i].1);
            before.map_or((found.slot.last, found.slot.size), |r| (r.number, r.size))
        };
        let (last, size) = state(found.records.len());
        // `pages` is as long as the last flushed save or a later one left it.
        let shortest = found.records[found.done..]
            .iter()
            .map(|(_, r)| r.size)
            .fold(state(found.done).1, u32::min);
        if pages.len()? < pages_len(shortest) {
            return Err(damaged(&dir.join("pages"), "it is too short"));
        }

        static LOADINGS: AtomicU64 = AtomicU64::new(0);
        let mut store = Self {
            ids,
            loading: LOADINGS.fetch_add(1, Ordering::Relaxed),
            owner,
            pages,
            log,
            slot: found.slot,
            end: found.end,
            log_len_unsure: true,
            last,
            size,
            waiting: None,
        };
        if found.clean {
            if store.log.len()? > FRONT + log_limit() {
                store.log.set_len(store.end)?;
            }
            disk::remove_file(&dir.join("log.new"))?;
        } else {
            let (last, size) = state(found.done);
            let slot = Slot {
                seq: found.slot.seq + 1,
                last,
                size,
                salt: Salt::random()?,
            };
            store.repair(dir, slot, &found.records[found.done..])?;
        }
        Ok(store)
    }

    /// Writes a new log with the saves `pages` may not hold, puts it in the place of
    /// the present one, and only then copies them to `pages`. So whichever log a
    /// power loss leaves has everything that is needed.
    fn repair(&mut self, dir: &Path, slot: Slot, open: &[(u64, Record)]) -> io::Result<()> {
        let new = dir.join("log.new");
        disk::remove_file(&new)?;
        let made = self.write_new_log(&new, &slot, open).and_then(|made| {
            // The present log may come back after the rename. Without its sign the
            // next opening then repairs it again. Written also if no sign was
            // readable: one could show up later.
            self.log.write(&[0; BLOCK], DONE)?;
            self.log.flush()?;
            let file = made.file.rename(&new, &dir.join("log"))?;
            Ok(NewLog { file, ..made })
        });
        let made = made.inspect_err(|_| {
            let _ = disk::remove_file(&new);
        })?;
        disk::flush_dir(dir)?;

        self.log = made.file;
        self.slot = slot;
        self.end = made.end;
        self.log_len_unsure = false;
        for (at, record) in &made.records {
            self.replay(*at, record, &self.checked(*at)?)?;
            self.pages.set_len_anew(pages_len(record.size))?;
        }
        if !made.records.is_empty() {
            self.pages.flush()?;
        }
        if self.end - FRONT > log_limit() {
            self.new_round()
        } else {
            self.write_done()
        }
    }

    fn write_new_log(
        &self,
        path: &Path,
        slot: &Slot,
        open: &[(u64, Record)],
    ) -> io::Result<NewLog> {
        let file = File::create(path)?;
        file.write(&log_front(self.ids, slot), 0)?;
        let mut records = Vec::with_capacity(open.len());
        let mut end = FRONT;
        for (from, record) in open {
            self.copy_record(*from, record, &file, end, slot)?;
            let record = Record {
                seq: slot.seq,
                salt: slot.salt,
                ..*record
            };
            records.push((end, record));
            end += record.len();
        }
        if let Some((_, last)) = records.last() {
            let mark = last.mark();
            file.write(&mark, end)?;
            end += mark.len() as u64;
        }
        file.flush()?;
        Ok(NewLog { file, records, end })
    }

    /// Copies a save to another log. The old checksum is checked on the
    /// bytes that get the new one, so damage found that way gets no right checksum.
    fn copy_record(
        &self,
        from: u64,
        record: &Record,
        to: &File,
        at: u64,
        slot: &Slot,
    ) -> io::Result<()> {
        let mut start = [0; BLOCK];
        self.log.read(&mut start, from)?;
        let mut old = RecordSum::new(&start);
        let mut moved = start;
        Record::move_head(&mut moved, slot);
        let mut new = RecordSum::new(&moved);
        let mut block = [0; BLOCK];
        for offset in (BLOCK as u64..record.len()).step_by(BLOCK) {
            self.log.read(&mut block, from + offset)?;
            old.add(&block);
            new.add(&block);
            to.write(&block, at + offset)?;
        }
        if !old.matches(&start) {
            return Err(damaged_since());
        }
        new.put_into(&mut moved);
        to.write(&moved, at)
    }

    /// Copies the pages of a record in the log to `pages`. If one was damaged
    /// since `checked`, this fails, and the next opening copies them again or
    /// refuses the store. No page goes to a place that is not in the record.
    fn replay(&self, at: u64, record: &Record, checked: &Checked) -> io::Result<()> {
        let mut sum = checked.head.clone();
        let start = self.number_block(at, 0, checked)?;
        let mut numbers = start;
        let mut number_at = RECORD_HEAD;
        let mut page = [0; BLOCK];
        let mut unflushed = 0;
        for offset in (record.head_len()..record.len()).step_by(BLOCK) {
            if number_at.is_multiple_of(BLOCK) {
                numbers = self.number_block(at, number_at / BLOCK, checked)?;
            }
            self.log.read(&mut page, at + offset)?;
            sum.add(&page);
            self.pages
                .write(&page, page_at(u32_at(&numbers, number_at % BLOCK)))?;
            number_at += 4;
            unflushed += BLOCK;
            if unflushed >= flush_len() {
                unflushed = 0;
                self.pages.flush()?;
            }
        }
        if sum.matches(&start) {
            Ok(())
        } else {
            Err(damaged_since())
        }
    }

    /// A block of a record's head, if it is still what `checked` saw.
    fn number_block(&self, at: u64, no: usize, checked: &Checked) -> io::Result<Block> {
        let mut block = [0; BLOCK];
        self.log.read(&mut block, at + (no * BLOCK) as u64)?;
        if checked.blocks.get(no) == Some(&block_sum(&block)) {
            Ok(block)
        } else {
            Err(damaged_since())
        }
    }

    /// Checks a record again before it is copied to `pages`, where nothing would
    /// show that it was damaged since it was written.
    fn checked(&self, at: u64) -> io::Result<Checked> {
        let len = self.log.len()?;
        let whole = whole_record(&self.log, at, len, self.ids, &self.slot)?;
        whole.map(|(_, checked)| checked).ok_or_else(damaged_since)
    }

    /// Copies the last save to `pages`. Only once something behind it in the log
    /// is on disk.
    fn apply(&self, save: &Waiting, checked: &Checked) -> io::Result<()> {
        self.replay(save.at, &save.record, checked)?;
        if save.cuts {
            self.pages.set_len_anew(pages_len(save.record.size))?;
        }
        Ok(())
    }

    /// Brings `pages` up to the last save and flushes it, then starts the log over.
    fn start_log_over(&mut self) -> io::Result<()> {
        if let Some(save) = self.waiting.take() {
            // If this finds damage, no mark goes behind it.
            let head = self.checked(save.at)?;
            self.log.write(&save.record.mark(), self.end)?;
            self.log.flush()?;
            self.apply(&save, &head)?;
        }
        self.pages.flush()?;
        self.new_round()
    }

    /// Notes in both slots that `pages` holds everything. Records are overwritten
    /// only after both are on disk: if one is damaged, the other must say the same.
    fn new_round(&mut self) -> io::Result<()> {
        let slot = Slot {
            seq: self.slot.seq + 1,
            last: self.last,
            size: self.size,
            salt: Salt::random()?,
        };
        for place in [0, 1] {
            self.log.write(&slot.encode(self.ids), slot_at(place))?;
            self.log.flush()?;
        }
        self.slot = slot;
        self.end = FRONT;
        // Gives back what a large save took.
        if self.log.len()? > FRONT + log_limit() {
            self.log.set_len(FRONT + log_limit())?;
        }
        self.write_done()
    }

    fn write_done(&self) -> io::Result<()> {
        self.log
            .write(&done(&self.slot, self.last).encode(self.ids), DONE)
    }

    pub fn read(&self, no: u32, out: &mut Page) -> Result<(), Error> {
        if no == 0 || no > self.size {
            return Err(Refusal::PageOutOfRange {
                page: no,
                size: self.size,
            }
            .into());
        }
        let place = self.waiting.as_ref().and_then(|save| save.places.get(&no));
        match place {
            Some(at) => self.log.read(out, *at)?,
            None => self.pages.read(out, page_at(no))?,
        }
        Ok(())
    }

    /// The record of the next save.
    pub fn next(&self, size: u32, count: u32) -> Record {
        Record {
            store: self.ids.store,
            owner: self.owner.number,
            number: self.last + 1,
            seq: self.slot.seq,
            salt: self.slot.salt,
            size,
            count,
        }
    }

    /// Whether `record` is still the next save, so that its pieces lie where
    /// they belong.
    pub fn is_next(&self, record: &Record) -> bool {
        record.salt == self.slot.salt && record.number == self.last + 1
    }

    /// Writes a piece of the next save, `at` bytes into its record. Without the
    /// start of the record it is no save.
    pub fn write_piece(&self, piece: &[u8], at: u64) -> io::Result<()> {
        self.log.write(piece, self.end + at)
    }

    /// Only for the sake of other stores; the save counts with a later flush.
    pub fn flush_pieces(&self) -> io::Result<()> {
        self.log.flush()
    }

    /// Gives back the room that pieces of an unfinished save took.
    pub fn drop_pieces(&self) -> io::Result<()> {
        self.log.set_len(self.end)
    }

    /// Reset an uncertain length before writing even the first piece.
    pub fn prepare_log(&mut self) -> io::Result<()> {
        if self.log_len_unsure {
            // Without what is behind the end, the longer length is a real change.
            self.log.set_len(self.end)?;
            self.log_len_unsure = false;
        }
        Ok(())
    }

    /// Makes the next save count. `start` is the start of its record, with the
    /// checksum; the rest was written as pieces.
    pub fn commit(&mut self, record: &Record, start: &[u8], numbers: &[u32]) -> io::Result<()> {
        let len = pages_len(record.size) + BLOCK as u64;
        let grows = record.size > self.size;
        if grows && self.pages.len()? < len {
            self.pages.set_len(len)?;
        }
        self.prepare_log()?;
        // Reserve the mark before making the save visible, even after a crash.
        let needed = self.end + record.len() + BLOCK as u64;
        if self.log.len()? < needed {
            self.log.set_len(needed)?;
        }
        self.log.write(start, self.end)?;
        self.log.flush()?;
        if let Some(before) = self.waiting.take() {
            // It may have waited for long. If it was damaged meanwhile, this save
            // behind it makes opening refuse the store.
            self.apply(&before, &self.checked(before.at)?)?;
            if grows && before.cuts {
                self.pages.set_len(len)?;
            }
        }
        let at = self.end;
        let mut save = Waiting {
            at,
            record: *record,
            cuts: record.size < self.size,
            places: HashMap::new(),
        };
        self.end += record.len();
        self.last = record.number;
        self.size = record.size;
        let over = self.end - FRONT > log_limit();
        if !over {
            // As in replay, a later copy of a page wins.
            let first = at + record.head_len();
            save.places.reserve(numbers.len());
            for (i, &page) in numbers.iter().enumerate() {
                save.places.insert(page, first + (i * BLOCK) as u64);
            }
        }
        self.waiting = Some(save);
        if over {
            self.start_log_over()?;
        }
        Ok(())
    }
}

/// Finds the newest slot and the whole records that follow it without a gap.
/// A torn record at the end is dropped, unless something shows that it was whole.
fn find_records(log: &File, path: &Path, ids: Ids, owner: Owner) -> Result<Found, Error> {
    let path: PathBuf = path.into();
    let len = log.len()?;
    if len < FRONT {
        return Err(damaged(&path, "it is too short"));
    }
    let mut block = [0; BLOCK];
    let mut slots = [None; 2];
    for (place, slot) in (0..).zip(&mut slots) {
        log.read(&mut block, slot_at(place))?;
        *slot = Slot::decode(&block, ids);
    }
    let Some(slot) = slots.into_iter().flatten().max_by_key(|slot| slot.seq) else {
        return Err(damaged(&path, "both slots have a wrong checksum"));
    };
    if slots.contains(&None) && len >= FRONT + BLOCK as u64 {
        log.read(&mut block, FRONT)?;
        if Record::decode(&block, ids).is_some_and(|r| r.seq > slot.seq) {
            return Err(damaged(&path, "the newest slot has a wrong checksum"));
        }
    }

    let mut records: Vec<(u64, Record)> = Vec::new();
    let mut at = FRONT;
    let mut number = slot.last;
    let mut oldest = 0;
    let mut marked = false;
    while let Some((record, _)) = whole_record(log, at, len, ids, &slot)? {
        if record.number == number && record.count == 0 && !marked && !records.is_empty() {
            marked = true;
            at += record.len();
            continue;
        }
        if record.number != number + 1 {
            return Err(damaged(&path, "a save is missing"));
        }
        if record.owner < oldest || record.owner > owner.number {
            return Err(damaged(&path, "a save has an impossible owner number"));
        }
        records.push((at, record));
        marked = false;
        at += record.len();
        number = record.number;
        oldest = record.owner;
    }
    let end = at;
    // A record is written only once the one before it is flushed. So the start of
    // one, whole or not, proves that what is here was whole once.
    let mut torn = false;
    while at + BLOCK as u64 <= len {
        log.read(&mut block, at)?;
        if Record::decode(&block, ids).is_some_and(|r| r.follows(&slot)) {
            if at > end {
                return Err(damaged(&path, "a save in the middle is not whole"));
            }
            torn = true;
        }
        at += BLOCK as u64;
    }

    log.read(&mut block, DONE)?;
    let sign = Done::decode(&block, ids, &slot);
    let done = match sign {
        Some(sign) if sign.last != slot.last => {
            let place = records.iter().position(|(_, r)| r.number == sign.last);
            1 + place.ok_or_else(|| damaged(&path, "a save that was flushed is missing"))?
        }
        _ => 0,
    };
    let clean = slots == [Some(slot); 2]
        && sign.is_some()
        && done == records.len()
        && (marked || records.is_empty())
        && !torn;
    Ok(Found {
        slot,
        records,
        done,
        end,
        clean,
    })
}

fn damaged_since() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "a save was damaged in the log")
}

/// What the check of a record saw, small enough to keep for a large one.
struct Checked {
    /// The checksum of each block before the pages.
    blocks: Vec<[u8; SUM]>,
    /// The checksum of the record up to its pages.
    head: RecordSum,
}

/// The record at `at` if it belongs to `slot` and its checksum is right.
fn whole_record(
    log: &File,
    at: u64,
    len: u64,
    ids: Ids,
    slot: &Slot,
) -> io::Result<Option<(Record, Checked)>> {
    if at + BLOCK as u64 > len {
        return Ok(None);
    }
    let mut block: Block = [0; BLOCK];
    log.read(&mut block, at)?;
    let Some(record) = Record::decode(&block, ids) else {
        return Ok(None);
    };
    if !record.follows(slot) || at + record.len() > len {
        return Ok(None);
    }
    if !record.numbers_fit(&block, 0) {
        return Ok(None);
    }
    let mut sum = RecordSum::new(&block);
    let mut blocks = vec![block_sum(&block)];
    let mut from = at + BLOCK as u64;
    let mut more = [0; BLOCK];
    while from < at + record.head_len() {
        log.read(&mut more, from)?;
        if !record.numbers_fit(&more, (from - at) as usize) {
            return Ok(None);
        }
        sum.add(&more);
        blocks.push(block_sum(&more));
        from += BLOCK as u64;
    }
    let head = sum.clone();
    let end = at + record.len();
    let mut piece = vec![0; piece_len().min((end - from) as usize)];
    while from < end {
        let len = piece.len().min((end - from) as usize);
        log.read(&mut piece[..len], from)?;
        sum.add(&piece[..len]);
        from += len as u64;
    }
    Ok(sum
        .matches(&block)
        .then_some((record, Checked { blocks, head })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Save, Storage, StoreId};

    /// The places kept in memory for the pages of the last save are bounded, however
    /// large it is.
    #[test]
    fn few_places_are_in_memory() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../target/tmp/places-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let storage = Storage::open(&root).unwrap();
        let worker = storage.create_worker().unwrap();
        let store = storage.create_store(worker).unwrap();
        let owner = storage.claim(worker, store).unwrap();
        let mut session = storage.open_store(worker, store, owner).unwrap();
        // The most pages whose record just fits into an empty log. The saves follow
        // each other: behind the first two there is no room for it, so its pages are
        // in `pages` at once. The fourth is too large for any log and starts it over,
        // and then the same save as the third does fit.
        let blocks = (log_limit() / BLOCK as u64) as u32;
        let full = blocks - (100 + 4 * blocks).div_ceil(BLOCK as u32);
        for (count, places) in [
            (1, 1),
            (full - 10, full - 10),
            (full, 0),
            (5 * full, 0),
            (full, full),
        ] {
            session
                .save(&Save {
                    store,
                    owner,
                    last: session.last(),
                    size: count,
                    pages: (1..=count).map(|no| (no, &[7; BLOCK])).collect(),
                })
                .unwrap();
            let state = session.shared.lock();
            let state = state.store.as_ref().unwrap();
            let waiting = state.waiting.as_ref();
            assert_eq!(waiting.map_or(0, |save| save.places.len()), places as usize);
            if places == 0 {
                // Started over. Other tests read the file whole, so it must not be huge.
                assert_eq!(state.log.len().unwrap(), 16 * 1024 + 4 * 1024 * 1024);
            }
        }
        drop(session);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Tag, store, sequence and salt each have to fit, also when the checksum does.
    #[test]
    fn a_whole_record_of_something_else_does_not_count() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../target/tmp/record-{}", std::process::id()));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let log = File::create(&path).unwrap();
        let ids = Ids {
            worker: crate::WorkerId::random().unwrap(),
            store: StoreId::random().unwrap(),
        };
        let slot = Slot {
            seq: 5,
            last: 0,
            size: 0,
            salt: Salt([1; 16]),
        };
        let ours = Record {
            store: ids.store,
            owner: 1,
            number: 1,
            seq: slot.seq,
            salt: slot.salt,
            size: 1,
            count: 1,
        };
        let counts = |record: Record, tag: &[u8; 4]| {
            let mut bytes = record.test_record(&[(1, &[7; BLOCK])]);
            bytes[..4].copy_from_slice(tag);
            // The checksum counts itself as zeros.
            bytes[68..100].fill(0);
            let sum = <sha2::Sha256 as sha2::Digest>::digest(&bytes);
            bytes[68..100].copy_from_slice(&sum);
            log.write(&bytes, 0).unwrap();
            let found = whole_record(&log, 0, bytes.len() as u64, ids, &slot);
            found.unwrap().is_some()
        };
        assert!(counts(ours, b"SAVE"));
        assert!(!counts(ours, b"EVAS"));
        let store = StoreId::random().unwrap();
        assert!(!counts(Record { store, ..ours }, b"SAVE"));
        assert!(!counts(Record { seq: 4, ..ours }, b"SAVE"));
        let salt = Salt([2; 16]);
        assert!(!counts(Record { salt, ..ours }, b"SAVE"));
        std::fs::remove_file(&path).unwrap();
    }

    /// Reading all that this count asks for would be 256 MB in memory and 256 GB of
    /// the file.
    #[test]
    fn a_damaged_count_in_a_long_log_is_noticed() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../target/tmp/count-{}", std::process::id()));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let log = File::create(&path).unwrap();
        let ids = Ids {
            worker: crate::WorkerId::random().unwrap(),
            store: StoreId::random().unwrap(),
        };
        let slot = Slot {
            seq: 5,
            last: 0,
            size: 0,
            salt: Salt([1; 16]),
        };
        let record = Record {
            store: ids.store,
            owner: 1,
            number: 1,
            seq: slot.seq,
            salt: slot.salt,
            size: 2,
            count: 2,
        };
        let mut bytes = record.test_record(&[(1, &[7; BLOCK]), (2, &[8; BLOCK])]);
        let count = 1_u32 << 26;
        let len = Record { count, ..record }.len();
        log.write(&bytes, 0).unwrap();
        log.set_len(len).unwrap();
        let found = || whole_record(&log, 0, len, ids, &slot).unwrap();
        assert!(found().is_some());
        bytes[64..68].copy_from_slice(&count.to_le_bytes());
        log.write(&bytes, 0).unwrap();
        assert!(found().is_none());
        std::fs::remove_file(&path).unwrap();
    }
}
