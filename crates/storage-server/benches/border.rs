//! What storage in another process costs, next to storage in this one, and what
//! one busy process costs another.
//!
//! `cargo bench -p iso4-storage-server`, on a quiet machine. An argument picks
//! one part: `times` or `neighbours`.

#![expect(
    clippy::unwrap_used,
    clippy::print_stdout,
    reason = "a program for a developer"
)]

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use iso4_sqlite::Database;
use iso4_storage::{OpenStore, Save, Storage, StoreId, WorkerId, PAGE_SIZE};
use iso4_storage_link::message::Attach;
use iso4_storage_link::{Control, Deadline, Endpoint, ProcessStart, RemoteSession};

const LIMIT: Duration = Duration::from_secs(600);

fn later() -> Deadline {
    Deadline::new(Instant::now() + LIMIT)
}

struct Program {
    child: Child,
    dir: PathBuf,
    root: PathBuf,
}

impl Program {
    fn start() -> Self {
        let root = new_dir(Path::new(env!("CARGO_TARGET_TMPDIR")));
        let dir = new_dir(&std::env::temp_dir());
        let socket = dir.join("control");
        let child = Command::new(env!("CARGO_BIN_EXE_iso4-storage-server"))
            .arg("--data")
            .arg(&root)
            .arg("--control")
            .arg(&socket)
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut program = Self { child, dir, root };
        let until = Instant::now() + Duration::from_secs(30);
        let deadline = Deadline::new(until);
        while iso4_storage_link::connect(&socket, &deadline).is_err() {
            assert!(
                program.child.try_wait().unwrap().is_none(),
                "storage exited"
            );
            assert!(Instant::now() < until, "storage did not start");
            std::thread::sleep(Duration::from_millis(1));
        }
        program
    }

    #[cfg(target_os = "linux")]
    fn peak_memory_mb(&self) -> u64 {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.child.id())).unwrap();
        let line = status.lines().find(|l| l.starts_with("VmHWM")).unwrap();
        line.split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u64>()
            .unwrap()
            / 1024
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Client {
    control: Control,
    endpoint: Endpoint,
    worker: WorkerId,
}

impl Client {
    fn attach(dir: &Path) -> Self {
        let control = Control::new(&dir.join("control"), later());
        let worker = control.create_worker().unwrap();
        let socket = dir.join(&worker.to_string()[24..]);
        let endpoint = Endpoint::bind(&socket).unwrap();
        control
            .attach(Attach {
                name: worker.to_string(),
                process: ProcessStart::current().unwrap(),
                socket,
                workers: vec![worker],
            })
            .unwrap();
        Self {
            control,
            endpoint,
            worker,
        }
    }

    fn open(&self) -> RemoteSession {
        let store = self.control.create_store(self.worker).unwrap();
        let owner = self.control.claim(self.worker, store).unwrap();
        self.endpoint
            .open_store(self.worker, store, owner, &later())
            .unwrap()
    }
}

fn new_dir(parent: &Path) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let dir = parent.join(format!("iso4-sb-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn shown(name: &str, mut times: Vec<Duration>) {
    times.sort();
    let at = |part: f64| times[((times.len() - 1) as f64 * part) as usize].as_secs_f64() * 1000.0;
    println!(
        "{name:<62} {:>9.4} {:>9.4} {:>9.4}  ({})",
        at(0.5),
        at(0.99),
        at(1.0),
        times.len()
    );
}

fn timed(n: usize, mut before: impl FnMut(), mut what: impl FnMut()) -> Vec<Duration> {
    (0..n)
        .map(|_| {
            before();
            let start = Instant::now();
            what();
            start.elapsed()
        })
        .collect()
}

// ── Times ───────────────────────────────────────────────────────────────────

/// 10,000 small rows and 16 MB of rows of 1 KB.
fn fill(db: &Database) {
    db.run(|c| {
        c.execute_batch(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT, body TEXT);
             WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 10000)
             INSERT INTO items SELECT x, 'item ' || x, printf('%0100d', x) FROM n;
             CREATE TABLE big (id INTEGER PRIMARY KEY, body TEXT);
             WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 16384)
             INSERT INTO big SELECT x, printf('%01024d', x) FROM n;
             PRAGMA cache_size = -65536;",
        )
    })
    .unwrap();
}

fn read_one(db: &Database, id: i64) {
    db.run(|c| {
        c.prepare_cached("SELECT name FROM items WHERE id = ?1")?
            .query_row([id], |r| r.get::<_, String>(0))
    })
    .unwrap();
}

