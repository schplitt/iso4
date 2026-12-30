//! An incoming save keeps one piece, the first block and, for records that
//! fit in the log, the validated page numbers. The rest waits in the log.

use std::io;

use crate::error::{Error, Refusal};
use crate::format::{Record, RecordSum, BLOCK, RECORD_HEAD};
use crate::storage::{Session, State};
use crate::store::{flush_len, log_limit, piece_len};
use crate::{Page, StoreId};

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

/// What a save says about itself before its pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SaveHead {
    pub store: StoreId,
    pub owner: u64,
    /// The number of the save this one follows.
    pub last: u64,
    /// The size of the database after the save, in pages.
    pub size: u32,
    /// How many pages the save has.
    pub count: u32,
}

impl Save<'_> {
    pub fn head(&self) -> Result<SaveHead, Error> {
        Ok(SaveHead {
            store: self.store,
            owner: self.owner,
            last: self.last,
            size: self.size,
            count: u32::try_from(self.pages.len()).map_err(io::Error::other)?,
        })
    }

    /// Copies the content, from byte `at` on, into `out` and returns how much
    /// was copied. The content is the number of every page, then every page.
    pub fn copy(&self, at: u64, out: &mut [u8]) -> usize {
        let numbers = self.pages.len() as u64 * 4;
        let mut done = 0;
        while done < out.len() {
            let at = at + done as u64;
            let number;
            let (part, skip): (&[u8], usize) = if at < numbers {
                number = self.pages[(at / 4) as usize].0.to_le_bytes();
                (&number, (at % 4) as usize)
            } else {
                let at = at - numbers;
                match self.pages.get((at / BLOCK as u64) as usize) {
                    Some((_, page)) => (*page, (at % BLOCK as u64) as usize),
                    None => break,
                }
            };
            let len = (part.len() - skip).min(out.len() - done);
            out[done..done + len].copy_from_slice(&part[skip..skip + len]);
            done += len;
        }
        done
    }
}

/// A save on its way. Fill [`Incoming::space`] and tell [`Incoming::filled`];
/// whenever that asks for it, [`Incoming::wait_turn`] and [`Incoming::write`].
/// Once there is no space although nothing has to be written,
/// [`Incoming::finish`]. Dropped before that, the save never happened and its
/// room on disk is given back.
pub struct Incoming<'a> {
    session: &'a mut Session,
    head: SaveHead,
    record: Record,
    /// The record from byte `written` on, up to the length of a piece; all of a
    /// small one.
    piece: Vec<u8>,
    /// Validated numbers for the waiting index, only if the save can stay in the log.
    numbers: Vec<u32>,
    filled: usize,
    /// How much of the record is behind `piece`.
    written: u64,
    unflushed: usize,
    /// Held back until the end: without it, the pieces in the log are no save.
    start: Option<Box<crate::format::Block>>,
    sum: Option<RecordSum>,
    turn: Option<u64>,
}

impl std::fmt::Debug for Incoming<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Incoming")
            .field("head", &self.head)
            .field("written", &self.written)
            .field("filled", &self.filled)
            .finish_non_exhaustive()
    }
}

impl<'a> Incoming<'a> {
    pub(crate) fn new(session: &'a mut Session, head: SaveHead) -> Result<Self, Error> {
        let record = {
            let state = session.shared.lock();
            session
                .check_save(&state, &head)?
                .next(head.size, head.count)
        };
        let mut piece = vec![0; piece_len().min(record.len() as usize)];
        piece[..RECORD_HEAD].copy_from_slice(&record.encode());
        Ok(Self {
            session,
            head,
            record,
            piece,
            numbers: if record.len() <= log_limit() {
                vec![0; record.count as usize]
            } else {
                Vec::new()
            },
            filled: RECORD_HEAD,
            written: 0,
            unflushed: 0,
            start: None,
            sum: None,
            turn: None,
        })
    }

    /// Where the content goes next: first the number of every page as four
    /// little-endian bytes, then every page. Empty once all of it is there, and
    /// while a full piece waits for [`Incoming::write`].
    pub fn space(&mut self) -> &mut [u8] {
        let numbers = RECORD_HEAD as u64 + u64::from(self.record.count) * 4;
        let mut at = self.written + self.filled as u64;
        if at == numbers {
            // Zeros up to the first page; a new piece starts out with them too.
            at = self.record.head_len();
            self.filled = (at - self.written) as usize;
        }
        let end = if at < numbers {
            numbers
        } else {
            self.record.len()
        };
        let end = usize::try_from(end - self.written).unwrap_or(usize::MAX);
        let end = end.min(self.piece.len());
        &mut self.piece[self.filled..end]
    }

