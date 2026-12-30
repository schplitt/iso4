//! Saves, refusals and damaged files, through the public API.

#![expect(clippy::unwrap_used, reason = "test helpers")]

mod side;
const REMOTE: bool = true;
const FULL_SIZE: bool = true;
include!("../../storage/tests/cases/store.rs");
