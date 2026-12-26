//! Storage in the same process. `iso4-storage-server` runs the same cases with
//! two processes.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

#[path = "cases/database.rs"]
mod cases;
mod common;
mod side;
