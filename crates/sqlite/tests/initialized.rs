//! SQLite already runs when it is to be set up. One test in a process of its own: the
//! setup counts for the whole process.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

include!("cases/sqlite_initialized_cases.rs");
