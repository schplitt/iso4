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
//! After that the pages go to `pages` without a flush; opening a store brings
//! `pages` up to date from `log`. Every few megabytes `pages` is flushed and
//! `log` starts over.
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
mod storage;
mod store;

pub use error::{Error, Refusal};
pub use id::{ParseIdError, StoreId, WorkerId};
pub use storage::{Session, Storage};
pub use store::Save;

pub const PAGE_SIZE: usize = 4096;

pub type Page = [u8; PAGE_SIZE];
