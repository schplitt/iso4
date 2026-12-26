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
    /// The cgroup with the limit and that limit, of the last reading that found
    /// out about it.
    limited: Option<(usize, u64)>,
}

/// What a container with a limit holds, without the file cache that can be dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ContainerUse {
    pub(crate) used_bytes: u64,
    pub(crate) limit_bytes: u64,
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
            limited: None,
        }
    }

    /// One reading; the line is 90% of the limit. `children_rss_bytes`, the sum of
    /// what the children report, is the use only when the container has no limit:
    /// it leaves out this process and counts shared pages once per child.
    pub fn read(&mut self, children_rss_bytes: u64) -> io::Result<PodReading> {
        if let Some((usage, limit_bytes)) = self.read_container()? {
            return Ok(PodReading {
                working_set_bytes: usage.at_most(),
                line_bytes: line_from(limit_bytes),
            });
        }
        let total = self
            .machine_bytes
            .ok_or_else(|| io::Error::other("no memory limit and no machine total"))?;
        Ok(PodReading {
            working_set_bytes: children_rss_bytes,
            line_bytes: line_from(total),
        })
    }

    /// The use and the limit; `None` without a container limit.
    fn read_container(&mut self) -> io::Result<Option<(Usage, u64)>> {
        for (n, cgroup) in self.cgroups.iter_mut().enumerate() {
            if let Some(limit) = cgroup.limit_bytes()? {
                let limit_bytes = self.machine_bytes.map_or(limit, |total| total.min(limit));
                self.limited = Some((n, limit_bytes));
                return Ok(Some((cgroup.usage()?, limit_bytes)));
            }
        }
        self.limited = None;
        Ok(None)
    }

    /// The container's use without all file cache if it is at or over [`mark_from`]
    /// its limit; rather too low than too high, since a child is ended for it. Reads
    /// one number, and the rest only if that one, which counts all file cache, is over
    /// the mark of the last reading. Always `None` without a container limit.
    pub(crate) fn nearly_full(&mut self) -> io::Result<Option<ContainerUse>> {
        let Some((n, limit_bytes)) = self.limited else {
            return Ok(None);
        };
        let Some(cgroup) = self.cgroups.get_mut(n) else {
            return Ok(None);
        };
        if cgroup.used_bytes()? < mark_from(limit_bytes) {
            return Ok(None);
        }
        let Some((usage, limit_bytes)) = self.read_container()? else {
            return Ok(None);
        };
        let used_bytes = usage.at_least()?;
        Ok(
            (used_bytes >= mark_from(limit_bytes)).then_some(ContainerUse {
                used_bytes,
                limit_bytes,
            }),
        )
    }
}

/// No host reserve: the container's use already counts the host process.
fn line_from(limit_bytes: u64) -> u64 {
    limit_bytes / 10 * 9
}

/// From here on a child is ended before the kernel ends the container.
fn mark_from(limit_bytes: u64) -> u64 {
    limit_bytes / 100 * 95
}

/// What a cgroup holds, read one number after the other while it changes.
#[derive(Clone, Copy, Debug)]
struct Usage {
    /// With all file cache, read before and after the cache numbers.
    before: u64,
    after: u64,
    /// The inactive file cache that is on disk.
    inactive: u64,
    /// All file cache that is on disk, also what is read again and again; `None` if
    /// that cannot be read.
    cache: Option<u64>,
}

impl Usage {
    /// To hand out room: cache that came after the first look is in `inactive` and
    /// must hide no other use.
    fn at_most(self) -> u64 {
        let used = self.before.max(self.after);
        // More to drop than is used: the numbers do not fit together, so drop none.
        used.checked_sub(self.inactive).unwrap_or(used)
    }

    /// To end a child: cache that came or went between the looks must not count, nor
    /// any the kernel drops before it kills.
    fn at_least(self) -> io::Result<u64> {
        let unknown = || io::Error::other("the active file cache cannot be read");
        let cache = self.cache.ok_or_else(unknown)?;
        Ok(self.before.min(self.after).saturating_sub(cache))
    }
}

