//! The supervisor's reading of a container's memory, under a real limit.
#![cfg(target_os = "linux")]
#![expect(clippy::unwrap_used, reason = "test helpers")]

#[path = "common/limited.rs"]
mod limited;

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::path::Path;

use iso4_pool::ContainerMemory;

const MB: u64 = 1024 * 1024;
const LIMIT: u64 = 300 * MB;

/// A file without a name, so that nothing is left behind.
fn unnamed_file(dir: &Path) -> File {
    let path = dir.join(format!("iso4-container-memory-{}", std::process::id()));
    let mut options = File::options();
    let file = options.read(true).write(true).create_new(true).open(&path);
    let file = file.unwrap();
    std::fs::remove_file(&path).unwrap();
    file
}

fn write_mb(mut file: &File, mb: u64) {
    let block = vec![1; MB as usize];
    for _ in 0..mb {
        file.write_all(&block).unwrap();
    }
}

#[test]
fn file_cache_does_not_fill_the_container_but_shared_and_unsynced_data_do() {
    let name = "file_cache_does_not_fill_the_container_but_shared_and_unsynced_data_do";
    let Some(cgroup) = limited::under_memory_limit(name, LIMIT) else {
        return;
    };
    let mut memory = ContainerMemory::of_this_process().unwrap();
    // Raw and counted use in MB; the children's part must not show up.
    let mut used = |what: &str| {
        let raw = std::fs::read_to_string(cgroup.join("memory.current")).unwrap();
        let raw = raw.trim().parse::<u64>().unwrap() / MB;
        let reading = memory.read(u64::MAX).unwrap();
        assert_eq!(reading.line_bytes, LIMIT / 10 * 9);
        let counted = reading.working_set_bytes / MB;
        println!("{what}: memory.current {raw} MB, counted {counted} MB");
        (raw, counted)
    };
    // Beside the test binary: /tmp may be shared memory itself.
    let exe = std::env::current_exe().unwrap();
    let disk = exe.parent().unwrap();
    let (_, start) = used("at the start");

    let shared = unnamed_file(Path::new("/dev/shm"));
    write_mb(&shared, 60);
    let (_, with_shared) = used("60 MB of shared memory");
    assert!(with_shared >= start + 55, "shared memory counts");

    // The kernel may write the data out at any time: then once more.
    let unsynced_counts = (0..10).any(|_| {
        let file = unnamed_file(disk);
        write_mb(&file, 20);
        used("20 MB not written to disk").1 >= with_shared + 16
    });
    assert!(unsynced_counts, "unsynced data counts");

    // A hole: read through the cache like any data, with nothing to write first.
    let big = unnamed_file(disk);
    big.set_len(400 * MB).unwrap();
    let mut block = vec![0; MB as usize];
    while (&big).read(&mut block).unwrap() > 0 {}
    let (raw, counted) = used("after reading a file of 400 MB");
    // Under load the kernel drops part of it early.
    assert!(raw >= counted + 50, "the file cache is in memory.current");
    assert!(counted >= start + 55, "shared memory still counts");
    assert!(counted <= with_shared + 40, "the file cache does not");
}
