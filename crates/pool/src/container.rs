//! What the container holds and may hold, from its cgroup files (DESIGN §17).

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};

use crate::PodReading;

/// Above the longest of the files; `memory.stat` has about 2 KiB.
const MAX_FILE_BYTES: usize = 16 * 1024;

/// A limit from here up is none: cgroup v1 writes a number near 2^63.
const NO_LIMIT_BYTES: u64 = 1 << 50;

/// Reads the container's memory. Limit and use are read anew each time, since a
/// container can be resized while it runs.
#[derive(Debug)]
pub struct ContainerMemory {
    /// Asked in this order; the first with a limit counts.
    cgroups: [Cgroup; 3],
    machine_bytes: Option<u64>,
}

impl ContainerMemory {
    /// The container this process runs in. Reads the machine's total, once.
    /// Fails if the own group cannot be found out: its limit would go unseen.
    pub fn of_this_process() -> io::Result<Self> {
        let own = if cfg!(target_os = "linux") {
            let path = "/proc/self/cgroup";
            std::fs::read(path).map_err(|e| io::Error::new(e.kind(), format!("{path}: {e}")))?
        } else {
            Vec::new()
        };
        let root = Path::new("/sys/fs/cgroup");
        Ok(Self::at(root, &own, machine_bytes()))
    }

    /// For tests: the cgroup files under `root` for a process with this
    /// `/proc/self/cgroup`, on a machine with this total.
    #[doc(hidden)]
    pub fn at(root: &Path, proc_self_cgroup: &[u8], machine_bytes: Option<u64>) -> Self {
        // The v2 line. Its path is `/` where the container has a cgroup namespace.
        // Bytes, since a group's name need not be UTF-8.
        let own = proc_self_cgroup
            .split(|byte| *byte == b'\n')
            .find_map(|line| line.strip_prefix(b"0::/"))
            .unwrap_or_default();
        Self {
            cgroups: [
                Cgroup::v2(&root.join(OsStr::from_bytes(own))),
                Cgroup::v2(root),
                Cgroup::v1(&root.join("memory")),
            ],
            machine_bytes,
        }
    }

    /// One reading; the line is 90% of the limit. `children_rss_bytes`, the sum of
    /// what the children report, is the use only when the container has no limit:
    /// it leaves out this process and counts shared pages once per child.
    pub fn read(&mut self, children_rss_bytes: u64) -> io::Result<PodReading> {
        for cgroup in &mut self.cgroups {
            if let Some(limit) = cgroup.limit_bytes()? {
                let limit = self.machine_bytes.map_or(limit, |total| total.min(limit));
                return Ok(PodReading {
                    working_set_bytes: cgroup.working_set_bytes()?,
                    line_bytes: line_from(limit),
                });
            }
        }
        let total = self
            .machine_bytes
            .ok_or_else(|| io::Error::other("no memory limit and no machine total"))?;
        Ok(PodReading {
            working_set_bytes: children_rss_bytes,
            line_bytes: line_from(total),
        })
    }
}

/// No host reserve: the container's use already counts the host process.
fn line_from(limit_bytes: u64) -> u64 {
    limit_bytes / 10 * 9
}

/// The files of one cgroup version and the names in its `memory.stat`.
#[derive(Debug)]
struct Cgroup {
    limit: Held,
    usage: Held,
    stat: Held,
    inactive_file: &'static str,
    /// File pages that must reach the disk before they can be dropped.
    unwritten: [&'static str; 2],
}

impl Cgroup {
    fn v2(dir: &Path) -> Self {
        Self {
            limit: Held::new(dir.join("memory.max")),
            usage: Held::new(dir.join("memory.current")),
            stat: Held::new(dir.join("memory.stat")),
            inactive_file: "inactive_file",
            unwritten: ["file_dirty", "file_writeback"],
        }
    }