/// The files of one cgroup version and the names in its `memory.stat`.
#[derive(Debug)]
struct Cgroup {
    limit: Held,
    usage: Held,
    stat: Held,
    inactive_file: &'static str,
    active_file: &'static str,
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
            active_file: "active_file",
            unwritten: ["file_dirty", "file_writeback"],
        }
    }

    fn v1(dir: &Path) -> Self {
        Self {
            limit: Held::new(dir.join("memory.limit_in_bytes")),
            usage: Held::new(dir.join("memory.usage_in_bytes")),
            stat: Held::new(dir.join("memory.stat")),
            inactive_file: "total_inactive_file",
            active_file: "total_active_file",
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

    /// Shared memory and locked files cannot be dropped: the kernel counts them as
    /// neither `inactive_file` nor `active_file`.
    fn usage(&mut self) -> io::Result<Usage> {
        let before = self.used_bytes()?;
        let [dirty, writeback] = self.unwritten;
        let (inactive, cache) = self.stat.read(|text| {
            let unwritten = stat(text, dirty)?.saturating_add(stat(text, writeback)?);
            let inactive = stat(text, self.inactive_file)?;
            let cache = stat(text, self.active_file)
                .map(|active| active.saturating_add(inactive).saturating_sub(unwritten));
            Some((inactive.saturating_sub(unwritten), cache))
        })?;
        Ok(Usage {
            before,
            after: self.used_bytes()?,
            inactive,
            cache,
        })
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

#[cfg(target_os = "linux")]
fn machine_bytes() -> Option<u64> {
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
fn machine_bytes() -> Option<u64> {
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
    (rc == 0 && size > 0).then_some(size)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn machine_bytes() -> Option<u64> {
    None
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

    fn v2_stat(inactive_mb: u64, active_mb: u64, dirty_mb: u64, writeback_mb: u64) -> String {
        format!(
            "anon 5\nfile 6\nshmem 7\nfile_dirty {}\nfile_writeback {}\ninactive_anon 8\n\
             active_anon 9\ninactive_file {}\nactive_file {}\n",
            dirty_mb * MB,
            writeback_mb * MB,
            inactive_mb * MB,
            active_mb * MB
        )
    }

    /// With the values of the cgroup alone, which must not be taken.
    fn v1_stat(inactive_mb: u64, active_mb: u64, dirty_mb: u64, writeback_mb: u64) -> String {
        format!(
            "cache 6\ndirty 1\nwriteback 2\ninactive_file 3\nactive_file 4\ntotal_cache 6\n\
             total_dirty {}\ntotal_writeback {}\ntotal_inactive_file {}\n\
             total_active_file {}\n",
            dirty_mb * MB,
            writeback_mb * MB,
            inactive_mb * MB,
            active_mb * MB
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
                // The active part counts.
                (V2, v2_stat(inactive, 90, dirty, writeback)),
                (V1, v1_stat(inactive, 90, dirty, writeback)),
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

    /// The container's use if it is nearly full, in MB.
    fn full(use_mb: u64, limit_mb: u64) -> Option<ContainerUse> {
        Some(ContainerUse {
            used_bytes: use_mb * MB,
            limit_bytes: limit_mb * MB,
        })
    }

    #[test]
    fn a_container_is_nearly_full_from_95_percent_without_its_file_cache() {
        // use, inactive, active, dirty and writeback in MB of 1000 → nearly full.
        for (used, [inactive, active, dirty, writeback], expected) in [
            (0, [0; 4], None),
            (949, [0; 4], None),
            (950, [0; 4], full(950, 1000)),
            (1000, [0; 4], full(1000, 1000)),
            (1000, [50, 0, 0, 0], full(950, 1000)),
            (1000, [51, 0, 0, 0], None),
            (1000, [900, 0, 0, 0], None),
            // Also what is read again and again can be dropped.
            (970, [0, 650, 0, 0], None),
            (1000, [20, 30, 0, 0], full(950, 1000)),
            (1000, [20, 31, 0, 0], None),
            // But not what is not on disk yet, on whichever list it is.
            (1000, [0, 650, 600, 0], full(950, 1000)),
            (1000, [0, 650, 0, 600], full(950, 1000)),
            (1000, [300, 350, 400, 200], full(950, 1000)),
            (1000, [300, 350, 400, 199], None),
            (1000, [10, 10, 100, 0], full(1000, 1000)),
            // The files do not fit together: the cache went between the readings.
            (1000, [1100, 0, 0, 0], None),
            (1000, [600, 500, 0, 0], None),
        ] {
            for (names, stat) in [
                (V2, v2_stat(inactive, active, dirty, writeback)),
                (V1, v1_stat(inactive, active, dirty, writeback)),
            ] {
                let texts = [Some(&*bytes(1000)), Some(&*bytes(used)), Some(&*stat)];
                let dir = Dir::with(names, texts);
                let mut memory = dir.memory();
                // No limit is known yet.
                assert_eq!(memory.nearly_full().unwrap(), None);
                memory.read(CHILDREN).unwrap();
                let found = memory.nearly_full().unwrap();
                let cache = [inactive, active, dirty, writeback];
                assert_eq!(found, expected, "{used} {cache:?} {names:?}");
            }
        }
    }

    #[test]
    fn without_the_active_file_cache_there_is_room_but_nobody_is_ended() {
        let (limit, used) = (bytes(1000), bytes(1000));
        for (names, stat) in [(V2, v2_stat(200, 0, 0, 0)), (V1, v1_stat(200, 0, 0, 0))] {
            let line = if names == V2 {
                "\nactive_file 0"
            } else {
                "\ntotal_active_file 0"
            };
            for without in ["", &format!("{line}x"), &line.replace('0', "many")] {
                let stat = stat.replace(line, without);
                let dir = Dir::with(names, [Some(&limit), Some(&used), Some(&stat)]);
                let mut memory = dir.memory();
                assert_eq!(memory.read(CHILDREN).unwrap(), reading(800, 1000));
                assert!(memory.nearly_full().is_err(), "{stat}");
            }
        }
    }

    #[test]
    fn cache_that_changes_during_a_reading_takes_room_but_ends_nobody() {
        // Before, cache, after → for room, to end a child; all in MB.
        for (before, cache, after, at_most, at_least) in [
            (970, 20, 970, 950, 950),
            // 650 MB of cache dropped before it was read.
            (970, 0, 320, 970, 320),
            // Dropped after it was read.
            (970, 650, 320, 320, 0),
            // 300 MB of cache came before it was read, or after.
            (600, 300, 900, 600, 300),
            (600, 0, 960, 960, 600),
            (960, 1000, 960, 960, 0),
        ] {
            let usage = Usage {
                before,
                after,
                inactive: cache,
                cache: Some(cache),
            };
            let found = (usage.at_most(), usage.at_least().unwrap());
            assert_eq!(found, (at_most, at_least), "{usage:?}");
        }
    }

    #[test]
    fn a_look_reads_the_rest_only_if_the_first_number_is_over_the_mark() {
        let (limit, stat) = (bytes(1000), v2_stat(0, 0, 0, 0));
        let dir = Dir::with(V2, [Some(&limit), Some(&bytes(949)), Some(&stat)]);
        let mut memory = dir.memory();
        memory.read(CHILDREN).unwrap();
        for broken in [V2[0], V2[2]] {
            let good = fs::read(dir.0 .0.join(broken)).unwrap();
            dir.write(broken, "lots");
            dir.write(V2[1], bytes(949));
            assert_eq!(memory.nearly_full().unwrap(), None, "{broken}");
            dir.write(V2[1], bytes(960));
            assert!(memory.nearly_full().is_err(), "{broken}");
            dir.write(broken, good);
            assert_eq!(memory.nearly_full().unwrap(), full(960, 1000), "{broken}");
        }
        dir.write(V2[1], "lots");
        assert!(memory.nearly_full().is_err());
        // A limit that was raised counts at once, a lowered one from the next reading.
        dir.write(V2[1], bytes(960));
        dir.write(V2[0], bytes(2000));
        assert_eq!(memory.nearly_full().unwrap(), None);
        dir.write(V2[0], bytes(500));
        memory.read(CHILDREN).unwrap();
        dir.write(V2[1], bytes(480));
        assert_eq!(memory.nearly_full().unwrap(), full(480, 500));
    }

    #[test]
    fn without_a_container_limit_nothing_is_nearly_full() {
        let dir = Dir::with(
            V2,
            [
                Some("max\n"),
                Some(&bytes(16_000)),
                Some(&v2_stat(0, 0, 0, 0)),
            ],
        );
        let mut memory = dir.memory();
        assert_eq!(memory.read(MACHINE).unwrap(), reading(16_000, 16_000));
        assert_eq!(memory.nearly_full().unwrap(), None);
        // Also once a limit is taken away.
        dir.write(V2[0], bytes(16_000));
        memory.read(MACHINE).unwrap();
        assert_eq!(memory.nearly_full().unwrap(), full(16_000, 16_000));
        dir.write(V2[0], "max\n");
        assert_eq!(memory.nearly_full().unwrap(), None);
        assert_eq!(memory.limited, None);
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
            let dir = Dir::with(V2, [v2, Some(&bytes(300)), Some(&v2_stat(0, 0, 0, 0))]);
            for (name, text) in V1.iter().zip([
                v1.map(str::to_string),
                Some(bytes(200)),
                Some(v1_stat(0, 0, 0, 0)),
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
            let dir = Dir::with(V2, [root, Some(&bytes(200)), Some(&v2_stat(0, 0, 0, 0))]);
            let group_dir = "a.slice/b c.scope";
            fs::create_dir_all(dir.0 .0.join(group_dir)).unwrap();
            if let Some(limit) = group {
                dir.write(&format!("{group_dir}/memory.max"), limit);
                dir.write(&format!("{group_dir}/memory.current"), bytes(300));
                dir.write(&format!("{group_dir}/memory.stat"), v2_stat(0, 0, 0, 0));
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
        fs::write(group.join(V2[2]), v2_stat(0, 0, 0, 0)).unwrap();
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
        let dir = Dir::with(V2, [Some(&limit), Some(&used), Some(&v2_stat(0, 0, 0, 0))]);
        let mut memory = ContainerMemory::at(&dir.0 .0, b"0::/\n", None);
        assert_eq!(memory.read(CHILDREN).unwrap(), reading(300, 1000));
        dir.write(V2[0], "max\n");
        assert!(memory.read(CHILDREN).is_err());
    }

    #[test]
    fn a_container_that_cannot_be_read_is_an_error_not_a_guess() {
        let good = v2_stat(400, 0, 0, 0);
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
        let dir = Dir::with(
            V2,
            [Some(&limit), Some(&used), Some(&v2_stat(100, 0, 0, 0))],
        );
        let mut memory = dir.memory();
        assert_eq!(memory.read(CHILDREN).unwrap(), reading(400, 1000));
        dir.write(V2[0], bytes(2000));
        assert_eq!(memory.read(CHILDREN).unwrap(), reading(400, 2000));
        dir.write(V2[0], bytes(800));
        dir.write(V2[1], bytes(600));
        dir.write(V2[2], v2_stat(300, 0, 0, 0));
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
            let dir = Dir::with(V2, [Some(&limit), Some(&used), Some(&v2_stat(0, 0, 0, 0))]);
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
            dir.write(V2[2], v2_stat(0, 0, 0, 0));
            assert_eq!(memory.read(CHILDREN).unwrap(), reading(500, 1000));
        }
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn the_machine_total_is_plausible() {
        let total = machine_bytes().unwrap();
        assert!((256 * MB..NO_LIMIT_BYTES).contains(&total), "{total}");
    }
}
