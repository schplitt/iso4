//! Shared helpers for the integration tests.

/// Names of this process's threads.
#[cfg(target_os = "linux")]
#[expect(clippy::expect_used, reason = "test helper")]
pub fn thread_names() -> Vec<String> {
    std::fs::read_dir("/proc/self/task")
        .expect("read /proc/self/task")
        .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
        .map(|n| n.trim_end().to_string())
        .collect()
}
