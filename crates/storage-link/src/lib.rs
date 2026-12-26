//! The connection to the storage program (`iso4-storage-server`).
//!
//! The sandbox process cannot connect to anything once it is locked, so the
//! storage program connects to it: an [`Endpoint`] is bound before the lock and
//! takes connections after it. [`Endpoint::open_store`] opens a store over one
//! of them; the [`RemoteSession`] it returns does what a session in the same
//! process does.
//!
//! [`Control`] is for whoever starts sandbox processes. It says which process
//! may use which workers, and creates, claims and deletes stores. A sandbox
//! process can do none of that.
//!
//! A connection that ends takes its session with it. Nothing connects again by
//! itself: open the store again, which also tells which save was the last one.

mod control;
mod endpoint;
pub mod message;
mod process;
mod time;

pub use control::Control;
pub use endpoint::{Endpoint, RemoteSession};
pub use process::ProcessStart;
pub use time::{connect, Deadline};
