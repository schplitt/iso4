//! The container's memory limit and the capacity lines drawn from it.
//!
//! The lines are `limit − hostReserveMb` scaled down; they are compared
//! against this child's own RSS (`rss.rs`), never the container's usage.
//! The limit is read at the cgroup mount root (`/sys/fs/cgroup`), the
//! container-runtime convention, with the host total as fallback.

use std::sync::OnceLock;

/// What the Node host uses (~80 MB measured, plus margin), held back from the
/// limit. Mirrored by `index.ts` `DEFAULT_HOST_RESERVE_MB`: change both.
pub(crate) const DEFAULT_HOST_RESERVE_BYTES: u64 = 128 * 1024 * 1024;

/// `EngineOptions::host_reserve_bytes`, set once by `Engine::start`.
static HOST_RESERVE_BYTES: OnceLock<u64> = OnceLock::new();

pub fn host_reserve_bytes() -> u64 {
    HOST_RESERVE_BYTES
        .get()
        .copied()
        .unwrap_or(DEFAULT_HOST_RESERVE_BYTES)
}

pub(crate) fn set_host_reserve_bytes(bytes: u64) {
    let _ = HOST_RESERVE_BYTES.set(bytes);
}

/// The hard admission line: 90% of (limit − host reserve); a new isolate needs
/// child RSS + its heap cap at or below it. `0` = disabled.
pub fn admission_line_bytes() -> u64 {
    match limit_bytes() {
        Some(limit) => line_from(limit, host_reserve_bytes()),
        None => 0,
    }
}

fn line_from(limit_bytes: u64, reserve_bytes: u64) -> u64 {
    limit_bytes.saturating_sub(reserve_bytes) / 10 * 9
}

/// The derived warm budget: 80% of (limit − reserve) in whole MB, floored at
/// 64 MB (`true` when floored). Must equal `index.ts` `defaultMemoryBudgetMb`
/// while the TS host computes it; both run `testdata/default-budget.txt`.
pub(crate) fn default_budget_bytes(limit_bytes: u64, reserve_bytes: u64) -> (u64, bool) {
    const MB: f64 = 1024.0 * 1024.0;
    let budget_mb = ((limit_bytes as f64 / MB - reserve_bytes as f64 / MB) * 0.8).floor();
    if budget_mb < 64.0 {
        return (64 * 1024 * 1024, true);
    }
    (budget_mb as u64 * 1024 * 1024, false)
}

/// The container's memory limit and the source it was read from ("cgroup
/// v2" → "cgroup v1" → "host total"), read once. `None` only when even the
/// host total is unreadable.
pub fn limit_info() -> Option<(u64, &'static str)> {
    static LIMIT: OnceLock<Option<(u64, &'static str)>> = OnceLock::new();
    *LIMIT.get_or_init(read_limit)
}

/// The container's memory limit, read once. `None` only when even the host
/// total is unreadable.
pub fn limit_bytes() -> Option<u64> {
    limit_info().map(|(bytes, _)| bytes)
}

/// The limit the default budget derives from: `min(limit, host total)`, as
/// `index.ts` `containerLimitMb`. Reads the host total; call before a file lock.
pub(crate) fn budget_limit_bytes() -> Option<u64> {
    min_with_total(limit_bytes(), read_host_total())
}

fn min_with_total(limit: Option<u64>, total: Option<u64>) -> Option<u64> {
    limit.map(|l| total.map_or(l, |t| l.min(t)))
}

#[cfg(target_os = "linux")]
fn read_limit() -> Option<(u64, &'static str)> {
    // cgroup v2: "max" or bytes. v1: a near-2^63 sentinel means unlimited
    // (treat anything ≥ 2^50 as no limit, like Node's constrainedMemory).
    if let Ok(s) = std::fs::read_to_string("/sys/fs/cgroup/memory.max") {
        match s.trim().parse::<u64>() {
            Ok(n) if n < 1 << 50 => return Some((n, "cgroup v2")),
            _ => {} // "max" or sentinel: fall through to the host total
        }
    }
    if let Ok(s) = std::fs::read_to_string("/sys/fs/cgroup/memory/memory.limit_in_bytes") {
        if let Ok(n) = s.trim().parse::<u64>() {
            if n < 1 << 50 {
                return Some((n, "cgroup v1"));
            }
        }
    }
    // No container limit: the machine is the container.
    read_host_total().map(|bytes| (bytes, "host total"))
}

#[cfg(target_os = "linux")]
fn read_host_total() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb: u64 = meminfo
        .lines()
        .find(|l| l.starts_with("MemTotal:"))?
        .split_ascii_whitespace()
        .nth(1)?
        .parse()
        .ok()?;
    Some(kb * 1024)
}

