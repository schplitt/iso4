//! Fixture for the mutation report.

use iso4_storage::fits;

#[test]
fn fixture() {
    assert_eq!(fits(1, 2), true);
    assert_eq!(fits(2, 2), true);
    assert_eq!(fits(3, 2), false);
}
