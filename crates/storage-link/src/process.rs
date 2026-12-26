use std::io;

/// One start of one process. The system gives a process number out again, but
/// not with the same start time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessStart {
    pub pid: u32,
    /// In the system's own unit, since it booted. Always 0 where there is no
    /// `/proc`.
    pub started: u64,
}

impl ProcessStart {
    /// The process that has this number now.
    pub fn of(pid: u32) -> io::Result<Self> {
        if !cfg!(target_os = "linux") {
            return Ok(Self { pid, started: 0 });
        }
        let stat = std::fs::read(format!("/proc/{pid}/stat"))?;
        // The name in parentheses may hold anything. The start time is field
        // 22, and the first one after the name is field 3.
        let name_end = stat.iter().rposition(|b| *b == b')').unwrap_or(0);
        let started = String::from_utf8_lossy(&stat[name_end..])
            .split_ascii_whitespace()
            .nth(20)
            .and_then(|field| field.parse().ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no start time"))?;
        Ok(Self { pid, started })
    }

    pub fn current() -> io::Result<Self> {
        Self::of(std::process::id())
    }
}
