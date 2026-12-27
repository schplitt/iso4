//! The container's memory limit and the capacity lines drawn from it.
//!
//! The lines are `limit − hostReserveMb` scaled down; they are compared
//! against this child's own RSS (`rss.rs`), never the container's usage.
//! The limit is read at the cgroup mount root (`/sys/fs/cgroup`), the
//! container-runtime convention, capped by the host total (as `index.ts`
//! `containerLimitMb`), with the host total as fallback.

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

pub(crate) fn line_from(limit_bytes: u64, reserve_bytes: u64) -> u64 {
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

/// The container's memory limit, `min(cgroup limit, host total)`, and its
/// source ("cgroup v2", "cgroup v1" or "host total" when that is smaller or
/// no cgroup limit is set), read once. `None` only when nothing is readable.
pub fn limit_info() -> Option<(u64, &'static str)> {
    static LIMIT: OnceLock<Option<(u64, &'static str)>> = OnceLock::new();
    *LIMIT.get_or_init(read_limit)
}

/// The container's memory limit (see [`limit_info`]), read once. `None` only
/// when nothing is readable. The first read must come before a file lock.
pub fn limit_bytes() -> Option<u64> {
    limit_info().map(|(bytes, _)| bytes)
}

/// A cgroup limit capped by the host total; an unreadable total keeps the cgroup value.
#[cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "only the Linux reader calls it")
)]
fn min_with_total(cgroup: (u64, &'static str), total: Option<u64>) -> (u64, &'static str) {
    match total {
        Some(t) if t < cgroup.0 => (t, "host total"),
        _ => cgroup,
    }
}

#[cfg(target_os = "linux")]
fn read_limit() -> Option<(u64, &'static str)> {
    let v2 = std::fs::read_to_string("/sys/fs/cgroup/memory.max").ok();
    let v1 = std::fs::read_to_string("/sys/fs/cgroup/memory/memory.limit_in_bytes").ok();
    limit_from(v2.as_deref(), v1.as_deref(), read_host_total())
}

/// The limit from the cgroup v2 and v1 file texts and the host total.
#[cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "only the Linux reader calls it")
)]
fn limit_from(
    v2: Option<&str>,
    v1: Option<&str>,
    total: Option<u64>,
) -> Option<(u64, &'static str)> {
    // cgroup v2: "max" or bytes. v1: a near-2^63 sentinel means unlimited
    // (treat anything ≥ 2^50 as no limit, like Node's constrainedMemory).
    if let Some(Ok(n)) = v2.map(|s| s.trim().parse::<u64>()) {
        if n < 1 << 50 {
            return Some(min_with_total((n, "cgroup v2"), total));
        }
    }
    if let Some(Ok(n)) = v1.map(|s| s.trim().parse::<u64>()) {
        if n < 1 << 50 {
            return Some(min_with_total((n, "cgroup v1"), total));
        }
    }
    // No container limit: the machine is the container.
    total.map(|bytes| (bytes, "host total"))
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
    // SAFETY: `name` is NUL-terminated, `len` holds the size of the writable
    // `size`, and no new value is passed.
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
    fn the_limit_is_the_smaller_of_cgroup_limit_and_host_total() {
        let gb = 1024 * 1024 * 1024;
        let v2 = |n| (n, "cgroup v2");
        assert_eq!(
            min_with_total(v2(64 * gb), Some(16 * gb)),
            (16 * gb, "host total")
        );
        assert_eq!(min_with_total(v2(2 * gb), Some(16 * gb)), v2(2 * gb));
        assert_eq!(min_with_total(v2(16 * gb), Some(16 * gb)), v2(16 * gb));
        assert_eq!(min_with_total(v2(2 * gb), None), v2(2 * gb));
    }

    #[test]
    fn the_limit_reads_cgroup_v2_then_v1_then_the_host_total() {
        let gb: u64 = 1024 * 1024 * 1024;
        let total = Some(16 * gb);
        let (big, small) = ((64 * gb).to_string(), format!("{}\n", 2 * gb));
        let sentinel = (1u64 << 50).to_string();
        let host = Some((16 * gb, "host total"));
        assert_eq!(limit_from(Some(&big), None, total), host);
        assert_eq!(
            limit_from(Some(&small), None, total),
            Some((2 * gb, "cgroup v2"))
        );
        assert_eq!(
            limit_from(Some("max\n"), Some(&small), total),
            Some((2 * gb, "cgroup v1"))
        );
        assert_eq!(limit_from(Some("max\n"), None, total), host);
        assert_eq!(limit_from(None, Some(&big), total), host);
        assert_eq!(limit_from(None, Some(&sentinel), total), host);
        assert_eq!(
            limit_from(Some(&small), None, None),
            Some((2 * gb, "cgroup v2"))
        );
        assert_eq!(
            limit_from(None, Some(&small), None),
            Some((2 * gb, "cgroup v1"))
        );
        assert_eq!(limit_from(None, None, None), None);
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
