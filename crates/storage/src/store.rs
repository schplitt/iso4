//! The files of one store and the order they are written in.

use std::io;
use std::path::{Path, PathBuf};

use crate::disk::{self, File};
use crate::error::{Error, Refusal};
use crate::format::{
    check_head, damaged, head, u32_at, Block, Ids, Kind, Owner, Record, RecordSum, Slot, BLOCK,
    FRONT, RECORD_HEAD,
};
use crate::id::random_bytes;
use crate::Page;

/// Past this many bytes of records the log starts over.
fn log_limit() -> u64 {
    BLOCK as u64 * if small() { 16 } else { 1024 }
}

/// No more of a save than this is ever in memory at once. Whole blocks.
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

/// A loaded store. After any error from a method that writes it must be
/// dropped and loaded again: what reached the disk is then unknown. Only an
/// error of [`Store::write_piece`] does no harm.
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
            let mut piece = vec![0; piece_len().min(record.len() as usize)];
            let (mut at, end) = (*at, at + record.len());
            while at < end {
                let len = piece.len().min((end - at) as usize);
                store.log.read(&mut piece[..len], at)?;
                store.log.write(&piece[..len], at)?;
                at += len as u64;
            }
        }
        store.log.flush()?;
        for (at, record) in &found.records {
            store.replay(*at, record)?;
        }
        store.start_log_over()?;
        Ok(store)
    }

    /// Copies the pages of a record in the log to `pages`.
    fn replay(&self, at: u64, record: &Record) -> io::Result<()> {
        let mut numbers: Block = [0; BLOCK];
        let mut number_at = RECORD_HEAD as u64;
        self.log.read(&mut numbers, at)?;
        let mut from = at + record.head_len();
        let end = at + record.len();
        let mut piece = vec![0; piece_len().min((end - from) as usize)];
        let mut unflushed = 0;
        while from < end {
            let len = piece.len().min((end - from) as usize);
            self.log.read(&mut piece[..len], from)?;
            for page in piece[..len].as_chunks::<BLOCK>().0 {
                let in_block = (number_at % BLOCK as u64) as usize;
                if in_block == 0 {
                    self.log.read(&mut numbers, at + number_at)?;
                }
                self.pages
                    .write(page, page_at(u32_at(&numbers, in_block)))?;
                number_at += 4;
            }
            from += len as u64;
            unflushed += len;
            if unflushed >= flush_len() {
                unflushed = 0;
                self.pages.flush()?;
            }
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
        // Gives back what a large save or an unfinished one took.
        if self.log.len()? > FRONT + log_limit() {
            self.log.set_len(FRONT + log_limit())?;
        }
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

    /// Makes the next save count. `start` is the start of its record, with the
    /// checksum; the rest was written as pieces.
    pub fn commit(&mut self, record: &Record, start: &[u8]) -> io::Result<()> {
        // A length the file system refuses fails here, before the save exists.
        // It takes no room yet: a full disk shows at the log write.
        if record.size > self.size {
            self.pages.set_len(pages_len(record.size))?;
        }
        self.log.write(start, self.end)?;
        self.log.flush()?;
        if start.len() as u64 == record.len() {
            let (head, pages) = start.split_at(record.head_len() as usize);
            for (i, page) in pages.as_chunks::<BLOCK>().0.iter().enumerate() {
                let no = u32_at(head, RECORD_HEAD + 4 * i);
                self.pages.write(page, page_at(no))?;
            }
            if record.size < self.size {
                self.pages.set_len(pages_len(record.size))?;
            }
        } else {
            self.replay(self.end, record)?;
        }
        self.end += record.len();
        self.last = record.number;
        self.size = record.size;
        if self.end - FRONT > log_limit() {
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
    let mut sum = RecordSum::new(&block);
    let start = block;
    let end = at + record.len();
    let mut from = at + BLOCK as u64;
    while from < end {
        log.read(&mut block, from)?;
        sum.add(&block);
        from += BLOCK as u64;
    }
    Ok(sum.matches(&start).then_some(record))
}
