//! A last save that is damaged on disk, and one that a crash cut off. The writes,
//! lengths, flushes and renames of `pages`, `log` and `log.new` are recorded. For the
//! moments that a test names, it builds the files as they could be then, with every
//! subset of the last save's pages in the file (of a save of more than four pages, the
//! ones from the fourth on count as one).
//!
//! Nothing is really killed and no power is cut: what could be left is put together
//! from the record. A cut-off log is tried with at most four versions of `pages`. An
//! old, longer end of it that comes back is not tried.
#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod side;
const FULL_SIZE: bool = false;
include!("../../storage/tests/cases/damage.rs");
