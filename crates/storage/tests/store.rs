//! Saves, refusals and damaged files, through the public API.

#![expect(clippy::unwrap_used, reason = "test helpers")]

mod side;
const REMOTE: bool = false;
include!("cases/store.rs");