    fn v1(dir: &Path) -> Self {
        Self {
            limit: Held::new(dir.join("memory.limit_in_bytes")),
            usage: Held::new(dir.join("memory.usage_in_bytes")),
            stat: Held::new(dir.join("memory.stat")),
            inactive_file: "total_inactive_file",
            unwritten: ["total_dirty", "total_writeback"],
        }
    }

    /// `None` without a limit, or if there never was such a file.
    fn limit_bytes(&mut self) -> io::Result<Option<u64>> {
        let limit = self.limit.read(|text| match text.trim() {
            "max" => Some(u64::MAX),
            number => number.parse().ok(),
        });
        match limit {
            Ok(bytes) => Ok((bytes < NO_LIMIT_BYTES).then_some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound && !self.limit.was_read => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The use without the file cache that can be dropped at once. Shared memory
    /// stays in: the kernel does not count it as `inactive_file`.
    fn working_set_bytes(&mut self) -> io::Result<u64> {
        let before = self.used_bytes()?;
        let [dirty, writeback] = self.unwritten;
        let droppable = self.stat.read(|text| {
            let unwritten = stat(text, dirty)?.saturating_add(stat(text, writeback)?);
            Some(stat(text, self.inactive_file)?.saturating_sub(unwritten))
        })?;
        // Cache that came after the first look is in `droppable`, so look again.
        let used = before.max(self.used_bytes()?);
        // More to drop than is used: the numbers do not fit together, so drop none.
        Ok(used.checked_sub(droppable).unwrap_or(used))
    }

    fn used_bytes(&mut self) -> io::Result<u64> {
        self.usage.read(|text| text.trim().parse().ok())
    }
}

/// The value of one `memory.stat` line.
fn stat(text: &str, name: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))?
        .trim()
        .parse()
        .ok()
}

/// A file kept open between readings, and opened again after a failed one.
#[derive(Debug)]
struct Held {
    path: PathBuf,
    file: Option<File>,
    was_read: bool,
}

impl Held {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            file: None,
            was_read: false,
        }
    }

    /// `parse` returns `None` for contents it does not know.
    fn read<T>(&mut self, parse: impl FnOnce(&str) -> Option<T>) -> io::Result<T> {
        self.try_read(parse)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", self.path.display())))
    }

    fn try_read<T>(&mut self, parse: impl FnOnce(&str) -> Option<T>) -> io::Result<T> {
        let file = match self.file.take() {
            Some(file) => file,
            None => File::open(&self.path)?,
        };
        let mut buffer = [0; MAX_FILE_BYTES];
        // The kernel hands out such a file whole in one read.
        let length = file.read_at(&mut buffer, 0)?;
        let value = buffer
            .get(..length)
            .filter(|bytes| bytes.len() < MAX_FILE_BYTES)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .and_then(parse)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unknown contents"))?;
        self.file = Some(file);
        self.was_read = true;
        Ok(value)
    }
}

