//! The bytes on disk. Numbers are little-endian. Every file starts with the
//! format version, then its kind and the ids of its worker and store.

use std::fmt;
use std::path::Path;

use sha2::{Digest as _, Sha256};

use crate::error::Error;
use crate::id::random_bytes;
use crate::{StoreId, WorkerId, PAGE_SIZE};

pub const VERSION: u32 = 1;

pub const BLOCK: usize = PAGE_SIZE;
pub type Block = [u8; BLOCK];

/// Where the done sign lies in the log: behind its head and the two slots.
pub const DONE: u64 = 3 * BLOCK as u64;

/// Where the records start.
pub const FRONT: u64 = 4 * BLOCK as u64;

const HEAD: usize = 40;
pub const SUM: usize = 32;
pub const OWNER_FILE: usize = HEAD + 12 + SUM;

#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Owner,
    Pages,
    Log,
}

impl Kind {
    fn tag(self) -> &'static [u8; 4] {
        match self {
            Self::Owner => b"OWNR",
            Self::Pages => b"PAGE",
            Self::Log => b"SLOG",
        }
    }
}

/// Whose files these are.
#[derive(Clone, Copy, Debug)]
pub struct Ids {
    pub worker: WorkerId,
    pub store: StoreId,
}

pub fn damaged(file: &Path, what: &'static str) -> Error {
    Error::Damaged {
        file: file.into(),
        what: what.into(),
    }
}

/// The start of a file, in a block of its own size.
pub fn head<const N: usize>(kind: Kind, ids: Ids) -> [u8; N] {
    let mut out = [0; N];
    put(&mut out, 0, &VERSION.to_le_bytes());
    put(&mut out, 4, kind.tag());
    put(&mut out, 8, ids.worker.bytes());
    put(&mut out, 24, ids.store.bytes());
    out
}

pub fn check_head(bytes: &[u8], file: &Path, kind: Kind, ids: Ids) -> Result<(), Error> {
    let version = u32_at(bytes, 0);
    if version != VERSION {
        return Err(Error::UnknownFormat {
            file: file.into(),
            version,
        });
    }
    if bytes[..HEAD] != head::<HEAD>(kind, ids) {
        return Err(damaged(file, "it belongs to something else"));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub struct Owner {
    /// 0 at first; a claim and the deletion raise it.
    pub number: u64,
    pub deleted: bool,
}

impl Owner {
    pub fn encode(self, ids: Ids) -> [u8; OWNER_FILE] {
        let mut out = head(Kind::Owner, ids);
        put(&mut out, HEAD, &self.number.to_le_bytes());
        put(&mut out, HEAD + 8, &u32::from(self.deleted).to_le_bytes());
        let sum = Sha256::digest(&out[..HEAD + 12]);
        put(&mut out, HEAD + 12, &sum);
        out
    }

    pub fn decode(bytes: &[u8], file: &Path, ids: Ids) -> Result<Self, Error> {
        if bytes.len() < 4 {
            return Err(damaged(file, "it is too short"));
        }
        if u32_at(bytes, 0) == VERSION && bytes.len() != OWNER_FILE {
            return Err(damaged(file, "it has the wrong length"));
        }
        check_head(bytes, file, Kind::Owner, ids)?;
        if Sha256::digest(&bytes[..HEAD + 12])[..] != bytes[HEAD + 12..] {
            return Err(damaged(file, "wrong checksum"));
        }
        Ok(Self {
            number: u64_at(bytes, HEAD),
            deleted: u32_at(bytes, HEAD + 8) != 0,
        })
    }
}

/// The random bytes of one round of the log. `Debug` hides them: a page made with
/// them could look like the start of a record.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Salt(pub [u8; 16]);

impl Salt {
    pub fn random() -> std::io::Result<Self> {
        random_bytes().map(Self)
    }
}

impl fmt::Debug for Salt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Salt")
    }
}

/// The last flushed save at the start of a log round. The two slots are written
/// and flushed in turn, so a power loss leaves one of them whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    /// Rises by one each time the log starts over or is repaired.
    pub seq: u64,
    /// The number of that save, and its size.
    pub last: u64,
    pub size: u32,
    /// Marks the records written under this slot, so older ones never count.
    pub salt: Salt,
}

impl Slot {
    const FIELDS: usize = 36;

    fn sum(ids: Ids, fields: &[u8]) -> [u8; SUM] {
        let mut h = Sha256::new();
        h.update(head::<HEAD>(Kind::Log, ids));
        h.update(fields);
        h.finalize().into()
    }

    pub fn encode(&self, ids: Ids) -> Block {
        let mut out = [0; BLOCK];
        put(&mut out, 0, &self.seq.to_le_bytes());
        put(&mut out, 8, &self.last.to_le_bytes());
        put(&mut out, 16, &self.size.to_le_bytes());
        put(&mut out, 20, &self.salt.0);
        let sum = Self::sum(ids, &out[..Self::FIELDS]);
        put(&mut out, Self::FIELDS, &sum);
        out
    }

