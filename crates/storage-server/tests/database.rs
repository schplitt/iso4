//! SQLite on a storage session.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

#[path = "../../sqlite/tests/common/mod.rs"]
mod common;

mod side;
const FULL_SIZE: bool = false;
include!("../../sqlite/tests/cases/database.rs");
