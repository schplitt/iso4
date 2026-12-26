//! The supervisor's reading of a container's memory, under a real limit.
#![cfg(target_os = "linux")]
#![expect(clippy::unwrap_used, reason = "test helpers")]

#[path = "common/limited.rs"]
mod limited;
#[path = "../../pool/tests/common/mod.rs"]
mod supervisor;

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use supervisor::Message;

use iso4_pool::{ChildEvent, ContainerMemory, Layout, Pool, PoolLimits, WakeError};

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

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Fills a container of 600 MB over its line of 540 MB, until the drop of this.
fn fill_over_the_line() -> Vec<Vec<u8>> {
    let mut memory = ContainerMemory::of_this_process().unwrap();
    let (mut filled, since) = (Vec::new(), Instant::now());
    loop {
        let reading = memory.read(0).unwrap();
        if reading.working_set_bytes >= reading.line_bytes + 5 * MB {
            break;
        }
        let used = reading.working_set_bytes / MB;
        assert!(filled.len() < 110, "550 MB filled, but only {used} counted");
        assert!(since.elapsed() < Duration::from_secs(60), "{used} MB used");
        // Written, so it is in memory.
        filled.push(std::hint::black_box(vec![1u8; 5 * MB as usize]));
    }
    filled
}

#[test]
fn a_pool_starts_no_child_in_a_full_container() {
    let name = "a_pool_starts_no_child_in_a_full_container";
    if limited::under_memory_limit(name, 2 * LIMIT).is_none() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("iso4-full-container-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    // Declared before the pool, so it goes after it.
    let dir = TempDir(dir);
    let (tx, events) = channel();
    let (layout, limits) = (Layout::new(&dir.0), PoolLimits { max_children: 10 });
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_iso4-v8"));
    let pool = Pool::start(layout, binary, limits, tx).unwrap();
    let ready = |key: &str| loop {
        let next = events.recv_timeout(Duration::from_secs(60)).unwrap();
        if next.key == key {
            break assert!(matches!(next.event, ChildEvent::Ready { .. }), "{next:?}");
        }
    };
    pool.wake("a key").unwrap();
    ready("a key");

    let filled = fill_over_the_line();
    // A wake before the pool's next reading may still start a child.
    let refused = (0..5).any(|n| {
        std::thread::sleep(Duration::from_secs(1));
        pool.wake(&format!("early key {n}")) == Err(WakeError::NoMemory)
    });
    assert!(refused, "the pool never saw the full container");
    assert_eq!(pool.wake("another key"), Err(WakeError::NoMemory));
    pool.wake("a key").unwrap();
    drop(filled);
    supervisor::wait_until("still full", || pool.wake("another key").is_ok());
    ready("another key");
}

#[test]
fn a_supervisor_says_that_memory_keeps_it_from_a_start() {
    let name = "a_supervisor_says_that_memory_keeps_it_from_a_start";
    if limited::under_memory_limit(name, 2 * LIMIT).is_none() {
        return;
    }
    let binary = Path::new(env!("CARGO_BIN_EXE_iso4-v8"));
    let program = binary.with_file_name("iso4-supervisor");
    let dir = supervisor::TempDir::new();
    let filled = fill_over_the_line();
    let lines = supervisor::start(&program, &dir.0, binary);
    assert_eq!(lines, [iso4_wire::frame::VERSION, "ready"]);
    let mut host = supervisor::join(&dir.0);
    let first = supervisor::next(&mut host);
    let Some(Message::Unavailable { no_memory, text }) = first else {
        panic!("{first:?}");
    };
    assert!(no_memory && text.contains("no free memory"), "{text}");
    // Two more tries at least. One that joins later is told the same.
    std::thread::sleep(Duration::from_millis(700));
    let mut other = supervisor::join(&dir.0);
    assert_eq!(
        supervisor::next(&mut other),
        Some(Message::Unavailable { no_memory, text })
    );
    drop(filled);
    // Said once, however often it tried.
    let next = supervisor::next(&mut other);
    assert!(matches!(next, Some(Message::Ready { .. })), "{next:?}");
    let next = supervisor::next(&mut host);
    assert!(matches!(next, Some(Message::Ready { .. })), "{next:?}");
    drop(other);
    host.shutdown(std::net::Shutdown::Write).unwrap();
    supervisor::read_to_end(host);
}
