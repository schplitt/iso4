//! Other code changed SQLite's settings and shut it down before the setup. One test in a
//! process of its own: settings count for the whole process and outlive a shutdown.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

#[path = "../../sqlite/tests/common/mod.rs"]
mod common;

mod side;
const FULL_SIZE: bool = false;
include!("../../sqlite/tests/cases/earlier_settings.rs");