    /// The first `len` bytes of [`Incoming::space`] are there. Returns whether
    /// a piece is full and has to be written. Refuses more than there was space
    /// for, and a page number that is 0 or beyond the size.
    pub fn filled(&mut self, len: usize) -> Result<bool, Error> {
        if len > self.space().len() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        }
        let numbers = RECORD_HEAD as u64 + u64::from(self.record.count) * 4;
        // Checks every number once its last byte is there.
        let from = self.written + self.filled as u64;
        let to = (from + len as u64).min(numbers);
        let whole = |at: u64| at - at % 4;
        for at in (whole(from)..whole(to.max(from))).step_by(4) {
            let page = crate::format::u32_at(&self.piece, (at - self.written) as usize);
            if page == 0 || page > self.head.size {
                return Err(Refusal::PageOutOfRange {
                    page,
                    size: self.head.size,
                }
                .into());
            }
            if !self.numbers.is_empty() {
                self.numbers[(at as usize - RECORD_HEAD) / 4] = page;
            }
        }
        self.filled += len;
        self.space();
        Ok(self.filled == self.piece.len()
            && self.written + (self.filled as u64) < self.record.len())
    }

    /// Waits for another save of the store that is on its way: the pieces of
    /// both belong in the same place.
    pub fn wait_turn(&mut self) -> Result<(), Error> {
        if self.turn.is_some() {
            return Ok(());
        }
        let shared = &self.session.shared;
        let mut state = shared.wait_while(shared.lock(), |s| {
            s.arriving.is_some() && self.session.check_save(s, &self.head).is_ok()
        });
        self.session.check_save(&state, &self.head)?;
        self.turn = Some(state.take_turn());
        Ok(())
    }

    /// Writes the full piece, or the last one, to the log once it is this save's
    /// turn. A piece that is not full yet or could not be written can be written
    /// later; after a failed flush or a refusal the save is over.
    pub fn write(&mut self) -> Result<(), Error> {
        if self.filled < self.piece.len() && self.written + (self.filled as u64) < self.record.len()
        {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        self.wait_turn()?;
        let piece = &self.piece[..self.filled];
        let mut skip = 0;
        if self.written == 0 {
            let mut start = [0; BLOCK];
            start.copy_from_slice(&piece[..BLOCK]);
            self.start = Some(Box::new(start));
            skip = BLOCK;
        }
        let mut state = self.session.shared.lock();
        self.check(&state)?;
        let store = state.store.as_mut().ok_or(Error::Broken)?;
        if self.written == 0 {
            store.prepare_log()?;
        }
        store.write_piece(&piece[skip..], self.written + skip as u64)?;
        // Only now: a piece that failed is written again.
        match &mut self.sum {
            Some(sum) => sum.add(piece),
            none => *none = Some(RecordSum::new(piece)),
        }
        self.unflushed += self.filled;
        if self.unflushed >= flush_len() {
            self.unflushed = 0;
            if let Err(e) = store.flush_pieces() {
                // Without a store, nothing else gives their room back.
                let _ = store.drop_pieces();
                state.store = None;
                self.session.shared.changed.notify_all();
                return Err(e.into());
            }
        }
        drop(state);
        self.written += self.filled as u64;
        self.filled = 0;
        self.piece.fill(0);
        Ok(())
    }

    /// The store, if the pieces written so far still lie where they belong.
    fn check<'s>(&self, state: &'s State) -> Result<&'s crate::store::Store, Error> {
        let store = self.session.check_save(state, &self.head)?;
        let whole_in_memory = self.written == 0 && self.turn.is_none();
        if whole_in_memory || (state.arriving == self.turn && store.is_next(&self.record)) {
            return Ok(store);
        }
        Err(Error::Broken)
    }

    /// Returns the number of this save once it is flushed to disk.
    pub fn finish(mut self) -> Result<u64, Error> {
        // Steps over the zeros behind the numbers.
        self.space();
        if self.written + self.filled as u64 != self.record.len() {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        if self.turn.is_some() && self.filled > 0 {
            self.write()?;
        }
        let shared = std::sync::Arc::clone(&self.session.shared);
        let mut state = shared.lock();
        self.check(&state)?;
        let store = state.store.as_mut().ok_or(Error::Broken)?;
        let start: &mut [u8] = match &mut self.start {
            Some(start) => &mut **start,
            None => {
                // The store may have started a new round since the save began.
                self.record = store.next(self.head.size, self.head.count);
                self.piece[..RECORD_HEAD].copy_from_slice(&self.record.encode());
                &mut self.piece[..self.filled]
            }
        };
        self.sum
            .take()
            .unwrap_or_else(|| RecordSum::new(start))
            .put_into(start);
        if let Err(e) = store.commit(&self.record, start, &self.numbers) {
            state.store = None;
            shared.changed.notify_all();
            return Err(e.into());
        }
        (self.session.last, self.session.size) = (store.last, store.size);
        if self.turn.take().is_some() {
            state.arriving = None;
        }
        shared.changed.notify_all();
        Ok(self.session.last)
    }
}

