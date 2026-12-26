//! Storage in the same process. `iso4-storage-server` runs the same cases with
//! two processes.

#![expect(clippy::unwrap_used, reason = "test helpers")]

#[path = "cases/store.rs"]
mod cases;
mod side;
