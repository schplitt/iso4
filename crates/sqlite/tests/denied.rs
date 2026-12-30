//! In a process of its own: the memory limits it watches are those of the process.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

include!("cases/sqlite_denied_cases.rs");
