//! What the pool does when its children fill the container, under a real limit.
#![cfg(target_os = "linux")]
#![expect(clippy::unwrap_used, reason = "test helpers")]

#[path = "common/limited.rs"]
mod limited;

use std::fs::File;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::FileExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use iso4_pool::{
    ChildEvent, ChildGone, ContainerMemory, GoneCause, Layout, Pool, PoolEvent, PoolLimits,
};
use iso4_wire::frame::{self, RustToTsMessageType as FromChild, TsToRustMessageType as ToChild};

const MB: u64 = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(60);

/// Held by a test that fills a container: one at a time.
static FILLING: Mutex<()> = Mutex::new(());

struct TempDir(PathBuf);

impl TempDir {
    /// Of this process; one left by an earlier process with its id goes first.
    fn new(parent: &Path) -> Self {
        let dir = parent.join(format!("iso4-nearly-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A pool over the real binary that reads the container it runs in.
struct Container {
    pool: Pool,
    events: Receiver<PoolEvent>,
    layout: Layout,
    /// Dropped after the pool.
    _dir: TempDir,
}

/// A child that serves.
#[derive(Clone)]
struct Served {
    key: String,
    pid: u32,
    socket: PathBuf,
}

impl Container {
    fn new() -> Self {
        let dir = TempDir::new(&std::env::temp_dir());
        let (layout, (tx, events)) = (Layout::new(&dir.0), channel());
        let binary = PathBuf::from(env!("CARGO_BIN_EXE_iso4-v8"));
        let limits = PoolLimits { max_children: 50 };
        let pool = Pool::start(layout.clone(), binary, limits, tx).unwrap();
        Self {
            pool,
            events,
            layout,
            _dir: dir,
        }
    }

    fn start(&self, key: &str) -> Served {
        self.pool.wake(key).unwrap();
        let event = self.events.recv_timeout(TIMEOUT).unwrap();
        let ChildEvent::Ready { id, pid } = event.event else {
            panic!("{event:?}");
        };
        assert_eq!(event.key, key);
        Served {
            key: key.to_string(),
            pid,
            socket: self.layout.socket(id),
        }
    }
}

fn number_in(path: &Path) -> u64 {
    std::fs::read_to_string(path)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// The value of one line of this file.
fn line_in(path: &Path, name: &str) -> u64 {
    let text = std::fs::read_to_string(path).unwrap();
    let mut lines = text.lines().filter_map(|line| line.split_once(' '));
    let (_, value) = lines.find(|(found, _)| *found == name).unwrap();
    value.parse().unwrap()
}

/// How many processes the kernel killed for want of memory.
fn killed_by_the_kernel(cgroup: &Path) -> u64 {
    line_in(&cgroup.join("memory.events"), "oom_kill")
}

/// Resident memory; 0 once the process has given it up.
fn rss_bytes(pid: u32) -> u64 {
    let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).unwrap_or_default();
    let pages = statm.split(' ').nth(1).map_or(0, |n| n.parse().unwrap());
    pages * 4096
}

/// A Node connection to one child.
struct Node {
    key: String,
    stream: UnixStream,
    next_run: u32,
}

fn text(out: &mut Vec<u8>, value: &str) {
    out.extend((value.len() as u32).to_be_bytes());
    out.extend(value.as_bytes());
}

/// What a warm instance of every key runs: `f` says which call of its instance it
/// is, `slow` does so after 40 ms.
const WARM: &str = "const held = new Uint8Array(8 << 20).fill(1); let calls = 0;
export function f() { return `call ${++calls} of ${held.length}` }
export async function slow() { await new Promise((done) => setTimeout(done, 40)); return f() }";

/// `grow` takes this many MB as fast as it can and says how many its instance holds;
/// `hold` keeps the instance from being idle.
const GROWING: &str = "const held = [];
const wait = (ms) => new Promise((done) => setTimeout(done, ms));
export function grow(mb) {
  for (let i = 0; i < mb; i++) held.push(new Uint8Array(1 << 20).fill(1));
  return `holds ${held.length} MB`;
}
export const hold = () => wait(100_000)";

/// Takes 4 MB every 50 ms, `times` times, then holds them for a minute.
fn filling(times: u32) -> String {
    format!(
        "const held = []; const wait = (ms) => new Promise((done) => setTimeout(done, ms));
         for (let i = 0; i < {times}; i++) {{
           held.push(new Uint8Array(4 << 20).fill(1)); await wait(50);
         }}
         await wait(60_000); export default held.length"
    )
}

/// Waits, then takes memory without end: `mb` MB as fast as it can, a pause, and
/// again.
fn filling_fast(wait_ms: u32, mb: u32, pause_ms: u32) -> String {
    format!(
        "const wait = (ms) => new Promise((done) => setTimeout(done, ms)); const held = [];
         for (let i = 0, ms = {wait_ms}; ; i++) {{
           if (i % {mb} === 0) {{ await wait(ms); ms = {pause_ms}; }}
           held.push(new Uint8Array(1 << 20).fill(1));
         }}"
    )
}

/// An optional limit of 0, which is none.
const NO_LIMIT: [u8; 5] = [1, 0, 0, 0, 0];

/// The eight limits of a run that may take a minute.
fn long_limits() -> Vec<u8> {
    let mut limits = Vec::new();
    for limit_ms in [60_000u32, 120_000] {
        limits.push(1);
        limits.extend(limit_ms.to_be_bytes());
    }
    limits.extend([0; 6]);
    limits
}

impl Node {
    fn new(served: &Served) -> Self {
        let mut stream = UnixStream::connect(&served.socket).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        let auth = frame::encode_authenticate_payload(&frame::AuthenticatePayload {
            version: frame::VERSION.to_string(),
            role: frame::PeerRole::Node,
            incarnation: None,
            // A null in V8's format 15.
            probe: vec![0xFF, 0x0F, 0x30],
            descriptor_token: vec![1; 16],
            member: Some(iso4_types::MemberId([1; 16])),
            pinned: false,
        });
        frame::write_ts_to_rust_frame(&mut stream, ToChild::Authenticate, &auth).unwrap();
        let hello = frame::read_rust_to_ts_frame(&mut stream).unwrap();
        let hello = frame::parse_hello_payload(&hello.payload).unwrap();
        assert_eq!(hello.status, frame::HelloStatus::Ok, "{}", hello.message);
        Self {
            key: served.key.clone(),
            stream,
            next_run: 0,
        }
    }

    /// Starts a one-off without a memory cap that may take a minute.
    fn run(&mut self, code: &str) {
        self.next_run += 1;
        let mut p = self.next_run.to_be_bytes().to_vec();
        p.push(1);
        text(&mut p, &self.key);
        text(&mut p, code);
        // No filename and no heap cap.
        p.push(0);
        p.extend(NO_LIMIT);
        p.push(0);
        p.extend(long_limits());
        // No globals, imports or call.
        p.extend([0; 9]);
        frame::write_ts_to_rust_frame(&mut self.stream, ToChild::Run, &p).unwrap();
    }

    /// Stores [`WARM`] as a prefix and returns its hash.
    fn prepare(&mut self) -> [u8; 16] {
        self.prepare_code(WARM, &[0])
    }

    fn prepare_code(&mut self, source: &str, heap_cap: &[u8]) -> [u8; 16] {
        let mut code = Vec::new();
        text(&mut code, source);
        code.push(0);
        let shape = [0; 8];
        let hash = frame::prefix_hash(&code, &shape);
        let mut p = 1u32.to_be_bytes().to_vec();
        p.extend(hash);
        text(&mut p, "warm");
        p.push(1);
        text(&mut p, &self.key);
        p.extend(code);
        p.extend(heap_cap);
        p.push(0);
        p.extend(shape);
        frame::write_ts_to_rust_frame(&mut self.stream, ToChild::Precompile, &p).unwrap();
        let answer = frame::read_rust_to_ts_frame(&mut self.stream).unwrap();
        assert_eq!(answer.message_type, FromChild::PrecompileResult);
        hash
    }

    fn call(&mut self, hash: [u8; 16], export: &str) {
        // An empty array in V8's format 15.
        self.call_with(hash, export, &[0; 8], &[0xFF, 0x0F, b'A', 0, b'$', 0, 0]);
    }

    /// Calls `hold` of [`GROWING`].
    fn hold(&mut self, hash: [u8; 16]) {
        let none = [0xFF, 0x0F, b'A', 0, b'$', 0, 0];
        self.call_with(hash, "hold", &long_limits(), &none);
    }

    /// Calls `grow` of [`GROWING`].
    fn grow(&mut self, hash: [u8; 16], mb: u64) {
        // An array with one signed number.
        let mut args = vec![0xFF, 0x0F, b'A', 1, b'I'];
        let mut rest = mb * 2;
        while rest >= 0x80 {
            args.push(rest as u8 | 0x80);
            rest >>= 7;
        }
        args.extend([rest as u8, b'$', 0, 1]);
        self.call_with(hash, "grow", &long_limits(), &args);
    }

    fn call_with(&mut self, hash: [u8; 16], export: &str, limits: &[u8], args: &[u8]) {
        self.next_run += 1;
        let mut p = self.next_run.to_be_bytes().to_vec();
        text(&mut p, "warm");
        p.extend(hash);
        p.extend(limits);
        // No globals or imports.
        p.extend([0; 8]);
        text(&mut p, export);
        p.extend((args.len() as u32).to_be_bytes());
        p.extend(args);
        frame::write_ts_to_rust_frame(&mut self.stream, ToChild::PrefixRun, &p).unwrap();
    }

    /// The next result: whether the run succeeded, and the payload as text; `None`
    /// once the child is gone.
    fn result(&mut self) -> Option<(bool, String)> {
        let frame = loop {
            let frame = frame::read_rust_to_ts_frame(&mut self.stream).ok()?;
            if frame.message_type != FromChild::Started {
                break frame;
            }
        };
        assert_eq!(frame.message_type, FromChild::Result);
        let text = String::from_utf8_lossy(&frame.payload).into_owned();
        Some((frame.payload[8] == 1, text))
    }

    /// A call of `f` that succeeds once there is room for its isolate.
    fn served(&mut self, hash: [u8; 16]) -> String {
        let since = Instant::now();
        loop {
            self.call(hash, "f");
            let (ok, text) = self.result().unwrap();
            if ok {
                return text;
            }
            let full = text.contains("ERR_CAPACITY_MEMORY") && since.elapsed() < TIMEOUT;
            assert!(full, "{}: {text}", self.key);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Calls the instance of this key without a break, so that it is never idle, until
/// `stop` is set. Every call has to succeed; returns their number.
fn keep_calling(served: &Served, stop: &AtomicBool) -> usize {
    let mut node = Node::new(served);
    let hash = node.prepare();
    for _ in 0..4 {
        node.call(hash, "slow");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut calls = 0;
    while !stop.load(Ordering::Relaxed) {
        let (ok, text) = node.result().unwrap();
        assert!(ok, "after {calls} calls: {text}");
        calls += 1;
        node.call(hash, "slow");
    }
    calls
}

/// Whether a new isolate may start in this child; it is refused only for memory.
fn starts_an_isolate(node: &mut Node) -> bool {
    node.run("export default 1");
    let (ok, text) = node.result().unwrap();
    assert!(ok || text.contains("ERR_CAPACITY_MEMORY"), "{text}");
    ok
}

/// Until there is room again.
fn wait_for_room(node: &mut Node) {
    let since = Instant::now();
    while !starts_an_isolate(node) {
        assert!(since.elapsed() < TIMEOUT, "still no room");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Set once dropped, also by a failed assertion.
struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[test]
fn a_full_container_ends_its_biggest_child_and_all_others_go_on() {
    let name = "a_full_container_ends_its_biggest_child_and_all_others_go_on";
    let _alone = FILLING.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(cgroup) = limited::under_memory_limit(name, 1024 * MB) else {
        return;
    };
    let container = Container::new();
    let small = container.start("small");
    let [first, second, third, quick] =
        ["first", "second", "third", "quick"].map(|key| container.start(key));
    // Each with an idle instance that holds some memory.
    let mut idle: Vec<(Node, [u8; 16])> = (0..16)
        .map(|n| {
            let mut node = Node::new(&container.start(&format!("idle {n}")));
            let hash = node.prepare();
            assert!(node.served(hash).contains("call 1 of"));
            (node, hash)
        })
        .collect();
    let mut probe = Node::new(&container.start("probe"));
    assert!(starts_an_isolate(&mut probe));

    // Until the next child is gone: its key and memory, and how many isolates were
    // refused meanwhile.
    let next_gone = |probe: &mut Node| {
        let (since, mut refused) = (Instant::now(), 0);
        loop {
            refused += usize::from(!starts_an_isolate(probe));
            match container.events.recv_timeout(Duration::from_millis(5)) {
                Err(_) => assert!(since.elapsed() < TIMEOUT, "nobody was ended"),
                Ok(event) => {
                    let ChildEvent::Gone(gone) = event.event else {
                        panic!("{event:?}");
                    };
                    println!("{}: {}", event.key, gone.cause);
                    let GoneCause::ContainerFull { rss_bytes, .. } = gone.cause else {
                        panic!("{} ended otherwise", event.key);
                    };
                    return (event.key, rss_bytes / MB, refused);
                }
            }
        }
    };
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let calls = scope.spawn(|| keep_calling(&small, &stop));
        let stop = Stop(&stop);
        // The first ends up alone, and needs over half a second from the line to the
        // mark: more than two readings that can refuse and ask for memory.
        let mut slow = [&first, &second, &third].map(Node::new);
        for (node, times) in slow.iter_mut().zip([220, 30, 30]) {
            node.run(&filling(times));
        }
        let (key, mb, refused) = next_gone(&mut probe);
        assert_eq!(key, "first");
        assert!(mb > 200, "{mb} MB");
        assert!(refused > 0, "new isolates started in a full container");
        // Its run ends like those of any lost child.
        assert_eq!(slow[0].result(), None);

        // Two at once and fast, from isolates that were let in while there was room.
        // With pauses: without any a busy machine can be late in this small container.
        let mut fast: Vec<Node> = (0..2).map(|_| Node::new(&quick)).collect();
        wait_for_room(&mut fast[0]);
        for node in &mut fast {
            node.run(&filling_fast(500, 8, 15));
        }
        let (key, mb, _) = next_gone(&mut probe);
        assert_eq!(key, "quick");
        assert!(mb > 200, "{mb} MB");

        wait_for_room(&mut probe);
        drop(stop);
        let calls = calls.join().unwrap();
        println!("{calls} calls of the small key");
        assert!(calls > 50, "{calls} calls");
    });
    // The idle ones are all there, and some gave their instance back.
    let again = idle.iter_mut().map(|(node, hash)| node.served(*hash));
    let emptied = again.filter(|text| text.contains("call 1 of")).count();
    println!("{emptied} idle instances given back");
    assert!(emptied > 0, "no idle memory was given back");
    // A key whose child was ended gets the next one, and it works.
    let mut node = Node::new(&container.start("quick"));
    let hash = node.prepare();
    node.served(hash);
    let peak = number_in(&cgroup.join("memory.peak")) / MB;
    println!("at most {peak} MB in use, file cache and all");
    assert_eq!(killed_by_the_kernel(&cgroup), 0);
}

/// A file on disk that is in the page cache again after each [`Self::touch`].
struct HotFile {
    file: File,
    mapped: &'static [AtomicU8],
    /// How much of it is used.
    bytes: usize,
}

impl HotFile {
    const MAX: usize = 700 << 20;

    /// A hole: in the cache like any data, with nothing to write first.
    fn new(dir: &Path) -> Self {
        let mut options = File::options();
        let file = options.read(true).write(true).create_new(true);
        let file = file.open(dir.join("hot")).unwrap();
        file.set_len(Self::MAX as u64).unwrap();
        // SAFETY: a new mapping at an address the kernel picks touches nothing else.
        let start = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                Self::MAX,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(start, libc::MAP_FAILED);
        // SAFETY: the mapping has this length, as the file does, and is only read; it
        // stays until the process ends.
        let mapped = unsafe { std::slice::from_raw_parts(start.cast(), Self::MAX) };
        Self {
            file,
            mapped,
            bytes: 0,
        }
    }

    /// Uses `bytes` more, and reads them twice.
    fn grow(&mut self, bytes: usize) {
        assert!(self.bytes + bytes <= Self::MAX, "the file is too small");
        let mut block = vec![0; bytes];
        for _ in 0..2 {
            self.file
                .read_exact_at(&mut block, self.bytes as u64)
                .unwrap();
        }
        self.bytes += bytes;
    }

    /// Uses nothing, and has the kernel drop it from the cache.
    fn forget(&mut self) {
        self.bytes = 0;
        let start = self.mapped.as_ptr().cast_mut().cast();
        // SAFETY: both only drop pages of this file, which are read from it again when
        // they are used.
        let dropped = unsafe {
            [
                libc::madvise(start, Self::MAX, libc::MADV_DONTNEED),
                libc::posix_fadvise(self.file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED),
            ]
        };
        assert_eq!(dropped, [0, 0]);
    }

    /// Reads a byte of every page that is used.
    fn touch(&self) {
        for page in self.mapped[..self.bytes].chunks(4096) {
            page[0].load(Ordering::Relaxed);
        }
    }
}

#[test]
fn much_active_file_cache_ends_no_child_and_gives_way_to_one_that_grows() {
    let name = "much_active_file_cache_ends_no_child_and_gives_way_to_one_that_grows";
    let limit = 1024 * MB;
    let mark = limit / 100 * 95;
    let _alone = FILLING.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(cgroup) = limited::under_memory_limit(name, limit) else {
        return;
    };
    let container = Container::new();
    let mut other = Node::new(&container.start("other"));
    let hash = other.prepare();
    other.served(hash);
    let mut node = Node::new(&container.start("growing"));
    let hash = node.prepare_code(GROWING, &NO_LIMIT);
    // New isolates are refused later, so the one that grows starts now, and is kept
    // from giving its memory back.
    node.grow(hash, 300);
    let (ok, text) = node.result().unwrap();
    assert!(ok && text.contains("holds 300 MB"), "{text:?}");
    node.hold(hash);

    let raw = || number_in(&cgroup.join("memory.current"));
    let stat = |name| line_in(&cgroup.join("memory.stat"), name);
    let events = |name| line_in(&cgroup.join("memory.events"), name);
    // What is left without all file cache that is on disk.
    let real = || {
        let cache = stat("inactive_file") + stat("active_file");
        let unwritten = stat("file_dirty") + stat("file_writeback");
        raw().saturating_sub(cache.saturating_sub(unwritten))
    };
    let show = |what: &str| {
        let numbers = [
            raw(),
            stat("active_file"),
            stat("inactive_file"),
            stat("anon"),
            real(),
        ];
        let [raw, active, inactive, anon, real] = numbers.map(|bytes| bytes / MB);
        let [max, oom, killed] = ["max", "oom", "oom_kill"].map(events);
        println!(
            "{what}: raw {raw} MB, active {active}, inactive {inactive}, anon {anon}, \
             without cache {real}; max {max}, oom {oom}, oom_kill {killed}"
        );
    };
    let nobody_ended = || {
        let event = container.events.try_recv();
        assert!(event.is_err(), "{event:?}");
    };
    let before = ["oom", "oom_kill"].map(events);
    show("before the cache");

    // Beside the test binary: /tmp may be shared memory itself.
    let exe = std::env::current_exe().unwrap();
    let disk = TempDir::new(exe.parent().unwrap());
    let mut hot = HotFile::new(&disk.0);
    // Some kernels call cache active only once they had to look for some to drop, and a
    // machine short of memory drops part of it at any time. So a little too much is
    // held, with the file in use, until the container is over the mark even without the
    // inactive cache. A kernel that does not get there soon only has to have much of it.
    let (mut ballast, mut over, since) = (Vec::new(), 0, Instant::now());
    while over < 100 {
        if since.elapsed() >= TIMEOUT {
            show("no active file");
            panic!("over the mark {over} times");
        }
        nobody_ended();
        let soon = since.elapsed() < TIMEOUT / 4;
        let inactive = if soon { stat("inactive_file") } else { 0 };
        if stat("active_file") >= 200 * MB && raw().saturating_sub(inactive) >= mark {
            // Long enough for many looks of the pool.
            over += 1;
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        if hot.bytes == 0 || ballast.len() == 40 {
            show("the file read anew");
            ballast.clear();
            hot.forget();
            for _ in 0..(limit / 100 * 98).saturating_sub(real()) / (4 * MB) {
                hot.grow(4 << 20);
            }
            hot.touch();
        }
        ballast.push(std::hint::black_box(vec![1u8; 4 << 20]));
        if !soon {
            hot.touch();
        }
    }
    println!("{:?}, {} times 4 MB", since.elapsed(), ballast.len());
    show("the file active");
    if since.elapsed() >= TIMEOUT / 4 {
        println!("a weak start: the inactive cache alone may explain that nobody was ended");
    }
    assert!(real() < mark);

    // The kernel has to drop most of the cache now.
    let more = (limit / 100 * 88 - real()) / MB;
    assert!(more > 100, "{more} MB");
    let (full, since) = (events("max"), Instant::now());
    node.grow(hash, more);
    let (ok, text) = node.result().expect("the child that grew is gone");
    println!("{more} MB more after {:?}", since.elapsed());
    // The pool looks at it for a while.
    std::thread::sleep(Duration::from_millis(300));
    show("grown");
    let holds = format!("holds {} MB", 300 + more);
    assert!(ok && text.contains(&holds), "{text:?}");
    nobody_ended();
    assert!(events("max") > full, "the kernel had nothing to drop");
    assert_eq!(["oom", "oom_kill"].map(events), before);
}

/// The size in MB, the number of threads that fill and the number of runs.
const SIZE_VAR: &str = "ISO4_MEASURE_MB";
const THREADS_VAR: &str = "ISO4_MEASURE_THREADS";
const RUNS_VAR: &str = "ISO4_MEASURE_RUNS";

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |value| value.parse().unwrap())
}

/// What a measurement may fill, so that it cannot take the machine down.
fn may_fill(size_mb: u64, available_mb: u64) -> bool {
    size_mb <= 4096 && size_mb <= available_mb / 2
}

#[test]
fn a_measurement_fills_at_most_4_gb_and_half_of_the_free_memory() {
    for (size_mb, available_mb, may) in [
        (4096, 8192, true),
        (4097, 100_000, false),
        (1024, 2047, false),
        (u64::MAX, u64::MAX, false),
    ] {
        assert_eq!(may_fill(size_mb, available_mb), may, "{size_mb}");
    }
}

fn available_mb() -> u64 {
    let info = std::fs::read_to_string("/proc/meminfo").unwrap();
    let line = info.lines().find_map(|l| l.strip_prefix("MemAvailable:"));
    let kb = line.unwrap().trim().strip_suffix(" kB").unwrap();
    kb.parse::<u64>().unwrap() / 1024
}

/// No test: prints one line per run, each in a container of its own, for the
/// settings above; one with `valid=false` does not count. Run it with `--ignored
/// --nocapture --exact` and its name.
/// Times count from when this test, not the pool, sees the use cross the mark.
#[test]
#[ignore = "a measurement, which needs a quiet machine and free memory"]
fn measure_how_far_the_use_jumps() {
    let name = "measure_how_far_the_use_jumps";
    let _alone = FILLING.lock().unwrap_or_else(PoisonError::into_inner);
    let (size_mb, threads) = (setting(SIZE_VAR, 1024), setting(THREADS_VAR, 1));
    let settings = format!("size={size_mb} threads={threads}");
    if std::env::var_os(limited::LIMIT_VAR).is_some() {
        let cgroup = limited::under_memory_limit(name, size_mb * MB).unwrap();
        println!("{settings} {}", fill_once(&cgroup, size_mb * MB, threads));
        return;
    }
    let runs = setting(RUNS_VAR, 5);
    let vars = [
        (SIZE_VAR, size_mb),
        (THREADS_VAR, threads),
        (RUNS_VAR, runs),
    ];
    for run in 1..=runs {
        let available_mb = available_mb();
        assert!(
            may_fill(size_mb, available_mb),
            "{size_mb} MB is over 4096 or over half of the {available_mb} MB available"
        );
        let out = limited::run_limited(name, size_mb * MB, &vars);
        let out = out.expect("no memory limit to be had");
        let text = String::from_utf8_lossy(&out.stdout);
        match text.lines().find(|line| line.starts_with(&settings)) {
            Some(line) => println!("run={run} {line}"),
            None => {
                let errors = String::from_utf8_lossy(&out.stderr);
                println!("run={run} {settings} held=false {}\n{errors}", out.status);
            }
        }
    }
}

/// How many threads of this child run sandboxes: its `--cores`.
fn cores_of(served: &Served) -> u64 {
    let line = std::fs::read_to_string(format!("/proc/{}/cmdline", served.pid)).unwrap();
    let mut args = line.split('\0').skip_while(|arg| *arg != "--cores");
    args.nth(1).unwrap().parse().unwrap()
}

/// Fills the container from one of four keys and says what became of it.
fn fill_once(cgroup: &Path, limit: u64, threads: u64) -> String {
    let container = Container::new();
    for key in ["one", "two", "three"] {
        let mut node = Node::new(&container.start(key));
        let hash = node.prepare();
        node.served(hash);
    }
    let filler = container.start("filler");
    let cores = cores_of(&filler);
    let mut nodes: Vec<Node> = Vec::new();
    // Well after the last of them has started.
    let (start, begin) = (Instant::now(), Duration::from_secs(3));
    for _ in 0..threads {
        let mut node = Node::new(&filler);
        node.run(&filling_fast(
            begin.saturating_sub(start.elapsed()).as_millis() as u32,
            u32::MAX,
            0,
        ));
        nodes.push(node);
    }
    std::thread::sleep(Duration::from_secs(2));
    let mut files = ContainerMemory::of_this_process().unwrap();
    let before = files.read(0).unwrap().working_set_bytes;
    let (line, mark) = (limit / 10 * 9, limit / 100 * 95);
    let since = |at: Option<Instant>| at.map_or(-1.0, |at| at.elapsed().as_secs_f64() * 1000.0);
    // When the mark was passed; then in ms from there.
    let (mut passed, mut emptied, mut free) = (None, None, None);
    let (mut peak, mut at_line) = (0, None);
    let mut gone = None;
    // After the end it goes on until the memory is free, but not for long.
    let (gone, gone_after) = loop {
        let used = files.read(0).unwrap().working_set_bytes;
        peak = peak.max(used);
        if used >= line && at_line.is_none() {
            at_line = Some(Instant::now());
        }
        if used >= mark && passed.is_none() {
            passed = Some((Instant::now(), since(at_line)));
        }
        if let Some((at, _)) = passed {
            if emptied.is_none() && rss_bytes(filler.pid) == 0 {
                emptied = Some(since(Some(at)));
            }
            if emptied.is_some() && free.is_none() && used < line {
                free = Some(since(Some(at)));
            }
        }
        if gone.is_none() {
            let event = container.events.try_recv().ok();
            let event = event.filter(|e| matches!(e.event, ChildEvent::Gone(_)));
            gone = event.map(|e| (e, since(passed.map(|(at, _)| at)), Instant::now()));
            assert!(start.elapsed() < TIMEOUT, "nothing was ended");
        }
        if let Some((event, after, at)) = gone.take() {
            if free.is_some() || at.elapsed() >= Duration::from_secs(1) {
                break (event, after);
            }
            gone = Some((event, after, at));
        }
        std::thread::sleep(Duration::from_micros(200));
    };
    // A run never ends by itself, so any result is a refusal or another failure.
    let failed = nodes.iter_mut().filter_map(|node| {
        node.stream.set_nonblocking(true).unwrap();
        node.result()
    });
    let failed = failed.count() as u64;
    let found = match &gone.event {
        ChildEvent::Gone(ChildGone {
            cause: GoneCause::ContainerFull { used_bytes, .. },
            ..
        }) => *used_bytes,
        _ => 0,
    };
    let killed = killed_by_the_kernel(cgroup);
    let mb = |bytes: u64| bytes as f64 / MB as f64;
    let over = |from: u64| mb(peak.max(found)) - mb(from);
    let ms = |ms: Option<f64>| ms.map_or("-".to_string(), |ms| format!("{ms:.1}"));
    format!(
        "cores={cores} running={} failed_runs={failed} valid={} held={} ended={} before_mb={:.0} at_look_mb={:.0} peak_mb={:.0} over_line_mb={:.0} \
         over_mark_mb={:.0} kernel_peak_mb={:.0} from_line_to_mark_ms={} \
         from_mark: killed_ms={} free_ms={} gone_ms={gone_after:.1} oom_kill={killed}",
        (threads - failed).min(cores),
        failed == 0,
        killed == 0 && found > 0 && gone.key == "filler",
        gone.key,
        mb(before),
        mb(found),
        mb(peak.max(found)),
        over(line),
        over(mark),
        mb(number_in(&cgroup.join("memory.peak"))),
        ms(passed.map(|(_, ms)| ms)),
        ms(emptied),
        ms(free),
    )
}
