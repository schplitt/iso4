//! Opening a store when the power goes out, a flush fails or the disk is full, at
//! every step, and again at some steps of the next two. A model of the drive keeps
//! what can be read apart from what can be on it.
#![expect(clippy::unwrap_used, reason = "test helpers")]

mod side;
const FULL_SIZE: bool = false;
include!("../../storage/tests/cases/opening.rs");
