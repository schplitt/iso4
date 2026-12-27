//! Fixture for the mutation report.

use iso4_core::fixture::{below, tell};
use iso4_sqlite::after;

#[test]
fn fixture() {
    let _ = after(1, 2);
    let _ = after(2, 2);
    let _ = after(3, 2);
    let _ = below(1, 2);
    let _ = below(2, 2);
    let _ = below(3, 2);
    tell();
}
