//! The bytes on disk. Numbers are little-endian. Every file starts with the
//! format version, then its kind and the ids of its worker and store.

use std::path::Path;

use sha2::{Digest as _, Sha256};

use crate::error::Error;
use crate::{StoreId, WorkerId, PAGE_SIZE};

const VERSION: u32 = 1;

pub const BLOCK: usize = PAGE_SIZE;
pub type Block = [u8; BLOCK];

/// Where the records start in the log: behind its head and the two slots.
pub const FRONT: u64 = 3 * BLOCK as u64;

const HEAD: usize = 40;
const SUM: usize = 32;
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
        what,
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
    /// 0 until the store is claimed for the first time.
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

/// Up to where `pages` is flushed. The log has two of them and overwrites the
/// older one, so one is always whole.
#[derive(Clone, Copy, Debug)]
pub struct Slot {
    /// Rises by one each time the log starts over.
    pub seq: u64,
    /// The last save `pages` holds, and its size then.
    pub last: u64,
    pub size: u32,
    /// Marks the records written under this slot, so older ones never count.
    pub salt: [u8; 16],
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
        put(&mut out, 20, &self.salt);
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
            salt: array_at(block, 20),
        })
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
    pub salt: [u8; 16],
    /// The size of the database after the save, in pages.
    pub size: u32,
    /// How many pages the save has.
    pub count: u32,
}

const RECORD_TAG: &[u8; 4] = b"SAVE";
const RECORD_SUM: usize = 68;
/// Where the page numbers start.
const RECORD_HEAD: usize = RECORD_SUM + SUM;

impl Record {
    pub fn head_len(&self) -> usize {
        (RECORD_HEAD + self.count as usize * 4).next_multiple_of(BLOCK)
    }

    pub fn len(&self) -> u64 {
        self.head_len() as u64 + u64::from(self.count) * BLOCK as u64
    }

    /// The whole record, ready to be written.
    pub fn encode(&self, pages: &[(u32, &crate::Page)]) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len() as usize);
        out.extend(RECORD_TAG);
        out.extend(self.store.bytes());
        out.extend(self.owner.to_le_bytes());
        out.extend(self.number.to_le_bytes());
        out.extend(self.seq.to_le_bytes());
        out.extend(self.salt);
        out.extend(self.size.to_le_bytes());
        out.extend(self.count.to_le_bytes());
        out.extend([0; SUM]);
        for (no, _) in pages {
            out.extend(no.to_le_bytes());
        }
        out.resize(self.head_len(), 0);
        for (_, page) in pages {
            out.extend(*page);
        }
        let sum = Sha256::digest(&out);
        put(&mut out, RECORD_SUM, &sum);
        out
    }

    /// What the block claims to be; only [`RecordSum`] tells whether it is.
    pub fn decode(block: &Block, ids: Ids) -> Option<Self> {
        let ours = block[..4] == *RECORD_TAG && block[4..20] == *ids.store.bytes();
        ours.then(|| Self {
            store: ids.store,
            owner: u64_at(block, 20),
            number: u64_at(block, 28),
            seq: u64_at(block, 36),
            salt: array_at(block, 44),
            size: u32_at(block, 60),
            count: u32_at(block, 64),
        })
    }

    pub fn page_numbers<'a>(&self, head: &'a [u8]) -> impl Iterator<Item = u32> + 'a {
        head[RECORD_HEAD..RECORD_HEAD + self.count as usize * 4]
            .as_chunks()
            .0
            .iter()
            .map(|no| u32::from_le_bytes(*no))
    }
}

/// Checks a record's checksum piece by piece: the whole head, then its pages.
pub struct RecordSum {
    hash: Sha256,
    expected: [u8; SUM],
}

impl RecordSum {
    pub fn new(head: &[u8]) -> Self {
        let mut hash = Sha256::new();
        hash.update(&head[..RECORD_SUM]);
        hash.update([0; SUM]);
        hash.update(&head[RECORD_HEAD..]);
        Self {
            hash,
            expected: array_at(head, RECORD_SUM),
        }
    }

    pub fn add(&mut self, page: &Block) {
        self.hash.update(page);
    }

    pub fn matches(self) -> bool {
        self.hash.finalize()[..] == self.expected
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

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(array_at(bytes, at))
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(array_at(bytes, at))
}
