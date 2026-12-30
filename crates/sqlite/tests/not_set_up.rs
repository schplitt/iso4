//! A database is refused before SQLite is set up. One test in a process of its own: the
//! setup counts for the whole process.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

include!("cases/sqlite_not_set_up_cases.rs");