fn machine_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
        let kb: u64 = meminfo
            .lines()
            .find_map(|line| line.strip_prefix("MemTotal:"))?
            .split_ascii_whitespace()
            .next()?
            .parse()
            .ok()?;
        kb.checked_mul(1024)
    }
    #[cfg(target_os = "macos")]
    {
        let mut size: u64 = 0;
        let mut len = std::mem::size_of::<u64>();
        // SAFETY: the name is NUL-terminated, `len` holds the size of the writable
        // `size`, and no new value is passed.
        let rc = unsafe {
            libc::sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&raw mut size).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        sysctl_bytes(rc, size)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

#[cfg(any(target_os = "macos", test))]
fn sysctl_bytes(rc: i32, size: u64) -> Option<u64> {
    (rc == 0 && size > 0).then_some(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::tests::TempDir;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;

    const MB: u64 = 1024 * 1024;
    const MACHINE: u64 = 16_000 * MB;
    /// What the children report; must show up only without a container limit.
    const CHILDREN: u64 = 77 * MB;

    /// Limit, use and stat file.
    const V2: [&str; 3] = ["memory.max", "memory.current", "memory.stat"];
    const V1: [&str; 3] = [
        "memory/memory.limit_in_bytes",
        "memory/memory.usage_in_bytes",
        "memory/memory.stat",
    ];

    fn v2_stat(inactive_mb: u64, dirty_mb: u64, writeback_mb: u64) -> String {
        format!(
            "anon 5\nfile 6\nshmem 7\nfile_dirty {}\nfile_writeback {}\ninactive_anon 8\n\
             active_anon 9\ninactive_file {}\nactive_file 10\n",
            dirty_mb * MB,
            writeback_mb * MB,
            inactive_mb * MB
        )
    }

    /// With the values of the cgroup alone, which must not be taken.
    fn v1_stat(inactive_mb: u64, dirty_mb: u64, writeback_mb: u64) -> String {
        format!(
            "cache 6\ndirty 1\nwriteback 2\ninactive_file 3\ntotal_cache 6\ntotal_dirty {}\n\
             total_writeback {}\ntotal_inactive_file {}\n",
            dirty_mb * MB,
            writeback_mb * MB,
            inactive_mb * MB
        )
    }

    struct Dir(TempDir);

    impl Dir {
        fn new() -> Self {
            let dir = TempDir::new("container");
            fs::create_dir(dir.0.join("memory")).unwrap();
            Self(dir)
        }

        /// Limit, use and stat of one version; `None` writes no such file.
        fn with(names: [&str; 3], texts: [Option<&str>; 3]) -> Self {
            let dir = Self::new();
            for (name, text) in names.iter().zip(texts) {
                if let Some(text) = text {
                    dir.write(name, text);
                }
            }
            dir
        }

        fn write(&self, name: &str, text: impl AsRef<[u8]>) {
            fs::write(self.0 .0.join(name), text).unwrap();
        }

        fn memory(&self) -> ContainerMemory {
            ContainerMemory::at(&self.0 .0, b"0::/\n", Some(MACHINE))
        }
    }

    fn bytes(mb: u64) -> String {
        format!("{}\n", mb * MB)
    }

    /// Use and limit in MB.
    fn reading(use_mb: u64, limit_mb: u64) -> PodReading {
        PodReading {
            working_set_bytes: use_mb * MB,
            line_bytes: limit_mb * MB / 10 * 9,
        }
    }

    #[test]
    fn file_cache_that_can_be_dropped_is_not_counted() {
        // use, inactive, dirty, writeback → counted, all in MB.
        for (used, inactive, dirty, writeback, counted) in [
            (500, 0, 0, 0, 500),
            (500, 400, 0, 0, 100),
            (500, 400, 50, 0, 150),
            (500, 400, 0, 30, 130),
            (500, 400, 50, 30, 180),
            // More unwritten than inactive: some of it is on the active list.
            (500, 100, 300, 0, 500),
            (500, 100, 60, 60, 500),
            // The files are read one after the other and may not fit together.
            (500, 600, 0, 0, 500),
        ] {
            for (names, stat) in [
                (V2, v2_stat(inactive, dirty, writeback)),
                (V1, v1_stat(inactive, dirty, writeback)),
            ] {
                let texts = [Some(&*bytes(1000)), Some(&*bytes(used)), Some(&*stat)];
                assert_eq!(
                    Dir::with(names, texts).memory().read(CHILDREN).unwrap(),
                    reading(counted, 1000),
                    "{used} {inactive} {dirty} {writeback} {names:?}"
                );
            }
        }
    }

    #[test]
    fn the_limit_is_v2_then_v1_then_the_machine() {
        let sentinel = (1u64 << 50).to_string();
        let below = ((1u64 << 50) - 1).to_string();
        let kernel_v1 = "9223372036854771712\n";
        let (small, smaller) = (bytes(2000), bytes(1000));
        let machine = reading(77, 16_000);
        // v2 and v1 limit → reading; v2 uses 300 MB, v1 200 MB.
        for (v2, v1, expected) in [
            (Some(&*small), None, reading(300, 2000)),
            (Some(&*small), Some(&*smaller), reading(300, 2000)),
            (Some("max\n"), Some(&*smaller), reading(200, 1000)),
            (Some(&*sentinel), Some(&*smaller), reading(200, 1000)),
            (None, Some(&*smaller), reading(200, 1000)),
            (Some("max\n"), None, machine),
            (Some(&*sentinel), None, machine),
            (None, Some(kernel_v1), machine),
            (None, None, machine),
            // A limit above the machine's total is cut to it.
            (Some(&*below), None, reading(300, 16_000)),
        ] {
            let dir = Dir::with(V2, [v2, Some(&bytes(300)), Some(&v2_stat(0, 0, 0))]);
            for (name, text) in V1.iter().zip([
                v1.map(str::to_string),
                Some(bytes(200)),
                Some(v1_stat(0, 0, 0)),
            ]) {
                if let Some(text) = text {
                    dir.write(name, text);
                }
            }
            let read = dir.memory().read(CHILDREN).unwrap();
            assert_eq!(read, expected, "{v2:?} {v1:?}");
        }
    }

    #[test]
    fn the_own_group_is_asked_before_the_root() {
        let own = "0::/a.slice/b c.scope\n";
        let hybrid = "4:memory:/x\n1:name=systemd:/y\n0::/a.slice/b c.scope\n";
        let v1 = "4:memory:/a.slice/b c.scope\n";
        let (small, smaller) = (bytes(2000), bytes(1000));
        let machine = reading(77, 16_000);
        // Limit of the own group and of the root; they use 300 MB and 200 MB.
        for (process, group, root, expected) in [
            (own, Some(&*small), None, reading(300, 2000)),
            (own, Some(&*small), Some(&*smaller), reading(300, 2000)),
            (hybrid, Some(&*small), None, reading(300, 2000)),
            (own, None, Some(&*smaller), reading(200, 1000)),
            (own, Some("max\n"), Some(&*smaller), reading(200, 1000)),
            (own, Some("max\n"), None, machine),
            (own, None, None, machine),
            (v1, Some(&*small), None, machine),
            ("", Some(&*small), Some(&*smaller), reading(200, 1000)),
        ] {
            let dir = Dir::with(V2, [root, Some(&bytes(200)), Some(&v2_stat(0, 0, 0))]);
            let group_dir = "a.slice/b c.scope";
            fs::create_dir_all(dir.0 .0.join(group_dir)).unwrap();
            if let Some(limit) = group {
                dir.write(&format!("{group_dir}/memory.max"), limit);
                dir.write(&format!("{group_dir}/memory.current"), bytes(300));
                dir.write(&format!("{group_dir}/memory.stat"), v2_stat(0, 0, 0));
            }
            let mut memory = ContainerMemory::at(&dir.0 .0, process.as_bytes(), Some(MACHINE));
            let read = memory.read(CHILDREN).unwrap();
            assert_eq!(read, expected, "{process:?} {group:?} {root:?}");
        }
    }

    /// macOS allows no such name.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_name_of_the_own_group_need_not_be_utf8() {
        let dir = Dir::with(V2, [Some("max\n"), Some(&bytes(200)), None]);
        let group = dir.0 .0.join(OsStr::from_bytes(b"caf\xe9.scope"));
        fs::create_dir(&group).unwrap();
        fs::write(group.join(V2[0]), bytes(1000)).unwrap();
        fs::write(group.join(V2[1]), bytes(300)).unwrap();
        fs::write(group.join(V2[2]), v2_stat(0, 0, 0)).unwrap();
        let mut memory = ContainerMemory::at(&dir.0 .0, b"0::/caf\xe9.scope\n", Some(MACHINE));
        assert_eq!(memory.read(CHILDREN).unwrap(), reading(300, 1000));
    }

    /// File cache grows while the files are read; the other use stays the same.
    #[test]
    fn cache_that_comes_during_a_reading_does_not_hide_other_use() {
        const STEP: u64 = 100_000_000;
        let limit = bytes(1000);
        let used = |step: u64| (STEP * (step + 2)).to_string();
        let stat =
            |step: u64| format!("file_dirty 0\nfile_writeback 0\ninactive_file {step}00000000\n");
        let digit_at = stat(0).find("e 000000000").unwrap() as u64 + 2;
        let dir = Dir::with(V2, [Some(&limit), Some(&used(0)), Some(&stat(0))]);
        let open = |name: &str| {
            let path = dir.0 .0.join(name);
            File::options().write(true).open(path).unwrap()
        };
        let (usage_file, stat_file) = (open(V2[1]), open(V2[2]));
        let mut memory = dir.memory();
        let mut overlapping = 0;
        for _ in 0..2000 {
            stat_file.write_all_at(b"0", digit_at).unwrap();
            usage_file.write_all_at(b"2", 0).unwrap();
            let (start, steps) = (Barrier::new(2), AtomicUsize::new(0));
            std::thread::scope(|scope| {
                // One byte per write, so that no reading sees half a number.
                let growing = scope.spawn(|| {
                    start.wait();
                    for step in 1..=7u8 {
                        usage_file.write_all_at(&[b'2' + step], 0).unwrap();
                        stat_file.write_all_at(&[b'0' + step], digit_at).unwrap();
                        steps.fetch_add(1, Ordering::SeqCst);
                    }
                });
                start.wait();
                while !growing.is_finished() {
                    let before = steps.load(Ordering::SeqCst);
                    let counted = memory.read(CHILDREN).unwrap().working_set_bytes;
                    // Two steps ended meanwhile, so one lies wholly in the reading.
                    overlapping += usize::from(steps.load(Ordering::SeqCst) >= before + 2);
                    assert!(counted >= 2 * STEP, "{counted}");
                }
            });
        }
        assert!(overlapping > 0, "no reading overlapped the writes");
    }

    #[test]
    fn without_a_machine_total_only_a_container_limit_gives_a_reading() {
        let (limit, used) = (bytes(1000), bytes(300));
        let dir = Dir::with(V2, [Some(&limit), Some(&used), Some(&v2_stat(0, 0, 0))]);
        let mut memory = ContainerMemory::at(&dir.0 .0, b"0::/\n", None);
        assert_eq!(memory.read(CHILDREN).unwrap(), reading(300, 1000));
        dir.write(V2[0], "max\n");
        assert!(memory.read(CHILDREN).is_err());
    }

    #[test]
    fn a_container_that_cannot_be_read_is_an_error_not_a_guess() {
        let good = v2_stat(400, 0, 0);
        let without = |name: &str| -> String {
            let keep = |line: &&str| !line.starts_with(name);
            good.lines()
                .filter(keep)
                .map(|l| format!("{l}\n"))
                .collect()
        };
        let (no_inactive, no_dirty, no_writeback) = (
            without("inactive_file"),
            without("file_dirty"),
            without("file_writeback"),
        );
        let odd = good.replace("file_dirty 0", "file_dirty many");
        let long = good.clone() + &"x 1\n".repeat(MAX_FILE_BYTES / 4);
        let (limit, used) = (bytes(1000), bytes(500));
        let (limit, used) = (Some(&*limit), Some(&*used));
        for texts in [
            [Some(""), used, Some(&*good)],
            [Some("lots"), used, Some(&*good)],
            [Some("-1"), used, Some(&*good)],
            [Some("99999999999999999999999"), used, Some(&*good)],
            [limit, None, Some(&*good)],
            [limit, Some(""), Some(&*good)],
            [limit, Some("max"), Some(&*good)],
            [limit, used, None],
            [limit, used, Some("")],
            [limit, used, Some(&*no_inactive)],
            [limit, used, Some(&*no_dirty)],
            [limit, used, Some(&*no_writeback)],
            [limit, used, Some(&*odd)],
            [limit, used, Some(&*long)],
        ] {
            let dir = Dir::with(V2, texts);
            let mut memory = dir.memory();
            assert!(memory.read(CHILDREN).is_err(), "{texts:?}");
            // The next reading tries again.
            dir.write(V2[0], bytes(1000));
            dir.write(V2[1], bytes(500));
            dir.write(V2[2], &good);
            let read = memory.read(CHILDREN).unwrap();
            assert_eq!(read, reading(100, 1000), "{texts:?}");
        }
        let dir = Dir::with(V2, [limit, used, Some(&good)]);
        dir.write(V2[1], [0xff, 0xfe]);
        assert!(dir.memory().read(CHILDREN).is_err());
    }

    #[test]
    fn limit_and_use_are_read_anew_each_time() {
        let (limit, used) = (bytes(1000), bytes(500));
        let dir = Dir::with(V2, [Some(&limit), Some(&used), Some(&v2_stat(100, 0, 0))]);
        let mut memory = dir.memory();
        assert_eq!(memory.read(CHILDREN).unwrap(), reading(400, 1000));
        dir.write(V2[0], bytes(2000));
        assert_eq!(memory.read(CHILDREN).unwrap(), reading(400, 2000));
        dir.write(V2[0], bytes(800));
        dir.write(V2[1], bytes(600));
        dir.write(V2[2], v2_stat(300, 0, 0));
        assert_eq!(memory.read(CHILDREN).unwrap(), reading(300, 800));
        dir.write(V2[0], "max\n");
        assert_eq!(memory.read(CHILDREN).unwrap(), reading(77, 16_000));
    }

    /// Ends the process also when the test fails.
    #[cfg(target_os = "linux")]
    struct Sleeper(std::process::Child);

    #[cfg(target_os = "linux")]
    impl Sleeper {
        fn end(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for Sleeper {
        fn drop(&mut self) {
            self.end();
        }
    }

    /// The `oom_score` of a process is a number whose open file fails once the
    /// process is gone, like the files of a removed cgroup.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_file_that_vanishes_fails_the_reading_and_is_opened_again() {
        for vanishing in V2 {
            let sleep = std::process::Command::new("sleep").arg("60").spawn();
            let mut process = Sleeper(sleep.unwrap());
            let score = format!("/proc/{}/oom_score", process.0.id());
            let (limit, used) = (bytes(1000), bytes(500));
            let dir = Dir::with(V2, [Some(&limit), Some(&used), Some(&v2_stat(0, 0, 0))]);
            let path = dir.0 .0.join(vanishing);
            let mut memory = dir.memory();
            if vanishing == V2[2] {
                memory.read(CHILDREN).unwrap();
                memory.cgroups[0].stat.file = Some(File::open(&score).unwrap());
            } else {
                fs::remove_file(&path).unwrap();
                std::os::unix::fs::symlink(&score, &path).unwrap();
                memory.read(CHILDREN).unwrap();
            }
            process.end();
            fs::remove_file(&path).unwrap();
            let gone = memory.read(CHILDREN).unwrap_err();
            assert_eq!(gone.raw_os_error(), None, "names the file: {gone}");
            assert!(gone.to_string().contains(vanishing), "{gone}");
            // Still missing: a limit that was there is not taken for none.
            let missing = memory.read(CHILDREN).unwrap_err();
            assert_eq!(missing.kind(), io::ErrorKind::NotFound, "{vanishing}");
            dir.write(V2[0], bytes(1000));
            dir.write(V2[1], bytes(500));
            dir.write(V2[2], v2_stat(0, 0, 0));
            assert_eq!(memory.read(CHILDREN).unwrap(), reading(500, 1000));
        }
    }

    #[test]
    fn sysctl_requires_success_and_a_nonzero_size() {
        let size = 8192 * MB;
        assert_eq!(sysctl_bytes(0, size), Some(size));
        assert_eq!(sysctl_bytes(0, 0), None);
        assert_eq!(sysctl_bytes(-1, size), None);
        assert_eq!(sysctl_bytes(-1, 0), None);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn the_machine_total_is_plausible() {
        let total = machine_bytes().unwrap();
        assert!((256 * MB..NO_LIMIT_BYTES).contains(&total), "{total}");
    }
}