fn read_16_mb(db: &Database) {
    db.run(|c| {
        let mut read = 0;
        for part in 0..16 {
            let mut rows =
                c.prepare_cached("SELECT id, body FROM big WHERE id > ?1 AND id <= ?2")?;
            let mut rows = rows.query([part * 1024, (part + 1) * 1024])?;
            while let Some(row) = rows.next()? {
                read += row.get_ref(1)?.as_str()?.len();
            }
        }
        assert_eq!(read, 16 << 20);
        Ok(())
    })
    .unwrap();
}

/// Empties SQLite's cache.
fn empty(db: &Database) {
    db.run(|c| c.release_memory()).unwrap();
}

#[cfg(target_os = "linux")]
fn from_disk(db: &Database, pages: &std::fs::File) {
    use std::os::fd::AsRawFd as _;
    empty(db);
    // What is not written yet stays in memory.
    pages.sync_all().unwrap();
    // SAFETY: a call on an open file, without pointers.
    let dropped =
        unsafe { libc::posix_fadvise(pages.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    assert_eq!(dropped, 0);
}

fn times_of(name: &str, db: &Database, _pages: &Path) {
    fill(db);
    #[cfg(target_os = "linux")]
    let pages = std::fs::File::open(_pages).unwrap();
    let mut n = 0;
    let mut id = || {
        n = (n + 7919) % 10_000;
        n + 1
    };
    read_one(db, 1);
    let show = |what: &str, times| shown(&format!("{name}: {what}"), times);
    show(
        "small read, in memory",
        timed(5000, || (), || read_one(db, id())),
    );
    show(
        "small save",
        timed(
            400,
            || (),
            || {
                let changed = db.run(|c| {
                    c.prepare_cached("UPDATE items SET name = 'x' || id WHERE id = ?1")?
                        .execute([id()])
                });
                assert_eq!(changed.unwrap(), 1);
            },
        ),
    );
    show(
        "small read, not in memory, kernel cache",
        timed(1000, || empty(db), || read_one(db, id())),
    );
    #[cfg(target_os = "linux")]
    show(
        "small read, not in memory, disk",
        timed(300, || from_disk(db, &pages), || read_one(db, id())),
    );
    read_16_mb(db);
    show("16 MB, in memory", timed(20, || (), || read_16_mb(db)));
    show(
        "16 MB, not in memory, kernel cache",
        timed(20, || empty(db), || read_16_mb(db)),
    );
    #[cfg(target_os = "linux")]
    show(
        "16 MB, not in memory, disk",
        timed(15, || from_disk(db, &pages), || read_16_mb(db)),
    );
}

fn times() {
    for run in 0..3 {
        println!("run {run}: middle, 99 %, slowest, in ms (how many)");
        let here = || {
            let root = new_dir(Path::new(env!("CARGO_TARGET_TMPDIR")));
            let storage = Storage::open(&root).unwrap();
            let worker = storage.create_worker().unwrap();
            let store = storage.create_store(worker).unwrap();
            let owner = storage.claim(worker, store).unwrap();
            let session = storage.open_store(worker, store, owner).unwrap();
            let pages = pages(&root, worker, store);
            times_of("one process", &Database::open(session).unwrap(), &pages);
            std::fs::remove_dir_all(&root).unwrap();
        };
        let there = || {
            let program = Program::start();
            let process = Client::attach(&program.dir);
            let session = process.open();
            let pages = pages(&program.root, process.worker, session.store());
            times_of("two processes", &Database::open(session).unwrap(), &pages);
        };
        if run % 2 == 0 {
            here();
            there();
        } else {
            there();
            here();
        }
    }
}

fn pages(root: &Path, worker: WorkerId, store: StoreId) -> PathBuf {
    root.join(format!("data/{worker}/{store}/pages"))
}

// ── Neighbours ──────────────────────────────────────────────────────────────

struct Neighbour(Child);

impl Drop for Neighbour {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// One process reads and saves a little while another runs the load.
fn next_to(name: &str, load: &str, workers: usize) {
    let program = Program::start();
    let light = Client::attach(&program.dir);
    let db = Database::open(light.open()).unwrap();
    db.run(|c| {
        c.execute_batch(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT, body TEXT);
             WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 10000)
             INSERT INTO items SELECT x, 'item ' || x, printf('%0100d', x) FROM n;",
        )
    })
    .unwrap();
    let neighbour = (workers > 0).then(|| {
        let mut child = Neighbour(
            Command::new(std::env::current_exe().unwrap())
                .arg("--load")
                .arg(load)
                .arg(&program.dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut stdout = child.0.stdout.take().unwrap();
        let (ready, started) = std::sync::mpsc::channel();
        let (send, report) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let first = stdout.read_exact(&mut vec![0; workers]);
            if ready.send(first).is_err() {
                return;
            }
            let mut text = String::new();
            let _ = send.send(stdout.read_to_string(&mut text).map(|_| text));
        });
        // Every busy connection has completed its first operation.
        started.recv_timeout(LIMIT).unwrap().unwrap();
        (child, report)
    });
    let (mut reads, mut saves) = (Vec::new(), Vec::new());
    let start = Instant::now();
    let mut n = 0;
    while start.elapsed() < Duration::from_secs(6) {
        n = (n + 7919) % 10_000;
        reads.extend(timed(1, || empty(&db), || read_one(&db, n + 1)));
        saves.extend(timed(
            1,
            || (),
            || {
                db.run(|c| c.execute("UPDATE items SET name = 'x' WHERE id = ?1", [n + 1]))
                    .unwrap();
            },
        ));
        std::thread::sleep(Duration::from_millis(5));
    }
    if let Some((mut child, report)) = neighbour {
        assert!(child.0.try_wait().unwrap().is_none());
        drop(child.0.stdin.take());
        let until = Instant::now() + LIMIT;
        let report = report.recv_timeout(LIMIT).unwrap().unwrap();
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                break;
            }
            assert!(Instant::now() < until, "load process did not exit");
            std::thread::sleep(Duration::from_millis(1));
        }
        print!("{report}");
    }
    shown(&format!("{name}: small read, kernel cache"), reads);
    shown(&format!("{name}: small save"), saves);
    #[cfg(target_os = "linux")]
    println!(
        "    most memory of the storage program: {} MB",
        program.peak_memory_mb()
    );
}

