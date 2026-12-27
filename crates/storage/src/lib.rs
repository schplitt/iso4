//! The storage side of a database: it holds the files and checks every save.
//! It knows pages, not SQL.
//!
//! A store lies under `data/<worker id>/<store id>/`. Both ids are random and
//! never used again.
//!
//! - `owner` holds the owner number and whether the store is deleted. It is
//!   only ever replaced as a whole, so both change in one step.
//! - `pages` holds the database.
//! - `log` holds the saves since `pages` was last flushed.
//!
//! [`Storage::claim`] raises the owner number, which shuts out every session
//! of an earlier one. Who may claim is up to the caller.
//!
//! [`Storage::delete_store`] marks a store deleted for good. Its data stays on
//! disk.
//!
//! # When a save counts
//!
//! A save is one record in `log`, flushed before [`Session::save`] returns.
//! Its pages go to `pages`, without a flush, only after the next save is in
//! `log`; opening a store brings `pages` up to date from `log`. Every few
//! megabytes `pages` is flushed and `log` starts over.
//!
//! If the last save in `log` is damaged on disk, opening cannot tell it from
//! one that a crash cut off and goes back to the save before it.
//!
//! A large save reaches the log in pieces while it arrives, see [`Incoming`].
//! The start of its record is written last, and without it the pieces mean
//! nothing. No save is ever in memory as a whole.
//!
//! After a failed write or flush a store answers [`Error::Broken`] until it is
//! opened again. Nothing confirmed is lost, also when the disk is full:
//!
//! - an error before the log is flushed: the save did not happen, or, if its
//!   record did reach the disk, it shows up whole at the next opening;
//! - an error after that: the save exists although it was answered with one;
//! - opening can fail for lack of room and works once there is some.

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
    /// Returns the number of this save once it is flushed to disk. After
    /// [`Error::Io`] or [`LinkError::Unconfirmed`] it may exist all the same;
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
