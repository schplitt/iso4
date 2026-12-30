//! The storage side of a database: it holds the files and checks every save.
//! It knows pages, not SQL.
//!
//! A store lies under `data/<worker id>/<store id>/`. Both ids are 16
//! random bytes, so none comes twice in practice.
//!
//! - `owner` holds the owner number and whether the store is deleted. It is
//!   only ever replaced as a whole, so both change in one step.
//! - `pages` holds the database.
//! - `log` holds the saves since it last started over. Some or all of them may be in
//!   `pages` too.
//!
//! [`Storage::claim`] raises the owner number, which shuts out every session
//! of an earlier one. Who may claim is up to the caller.
//!
//! [`Storage::delete_store`] marks a store deleted for good. Its data stays on
//! disk.
//!
//! # When a save counts
//!
//! A save is one record in `log`, flushed before [`Session::save`] returns its
//! number. Its pages go to `pages`, without a flush, only once something behind it in
//! `log` is flushed: the next save or a mark. Every few megabytes `pages` is
//! flushed and `log` starts over.
//!
//! If `pages` may lack something, opening a store first writes a new `log` and then
//! brings `pages` up to date from it (DESIGN.md §18.3).
//!
//! A large save reaches the log in pieces. Its first block is written last.
//!
//! If the last save in `log` is damaged on disk and nothing behind it shows that it
//! was whole, opening cannot tell it from one that a crash cut off and goes back to
//! the save before it.
//!
//! A failed write of an incoming piece can be retried. After any other failed write
//! or a failed flush of a save no present session of the store reads or saves
//! any more (see [`Error::Broken`]). A new one loads the store from disk again. The failed
//! write or flush by itself loses nothing confirmed, also when the disk is full:
//!
//! - an error before the log is flushed: the save did not happen, or, if its
//!   record did reach the disk, it shows up whole at the next opening;
//! - an error after that: the save exists although it was answered with one,
//!   unless its record is damaged;
//! - opening can fail for lack of room ([`Error::DiskFull`]) and works once
//!   there is some.

mod disk;
mod error;
#[cfg(feature = "faults")]
pub mod faults;
mod format;
mod id;
mod save;
mod storage;
mod store;

pub use error::{Error, LinkError, Refusal};
pub use id::{ParseIdError, StoreId, WorkerId};
pub use save::{Incoming, Save, SaveHead};
pub use storage::{Session, Storage};

pub const PAGE_SIZE: usize = 4096;

pub type Page = [u8; PAGE_SIZE];

/// A store opened by one owner, here or in another process.
pub trait OpenStore: Send {
    fn store(&self) -> StoreId;
    fn owner(&self) -> u64;
    /// The number of the last save this side knows.
    fn last(&self) -> u64;
    /// The size of the database after that save, in pages.
    fn size(&self) -> u32;
    fn read(&self, page: u32, out: &mut Page) -> Result<(), Error>;
    /// Returns the number of this save once it is flushed to disk. The save may
    /// exist even after [`Error::Io`], [`Error::DiskFull`] or [`LinkError::Unconfirmed`].
    /// The log can roll over after the save is flushed.
    /// [`LinkError::Unconfirmed`] says what opening the store again can tell.
    fn save(&mut self, save: &Save<'_>) -> Result<u64, Error>;
}

impl OpenStore for Session {
    fn store(&self) -> StoreId {
        self.store()
    }

    fn owner(&self) -> u64 {
        self.owner()
    }

    fn last(&self) -> u64 {
        self.last()
    }

    fn size(&self) -> u32 {
        self.size()
    }

    fn read(&self, page: u32, out: &mut Page) -> Result<(), Error> {
        self.read(page, out)
    }

    fn save(&mut self, save: &Save<'_>) -> Result<u64, Error> {
        self.save(save)
    }
}
