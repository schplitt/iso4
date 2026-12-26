//! The cases of `iso4-storage` with storage in a second process.

#![expect(clippy::unwrap_used, reason = "test helpers")]

#[path = "../../storage/tests/cases/store.rs"]
mod cases;
mod side;
