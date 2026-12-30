//! What a power loss can leave behind. Every change on disk is recorded; for
//! many moments the test builds directories that a disk could hold if the power
//! went out right then, and opens them.
//!
//! The model: a flushed change is there. Any other may be there, be missing, or
//! be there in part. A flush that fails writes some or none of what it should
//! have written; what is missing then never comes back, though the running process
//! still reads it. A failed flush of a directory is tried both ways: all changed names
//! are there, or none ever is. A rename is one step. The model in `opening.rs` also
//! has changes that come back later.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

#[path = "../../storage/tests/common/mod.rs"]
mod common;

mod side;
const FULL_SIZE: bool = false;
include!("../../storage/tests/cases/power.rs");
