//! Kills a process while it saves. That shows what a killed process leaves
//! behind; a power loss is tested in `iso4-storage`.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

include!("cases/sqlite_kill_cases.rs");
