//! Runs a test again in a process of its own under a real memory limit.

use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;
use std::process::{Command, Output};

/// Set in the limited process: the limit in bytes.
pub const LIMIT_VAR: &str = "ISO4_TEST_MEMORY_LIMIT";

/// Prints the limit of the cgroup it runs in.
const PRINT_LIMIT: &str = r#"cat "/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/memory.max""#;

/// Call it first in the test `name`, and return on `None`: that is the process
/// without the limit, in which the limited one has passed or no limit could be
/// had, which stderr then says. `Some` is the directory of the limited cgroup.
#[expect(clippy::print_stdout, reason = "the output of the limited test")]
pub fn under_memory_limit(name: &str, limit_bytes: u64) -> Option<PathBuf> {
    if let Ok(marker) = std::env::var(LIMIT_VAR) {
        let own = std::fs::read_to_string("/proc/self/cgroup").unwrap();
        let own = own.trim().strip_prefix("0::/").unwrap();
        let dir = PathBuf::from("/sys/fs/cgroup").join(own);
        let real = std::fs::read_to_string(dir.join("memory.max")).unwrap();
        let limit = limit_bytes.to_string();
        let found = (&*marker, real.trim());
        assert_eq!(found, (&*limit, &*limit), "never run without the limit");
        return Some(dir);
    }
    let Some(out) = run_limited(name, limit_bytes, &[]) else {
        // There a skip would go unseen.
        let runner = std::env::var_os("GITHUB_ACTIONS").is_some();
        assert!(!runner, "the runner has to give a memory limit");
        // Past the capture of the test harness, which hides a passed test's output.
        let line = format!("SKIPPED {name}: no memory limit to be had (systemd-run, cgroup v2)\n");
        let _ = std::io::stderr().write_all(line.as_bytes());
        return None;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let errors = String::from_utf8_lossy(&out.stderr);
    println!("{text}{errors}");
    assert!(out.status.success(), "under the limit: {}", out.status);
    assert!(text.contains("1 passed"), "no test has the name {name}");
    None
}

/// Runs the test `name` once in a process under the limit, however it ends there;
/// `None` if no limit could be had. `vars` are set there: sudo passes none on.
pub fn run_limited(name: &str, limit_bytes: u64, vars: &[(&str, u64)]) -> Option<Output> {
    let out = limited(limit_bytes)?
        .arg("env")
        .arg(format!("{LIMIT_VAR}={limit_bytes}"))
        .args(vars.iter().map(|(name, value)| format!("{name}={value}")))
        .arg(std::env::current_exe().unwrap())
        .args([name, "--exact", "--include-ignored", "--nocapture"])
        .output();
    Some(out.unwrap())
}

/// The start of a command line that runs the rest under the limit, once tried.
fn limited(limit_bytes: u64) -> Option<Command> {
    let uid = std::fs::metadata("/proc/self").ok()?.uid();
    let user = vec!["systemd-run".to_string(), "--user".to_string()];
    let mut ways = vec![user];
    // A runner may have no systemd of its user; its sudo asks for no password.
    if std::env::var_os("GITHUB_ACTIONS").is_some() {
        let root = format!("sudo -n systemd-run --uid={uid}");
        ways.push(root.split(' ').map(str::to_string).collect());
    }
    ways.into_iter().find_map(|way| {
        let command = || {
            let mut command = Command::new(&way[0]);
            command
                .args(&way[1..])
                .args(["--scope", "--quiet", "--collect"])
                .arg(format!("--property=MemoryMax={limit_bytes}"))
                .arg("--property=MemorySwapMax=0");
            command
        };
        let out = command().args(["sh", "-c", PRINT_LIMIT]).output().ok()?;
        let limit = String::from_utf8_lossy(&out.stdout);
        (limit.trim() == limit_bytes.to_string()).then(command)
    })
}