    /// `None` when the checksum is wrong.
    pub fn decode(block: &Block, ids: Ids) -> Option<Self> {
        let sum = Self::sum(ids, &block[..Self::FIELDS]);
        (block[Self::FIELDS..Self::FIELDS + SUM] == sum).then(|| Self {
            seq: u64_at(block, 0),
            last: u64_at(block, 8),
            size: u32_at(block, 16),
            salt: Salt(array_at(block, 20)),
        })
    }
}

/// Says that when it was written, these were flushed: both slots of its round,
/// the directory entry of this log, and `pages` with every save up to `last`. It
/// has no flush of its own; without it the next opening only does more.
#[derive(Clone, Copy, Debug)]
pub struct Done {
    pub seq: u64,
    pub salt: Salt,
    pub last: u64,
}

const DONE_TAG: &[u8; 4] = b"DONE";
/// Not where a slot has it: a sign in the place of a slot must not pass as one.
const DONE_SUM: usize = Slot::FIELDS + 4;

impl Done {
    pub fn encode(&self, ids: Ids) -> Block {
        let mut out = [0; BLOCK];
        put(&mut out, 0, DONE_TAG);
        put(&mut out, 4, &self.seq.to_le_bytes());
        put(&mut out, 12, &self.salt.0);
        put(&mut out, 28, &self.last.to_le_bytes());
        let sum = Slot::sum(ids, &out[..DONE_SUM]);
        put(&mut out, DONE_SUM, &sum);
        out
    }

    /// `None` when it is no sign, its checksum is wrong or it is of another round
    /// than `slot`.
    pub fn decode(block: &Block, ids: Ids, slot: &Slot) -> Option<Self> {
        let sum = Slot::sum(ids, &block[..DONE_SUM]);
        let done = Self {
            seq: u64_at(block, 4),
            salt: Salt(array_at(block, 12)),
            last: u64_at(block, 28),
        };
        (block[..4] == *DONE_TAG
            && block[DONE_SUM..DONE_SUM + SUM] == sum
            && done.seq == slot.seq
            && done.salt == slot.salt)
            .then_some(done)
    }
}

/// The head of one save in the log. The page numbers follow it, padded to whole
/// blocks, then the pages.
#[derive(Clone, Copy, Debug)]
pub struct Record {
    pub store: StoreId,
    pub owner: u64,
    pub number: u64,
    pub seq: u64,
    pub salt: Salt,
    /// The size of the database after the save, in pages.
    pub size: u32,
    /// How many pages the save has.
    pub count: u32,
}

const RECORD_TAG: &[u8; 4] = b"SAVE";
const RECORD_SEQ: usize = 36;
const RECORD_SUM: usize = 68;
/// Where the page numbers start.
pub const RECORD_HEAD: usize = RECORD_SUM + SUM;

impl Record {
    /// Everything before the pages.
    pub fn head_len(&self) -> u64 {
        (RECORD_HEAD as u64 + u64::from(self.count) * 4).next_multiple_of(BLOCK as u64)
    }

    pub fn len(&self) -> u64 {
        self.head_len() + u64::from(self.count) * BLOCK as u64
    }

    /// What stands before the page numbers, without the checksum.
    pub fn encode(&self) -> [u8; RECORD_HEAD] {
        let mut out = [0; RECORD_HEAD];
        put(&mut out, 0, RECORD_TAG);
        put(&mut out, 4, self.store.bytes());
        put(&mut out, 20, &self.owner.to_le_bytes());
        put(&mut out, 28, &self.number.to_le_bytes());
        put(&mut out, 36, &self.seq.to_le_bytes());
        put(&mut out, 44, &self.salt.0);
        put(&mut out, 60, &self.size.to_le_bytes());
        put(&mut out, 64, &self.count.to_le_bytes());
        out
    }

