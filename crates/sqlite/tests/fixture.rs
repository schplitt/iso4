//! Fixture for the mutation report.

use iso4_sqlite::{before, enough};

#[test]
fn fixture() {
    let _ = before(1, 2);
    let _ = before(2, 2);
    let _ = before(3, 2);
    let _ = enough(1, 2);
    let _ = enough(2, 2);
    let _ = enough(3, 2);
}
