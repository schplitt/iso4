//! A database is refused before SQLite is set up. One test in a process of its own: the
//! setup counts for the whole process.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

#[path = "../../sqlite/tests/common/mod.rs"]
mod common;

mod side;
const FULL_SIZE: bool = false;
include!("../../sqlite/tests/cases/not_set_up.rs");
