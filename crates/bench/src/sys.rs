//! Process and cgroup readings. Linux-only values are `None` elsewhere.

use std::collections::HashMap;

/// CPU in ms and voluntary / involuntary context switches.
#[derive(Clone, Copy, Default)]
pub struct Usage {
    pub cpu_ms: f64,
    pub vcsw: f64,
    pub ivcsw: f64,
}

impl std::ops::Sub for Usage {
    type Output = Usage;
    fn sub(self, o: Usage) -> Usage {
        Usage {
            cpu_ms: self.cpu_ms - o.cpu_ms,
            vcsw: self.vcsw - o.vcsw,
            ivcsw: self.ivcsw - o.ivcsw,
        }
    }
}

fn rusage(who: libc::c_int) -> Usage {
    // SAFETY: getrusage writes into the zeroed struct we own.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(who, &mut ru) };
    let ms = |t: libc::timeval| t.tv_sec as f64 * 1000.0 + t.tv_usec as f64 / 1000.0;
    Usage {
        cpu_ms: ms(ru.ru_utime) + ms(ru.ru_stime),
        vcsw: ru.ru_nvcsw as f64,
        ivcsw: ru.ru_nivcsw as f64,
    }
}

/// The whole process, all threads (dead ones included).
pub fn usage() -> Usage {
    rusage(libc::RUSAGE_SELF)
}

/// The calling thread (Linux).
#[cfg(target_os = "linux")]
pub fn thread_usage() -> Option<Usage> {
    Some(rusage(libc::RUSAGE_THREAD))
}

#[cfg(not(target_os = "linux"))]
pub fn thread_usage() -> Option<Usage> {
    None
}

/// The calling thread's kernel id (Linux; 0 elsewhere).
#[cfg(target_os = "linux")]
pub fn tid() -> i32 {
    // SAFETY: gettid takes no arguments and cannot fail.
    unsafe { libc::syscall(libc::SYS_gettid) as i32 }
}

#[cfg(not(target_os = "linux"))]
pub fn tid() -> i32 {
    0
}

/// Another thread of this process: CPU from `schedstat`, switches from `status` (Linux).
pub fn task_usage(tid: i32) -> Option<Usage> {
    let base = format!("/proc/self/task/{tid}");
    let sched = std::fs::read_to_string(format!("{base}/schedstat")).ok()?;
    let ns: f64 = sched.split_whitespace().next()?.parse().ok()?;
    let status = std::fs::read_to_string(format!("{base}/status")).ok()?;
    let field = |k: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(k)?.trim().parse::<f64>().ok())
    };
    Some(Usage {
        cpu_ms: ns / 1e6,
        vcsw: field("voluntary_ctxt_switches:")?,
        ivcsw: field("nonvoluntary_ctxt_switches:")?,
    })
}

/// `/sys/fs/cgroup/cpu.stat` (cgroup v2); empty when unreadable.
pub fn cgroup_cpu() -> HashMap<String, u64> {
    std::fs::read_to_string("/sys/fs/cgroup/cpu.stat")
        .map(|s| {
            s.lines()
                .filter_map(|l| {
                    let (k, v) = l.split_once(' ')?;
                    Some((k.to_string(), v.trim().parse().ok()?))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn cgroup_file(name: &str) -> Option<String> {
    std::fs::read_to_string(format!("/sys/fs/cgroup/{name}"))
        .ok()
        .map(|s| s.trim().to_string())
}

/// CPUs from `cpu.max` (quota / period), else the machine's count.
pub fn cpus() -> f64 {
    let quota = cgroup_file("cpu.max").and_then(|s| {
        let (q, p) = s.split_once(' ')?;
        Some(q.parse::<f64>().ok()? / p.parse::<f64>().ok()?)
    });
    quota.unwrap_or(nproc() as f64)
}

pub fn nproc() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// `memory.max` as the crowd harness writes it ("512m"); `None` without a limit.
pub fn mem_label() -> Option<String> {
    let bytes: u64 = cgroup_file("memory.max")?.parse().ok()?;
    let mb = bytes / (1024 * 1024);
    Some(if mb.is_multiple_of(1024) {
        format!("{}g", mb / 1024)
    } else {
        format!("{mb}m")
    })
}

/// Threads of this process except the bench's own (`bench-*`); main counts (Linux).
pub fn threads() -> Option<usize> {
    let tasks = std::fs::read_dir("/proc/self/task").ok()?;
    // A thread gone before its `comm` is read is skipped.
    let engine = |e: &std::fs::DirEntry| {
        std::fs::read_to_string(e.path().join("comm")).is_ok_and(|c| !c.starts_with("bench-"))
    };
    Some(tasks.filter_map(Result::ok).filter(|e| engine(e)).count())
}

pub fn loadavg1() -> f64 {
    let mut l = [0f64; 3];
    // SAFETY: writes at most 3 doubles into `l`.
    let n = unsafe { libc::getloadavg(l.as_mut_ptr(), 3) };
    if n < 1 {
        0.0
    } else {
        (l[0] * 100.0).round() / 100.0
    }
}
