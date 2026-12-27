//! Fixture for the mutation report.

pub use iso4_storage::before;

/// Tested here.
pub fn enough(rows: u32, wanted: u32) -> bool {
    rows >= wanted
}

/// Tested only by `iso4-server`.
pub fn after(a: u32, b: u32) -> bool {
    a > b
}