impl Drop for Incoming<'_> {
    fn drop(&mut self) {
        let mut state = self.session.shared.lock();
        if self.turn.is_some() && state.arriving == self.turn {
            state.end_turn();
            self.session.shared.changed.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;
    use crate::{Storage, PAGE_SIZE};

    #[test]
    fn a_copy_from_any_byte_on_is_that_part_of_the_content() {
        let (one, two) = ([7; PAGE_SIZE], [8; PAGE_SIZE]);
        let mut content = [0x0403_0201u32, 0x0807_0605].map(u32::to_le_bytes).concat();
        content.extend(one);
        content.extend(two);
        let (done, is_done) = mpsc::channel();
        // A copy that does not end must not hold the test.
        std::thread::spawn(move || {
            let save = Save {
                store: StoreId::from_bytes([1; 16]),
                owner: 1,
                last: 0,
                size: 1,
                pages: vec![(0x0403_0201, &one), (0x0807_0605, &two)],
            };
            let end = content.len();
            for at in (0..20)
                .chain(PAGE_SIZE..PAGE_SIZE + 20)
                .chain(end - 3..end + 3)
            {
                for len in [1, 3, 11, 5000, 2 * PAGE_SIZE + 100] {
                    let mut out = vec![0xee; len];
                    let copied = save.copy(at as u64, &mut out);
                    let rest = &content[at.min(end)..];
                    assert_eq!(copied, len.min(rest.len()));
                    assert_eq!(out[..copied], rest[..copied]);
                    assert!(out[copied..].iter().all(|b| *b == 0xee));
                }
            }
            done.send(()).unwrap();
        });
        is_done.recv_timeout(Duration::from_secs(20)).unwrap();
    }

    /// Pieces of another turn, or of another record, must not become part of it.
    #[test]
    fn a_save_goes_on_only_in_its_turn_and_as_the_next_record() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../target/tmp/turn-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let storage = Storage::open(&root).unwrap();
        let worker = storage.create_worker().unwrap();
        let store = storage.create_store(worker).unwrap();
        let owner = storage.claim(worker, store).unwrap();
        let mut session = storage.open_store(worker, store, owner).unwrap();
        let shared = std::sync::Arc::clone(&session.shared);
        let head = SaveHead {
            store,
            owner,
            last: 0,
            size: 1,
            count: 1,
        };
        let mut incoming = session.begin_save(head).unwrap();
        let goes_on = |incoming: &Incoming<'_>| match incoming.check(&shared.lock()) {
            Ok(_) => true,
            Err(Error::Broken) => false,
            Err(e) => panic!("{e}"),
        };
        assert!(goes_on(&incoming));
        incoming.wait_turn().unwrap();
        assert!(goes_on(&incoming));
        let turn = incoming.turn;
        for other in [None, turn.map(|turn| turn + 1)] {
            shared.lock().arriving = other;
            assert!(!goes_on(&incoming));
        }
        shared.lock().arriving = turn;
        let record = incoming.record;
        incoming.record.number += 1;
        assert!(!goes_on(&incoming));
        incoming.record = record;
        incoming.record.salt.0[0] ^= 1;
        assert!(!goes_on(&incoming));
        incoming.record = record;
        assert!(goes_on(&incoming));
        drop(incoming);
        drop(session);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
