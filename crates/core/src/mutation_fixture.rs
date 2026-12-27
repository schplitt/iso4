//! Throwaway fixture for the mutation report.

/// Noticed by a test of this crate.
pub fn own(a: u32, b: u32) -> bool {
    a < b
}

/// Noticed only by a test of the server crate.
pub fn by_server(a: u32, b: u32) -> bool {
    a < b
}

/// Called by a test that checks nothing.
pub fn unseen(a: u32, b: u32) -> bool {
    a < b
}

/// One test fails at once without it, another one waits for it forever.
pub fn ready() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutation_fixture_own() {
        own(1, 2);
    }

    #[test]
    fn mutation_fixture_unseen() {
        unseen(1, 2);
    }

    #[test]
    fn mutation_fixture_ready() {
        ready();
    }

    #[test]
    fn mutation_fixture_waits() {
        while false {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
