//! Fixture for the mutation report.

use iso4_sqlite::{before, enough};

#[test]
fn fixture() {
    assert_eq!(before(1, 2), true);
    assert_eq!(before(2, 2), false);
    assert_eq!(before(3, 2), false);
    assert_eq!(enough(1, 2), false);
    assert_eq!(enough(2, 2), true);
    assert_eq!(enough(3, 2), true);
}
