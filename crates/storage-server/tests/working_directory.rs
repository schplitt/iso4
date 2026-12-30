//! A test file of its own: the working directory belongs to the whole process.

#![expect(clippy::unwrap_used, reason = "test helpers")]
mod side;
const FULL_SIZE: bool = false;
include!("../../storage/tests/cases/working_directory.rs");
