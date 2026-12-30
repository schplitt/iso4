//! Lets each change of one store's life on disk fail once, then opens the store again
//! without further errors.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

#[path = "../../storage/tests/common/mod.rs"]
mod common;

mod side;
const FULL_SIZE: bool = false;
include!("../../storage/tests/cases/faults.rs");
