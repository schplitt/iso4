//! SQLite on a storage session.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

mod side;
include!("cases/database.rs");
