//! Planted for a trial.

/// Takes `n` megabytes.
pub fn take(n: usize) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < n {
        out.push(vec![1; 1 << 20]);
        at += 1;
    }
    out
}

/// Counts to `n`.
pub fn count(n: usize) -> usize {
    let mut at = 0;
    while at < n {
        at += 1;
    }
    at
}

/// Nothing tests this.
pub fn untested(n: usize) -> usize {
    n + 1
}

#[cfg(test)]
mod tests {
    #[test]
    fn takes() {
        assert_eq!(super::take(200).len(), 200);
    }

    #[test]
    fn counts() {
        assert_eq!(super::count(3), 3);
    }
}
