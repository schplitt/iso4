//! Throwaway fixture for the mutation report.

use iso4_core::mutation_fixture::by_server;

#[test]
fn mutation_fixture_by_server() {
    by_server(1, 2);
}