/// Saves of `mb` one after another, each from one page in memory.
fn save_again(session: &mut RemoteSession, mb: u32, stop: &AtomicBool) {
    let page = [7; PAGE_SIZE];
    let count = mb * 256;
    let (mut done, start) = (0, Instant::now());
    while !stop.load(Ordering::Relaxed) {
        session
            .save(&Save {
                store: session.store(),
                owner: session.owner(),
                last: session.last(),
                size: count,
                pages: (1..=count).map(|no| (no, &page)).collect(),
            })
            .unwrap();
        if done == 0 {
            std::io::stdout().write_all(b".").unwrap();
            std::io::stdout().flush().unwrap();
        }
        done += mb;
    }
    let speed = f64::from(done) / start.elapsed().as_secs_f64();
    println!("    saved {done} MB, {speed:.0} MB/s");
}

fn neighbours() {
    println!("one light process next to: middle, 99 %, slowest, in ms (how many)");
    next_to("nobody", "", 0);
    next_to("reads without pause on 16 connections", "read", 16);
    next_to("small saves without pause on 16 connections", "save", 16);
    next_to("saves of 16 MB", "16", 1);
    next_to("saves of 1 GB", "1024", 1);
}

fn load(kind: &str, dir: &Path) {
    // If a worker fails before it signals readiness, the parent must see EOF.
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        report(panic);
        std::process::exit(1);
    }));
    let heavy = Client::attach(dir);
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        if matches!(kind, "read" | "save") {
            for _ in 0..16 {
                scope.spawn(|| {
                    let mut session = heavy.open();
                    save_again_once(&mut session);
                    let mut page = [0; PAGE_SIZE];
                    if kind == "read" {
                        session.read(1, &mut page).unwrap();
                    }
                    std::io::stdout().write_all(b".").unwrap();
                    std::io::stdout().flush().unwrap();
                    while !stop.load(Ordering::Relaxed) {
                        if kind == "read" {
                            session.read(1, &mut page).unwrap();
                        } else {
                            save_again_once(&mut session);
                        }
                    }
                });
            }
        } else {
            scope.spawn(|| save_again(&mut heavy.open(), kind.parse().unwrap(), &stop));
        }
        // The parent closes stdin when the measurement ends.
        let _ = std::io::stdin().read(&mut [0]);
        stop.store(true, Ordering::Relaxed);
    });
}

fn save_again_once(session: &mut RemoteSession) {
    session
        .save(&Save {
            store: session.store(),
            owner: session.owner(),
            last: session.last(),
            size: 1,
            pages: vec![(1, &[7; PAGE_SIZE])],
        })
        .unwrap();
}

fn main() {
    // SAFETY: this process uses SQLite only through iso4-sqlite, starting here.
    unsafe { iso4_sqlite::set_up() }.unwrap();
    // `cargo test` runs this too, with another argument.
    let parts: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, kind, dir] = parts.as_slice() {
        if flag == "--load" {
            return load(kind, Path::new(dir));
        }
    }
    let bench = parts.iter().any(|p| p == "--bench");
    let picked = |name: &str| parts.iter().any(|p| p == name);
    let all = bench && !picked("times") && !picked("neighbours");
    if all || picked("times") {
        times();
    }
    if all || picked("neighbours") {
        neighbours();
    }
}
