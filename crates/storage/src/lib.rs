//! Fixture for the mutation report.

/// Tested here.
pub fn fits(len: u32, room: u32) -> bool {
    len <= room
}

/// Tested only by `iso4-sqlite`.
pub fn before(a: u32, b: u32) -> bool {
    a < b
}
