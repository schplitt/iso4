//! Fixture for the mutation report.

use iso4_core::fixture::{below, tell};
use iso4_sqlite::after;

#[test]
fn fixture() {
    assert_eq!(after(1, 2), false);
    assert_eq!(after(2, 2), false);
    assert_eq!(after(3, 2), true);
    assert_eq!(below(1, 2), true);
    assert_eq!(below(2, 2), false);
    assert_eq!(below(3, 2), false);
    tell();
}
