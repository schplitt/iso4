//! Fixture for the mutation report.

use iso4_storage::fits;

#[test]
fn fixture() {
    let _ = fits(1, 2);
    let _ = fits(2, 2);
    let _ = fits(3, 2);
}
