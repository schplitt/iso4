//! Runs the life of a store with SQL without errors, then again for each of its changes on
//! disk with that one failing, and looks at what is left without further errors.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

#[path = "../../sqlite/tests/common/mod.rs"]
mod common;

mod side;
const FULL_SIZE: bool = false;
include!("../../sqlite/tests/cases/faults.rs");
