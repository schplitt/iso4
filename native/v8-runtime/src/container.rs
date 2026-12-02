//! The container's memory limit and the capacity lines drawn from it.
//!
//! The lines are `limit − hostReserveMb` scaled down; they are compared
//! against this child's own RSS (`rss.rs`), never the container's usage.
//! The limit is read at the cgroup mount root (`/sys/fs/cgroup`), the
//! container-runtime convention, with the host total as fallback.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

/// What the Node host uses, held back from the container limit when the
/// lines are drawn. Sized for a typical Node host (~80 MB measured) with
/// margin; a host that caches heavily wants more. Mirrored by `index.ts` `DEFAULT_HOST_RESERVE_MB` — change both
/// together.
pub const DEFAULT_HOST_RESERVE_BYTES: u64 = 128 * 1024 * 1024;

/// The reserve actually in force: the host's `hostReserveMb`, set once from
/// `--host-reserve-bytes` before the first line is drawn.
static HOST_RESERVE_BYTES: AtomicU64 = AtomicU64::new(DEFAULT_HOST_RESERVE_BYTES);

pub fn host_reserve_bytes() -> u64 {
    HOST_RESERVE_BYTES.load(Ordering::Relaxed)
}

pub fn set_host_reserve_bytes(bytes: u64) {
    HOST_RESERVE_BYTES.store(bytes, Ordering::Relaxed);
}

/// The hard admission line: 90% of (container limit − host reserve). A new
/// isolate needs child RSS + its heap cap at or below it, so it cannot tip
/// the container while the host stays within its reserve. `0` = disabled.
pub fn admission_line_bytes() -> u64 {
    match limit_bytes() {
        Some(limit) => line_from(limit, host_reserve_bytes()),
        None => 0,
    }
}

fn line_from(limit_bytes: u64, reserve_bytes: u64) -> u64 {
    limit_bytes.saturating_sub(reserve_bytes) / 10 * 9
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
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb: u64 = meminfo
        .lines()
        .find(|l| l.starts_with("MemTotal:"))?
        .split_ascii_whitespace()
        .nth(1)?
        .parse()
        .ok()?;
    Some((kb * 1024, "host total"))
}

#[cfg(target_os = "macos")]
fn read_limit() -> Option<(u64, &'static str)> {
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
    (rc == 0 && size > 0).then_some((size, "host total"))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn read_limit() -> Option<(u64, &'static str)> {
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
}