    #[cfg(test)]
    /// The whole record, ready to be written.
    pub fn test_record(&self, pages: &[(u32, &crate::Page)]) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len() as usize);
        out.extend(RECORD_TAG);
        out.extend(self.store.bytes());
        out.extend(self.owner.to_le_bytes());
        out.extend(self.number.to_le_bytes());
        out.extend(self.seq.to_le_bytes());
        out.extend(self.salt.0);
        out.extend(self.size.to_le_bytes());
        out.extend(self.count.to_le_bytes());
        out.extend([0; SUM]);
        for (no, _) in pages {
            out.extend(no.to_le_bytes());
        }
        out.resize(self.head_len() as usize, 0);
        for (_, page) in pages {
            out.extend(*page);
        }
        let sum = Sha256::digest(&out);
        put(&mut out, RECORD_SUM, &sum);
        out
    }

    /// Behind the last save it proves that this one was whole: a record without
    /// pages that repeats its number. It is no save itself.
    pub fn mark(&self) -> Vec<u8> {
        let mut block = vec![0; BLOCK];
        block[..RECORD_HEAD].copy_from_slice(&Self { count: 0, ..*self }.encode());
        RecordSum::new(&block).put_into(&mut block);
        block
    }

    /// What the block claims to be; only [`RecordSum`] tells whether it is.
    pub fn decode(block: &Block, ids: Ids) -> Option<Self> {
        let ours = block[..4] == *RECORD_TAG && block[4..20] == *ids.store.bytes();
        ours.then(|| Self {
            store: ids.store,
            owner: u64_at(block, 20),
            number: u64_at(block, 28),
            seq: u64_at(block, RECORD_SEQ),
            salt: Salt(array_at(block, RECORD_SEQ + 8)),
            size: u32_at(block, 60),
            count: u32_at(block, 64),
        })
    }

    /// Whether it says that it belongs to the round of this slot.
    pub fn follows(&self, slot: &Slot) -> bool {
        self.seq == slot.seq && self.salt == slot.salt
    }

    /// Moves the save with this head to the round of another slot. The checksum is
    /// wrong until [`RecordSum::put_into`].
    pub fn move_head(head: &mut [u8], slot: &Slot) {
        put(head, RECORD_SEQ, &slot.seq.to_le_bytes());
        put(head, RECORD_SEQ + 8, &slot.salt.0);
    }

    /// Whether the page numbers in this block of the head, `from` bytes behind its
    /// start, can be right.
    pub fn numbers_fit(&self, block: &Block, from: usize) -> bool {
        let start = RECORD_HEAD.max(from);
        let end = (RECORD_HEAD + self.count as usize * 4).min(from + BLOCK);
        block[start - from..end - from]
            .as_chunks()
            .0
            .iter()
            .all(|no| (1..=self.size).contains(&u32::from_le_bytes(*no)))
    }
}

pub fn block_sum(block: &Block) -> [u8; SUM] {
    Sha256::digest(block).into()
}

/// The checksum of a record, piece by piece from its start. The place of the
/// checksum itself counts as zeros.
#[derive(Clone, Debug)]
pub struct RecordSum(Sha256);

impl RecordSum {
    /// `start` is at least [`RECORD_HEAD`] bytes.
    pub fn new(start: &[u8]) -> Self {
        let mut hash = Sha256::new();
        hash.update(&start[..RECORD_SUM]);
        hash.update([0; SUM]);
        hash.update(&start[RECORD_HEAD..]);
        Self(hash)
    }

    pub fn add(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub fn matches(self, start: &Block) -> bool {
        self.0.finalize()[..] == start[RECORD_SUM..RECORD_HEAD]
    }

    pub fn put_into(self, start: &mut [u8]) {
        put(start, RECORD_SUM, &self.0.finalize());
    }
}

fn put(out: &mut [u8], at: usize, bytes: &[u8]) {
    out[at..at + bytes.len()].copy_from_slice(bytes);
}

fn array_at<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    let mut out = [0; N];
    out.copy_from_slice(&bytes[at..at + N]);
    out
}

pub fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(array_at(bytes, at))
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(array_at(bytes, at))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_done_sign_counts_only_whole_and_in_its_round() {
        let ids = Ids {
            worker: "wrk_00000000000000000000000000000001".parse().unwrap(),
            store: "sto_00000000000000000000000000000002".parse().unwrap(),
        };
        let slot = Slot {
            seq: 3,
            last: 4,
            size: 5,
            salt: Salt([6; 16]),
        };
        let done = Done {
            seq: 3,
            salt: Salt([6; 16]),
            last: 7,
        };
        let sign = done.encode(ids);
        // Written out, so that no build looks for the checksum elsewhere.
        assert_eq!(sign[36..40], [0; 4]);
        assert_ne!(sign[40..72], [0; 32]);
        assert!(sign[72..].iter().all(|byte| *byte == 0));
        assert_eq!(Done::decode(&sign, ids, &slot).unwrap().last, 7);
        assert_eq!(Slot::decode(&slot.encode(ids), ids), Some(slot));
        assert_eq!(Slot::decode(&sign, ids), None);
        for at in 0..DONE_SUM + SUM {
            let mut damaged = sign;
            damaged[at] ^= 1;
            assert!(Done::decode(&damaged, ids, &slot).is_none(), "{at}");
        }
        assert!(Done::decode(&sign, ids, &Slot { seq: 4, ..slot }).is_none());
        let salt = Salt([7; 16]);
        assert!(Done::decode(&sign, ids, &Slot { salt, ..slot }).is_none());
    }

    #[test]
    fn page_numbers_fit_from_one_to_the_size() {
        let record = Record {
            store: "sto_00000000000000000000000000000002".parse().unwrap(),
            owner: 1,
            number: 1,
            seq: 1,
            salt: Salt([0; 16]),
            size: 9,
            count: 2,
        };
        // Behind the last number anything may stand.
        for (numbers, fit) in [([1, 9, 10], true), ([0, 9, 1], false), ([1, 10, 1], false)] {
            let mut block = [0; BLOCK];
            for (i, no) in numbers.iter().enumerate() {
                put(&mut block, RECORD_HEAD + i * 4, &u32::to_le_bytes(*no));
            }
            assert_eq!(record.numbers_fit(&block, 0), fit, "{numbers:?}");
        }
    }
}
