//! SQLite cannot start. One test in a process of its own: the setup counts for the whole
//! process.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

include!("cases/sqlite_no_start_cases.rs");
