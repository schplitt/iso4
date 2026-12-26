//! The cases of `iso4-sqlite` with storage in a second process.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

#[path = "../../sqlite/tests/cases/database.rs"]
mod cases;
#[path = "../../sqlite/tests/common/mod.rs"]
mod common;
mod side;