#[cfg(target_os = "macos")]
fn read_limit() -> Option<(u64, &'static str)> {
    read_host_total().map(|bytes| (bytes, "host total"))
}

#[cfg(target_os = "macos")]
fn read_host_total() -> Option<u64> {
    let mut size: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    let name = c"hw.memsize";
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&mut size as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && size > 0).then_some(size)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn read_limit() -> Option<(u64, &'static str)> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn read_host_total() -> Option<u64> {
    None
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_is_plausible_on_supported_platforms() {
        let limit = limit_bytes().expect("Linux and macOS always resolve a total");
        assert!(limit > 256 * 1024 * 1024, "implausibly small: {limit}");
        assert!(
            limit < 1 << 50,
            "unlimited sentinel leaked through: {limit}"
        );
    }

    #[test]
    fn admission_line_sits_below_the_limit() {
        let line = admission_line_bytes();
        let limit = limit_bytes().unwrap();
        assert!(line > 0);
        assert!(
            line < limit,
            "line {line} must leave headroom below {limit}"
        );
        assert_eq!(line, line_from(limit, host_reserve_bytes()));
    }

    #[test]
    fn the_reserve_moves_the_line_by_90_percent_of_itself() {
        // Tested on the derivation, not the process-wide reserve: mutating
        // that would race every other test in this binary.
        let gb = 1024 * 1024 * 1024;
        assert_eq!(line_from(gb, 0), gb / 10 * 9);
        assert_eq!(
            line_from(gb, DEFAULT_HOST_RESERVE_BYTES),
            (gb - DEFAULT_HOST_RESERVE_BYTES) / 10 * 9
        );
        // A reserve past the limit disables the line rather than wrapping.
        assert_eq!(line_from(gb, 2 * gb), 0);
    }

    #[test]
    fn the_budget_limit_is_the_smaller_of_limit_and_host_total() {
        let gb = 1024 * 1024 * 1024;
        assert_eq!(min_with_total(Some(64 * gb), Some(16 * gb)), Some(16 * gb));
        assert_eq!(min_with_total(Some(2 * gb), Some(16 * gb)), Some(2 * gb));
        assert_eq!(min_with_total(Some(2 * gb), None), Some(2 * gb));
        assert_eq!(min_with_total(None, Some(16 * gb)), None);
    }

    #[test]
    fn the_budget_limit_never_exceeds_the_limit_or_host_total() {
        let budget_limit = budget_limit_bytes().expect("Linux and macOS always resolve a total");
        assert!(budget_limit <= limit_bytes().unwrap());
        if let Some(total) = read_host_total() {
            assert!(budget_limit <= total);
        }
    }

    #[test]
    fn the_default_budget_matches_the_ts_host() {
        let table = include_str!("../testdata/default-budget.txt");
        let rows = table
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'));
        for row in rows {
            let n: Vec<u64> = row.split_whitespace().map(|v| v.parse().unwrap()).collect();
            let (bytes, floored) = default_budget_bytes(n[0], n[1] * 1024 * 1024);
            assert_eq!((bytes / (1024 * 1024), floored), (n[2], n[3] == 1), "{row}");
        }
    }
}
