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

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use iso4_sqlite::Database;
use iso4_storage::{OpenStore, Save, Storage, StoreId, WorkerId, PAGE_SIZE};
use iso4_storage_link::message::Attach;
use iso4_storage_link::{Control, Deadline, Endpoint, ProcessStart, RemoteSession};

fn later() -> Deadline {
    Deadline::new(Instant::now() + Duration::from_secs(600))
}

struct Program {
    child: Child,
    dir: PathBuf,
    root: PathBuf,
    control: Control,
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
        while std::os::unix::net::UnixStream::connect(&socket).is_err() {
            std::thread::sleep(Duration::from_millis(1));
        }
        Self {
            child,
            dir,
            root,
            control: Control::new(&socket, later()),
        }
    }

    /// A new worker with an endpoint of its own.
    fn process(&self) -> (Endpoint, WorkerId) {
        let worker = self.control.create_worker().unwrap();
        let socket = self.dir.join(&worker.to_string()[24..]);
        let endpoint = Endpoint::bind(&socket).unwrap();
        self.control
            .attach(Attach {
                name: worker.to_string(),
                process: ProcessStart::current().unwrap(),
                socket,
                workers: vec![worker],
            })
            .unwrap();
        (endpoint, worker)
    }

    fn open(&self, (endpoint, worker): &(Endpoint, WorkerId)) -> RemoteSession {
        let store = self.control.create_store(*worker).unwrap();
        let owner = self.control.claim(*worker, store).unwrap();
        endpoint
            .open_store(*worker, store, owner, &later())
            .unwrap()
    }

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
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        let _ = std::fs::remove_dir_all(&self.dir);
        let _ = std::fs::remove_dir_all(&self.root);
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

/// Empties SQLite's cache, and the kernel's for these pages if asked.
fn empty(db: &Database, pages: Option<&std::fs::File>) {
    db.run(|c| c.release_memory()).unwrap();
    if let Some(pages) = pages {
        use std::os::fd::AsRawFd as _;
        // What is not written yet stays in memory.
        pages.sync_all().unwrap();
        // SAFETY: a call on an open file, without pointers.
        let dropped =
            unsafe { libc::posix_fadvise(pages.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        assert_eq!(dropped, 0);
    }
}

fn times_of(name: &str, db: &Database, pages: &Path) {
    fill(db);
    let pages = std::fs::File::open(pages).unwrap();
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
        timed(1000, || empty(db, None), || read_one(db, id())),
    );
    show(
        "small read, not in memory, disk",
        timed(300, || empty(db, Some(&pages)), || read_one(db, id())),
    );
    read_16_mb(db);
    show("16 MB, in memory", timed(20, || (), || read_16_mb(db)));
    show(
        "16 MB, not in memory, kernel cache",
        timed(20, || empty(db, None), || read_16_mb(db)),
    );
    show(
        "16 MB, not in memory, disk",
        timed(15, || empty(db, Some(&pages)), || read_16_mb(db)),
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
            let process = program.process();
            let session = program.open(&process);
            let pages = pages(&program.root, process.1, session.store());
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

/// One process reads and saves a little; another one does `load` meanwhile.
fn next_to(name: &str, load: impl Fn(&Program, &(Endpoint, WorkerId), &AtomicBool) + Sync) {
    let program = Program::start();
    let light = program.process();
    let heavy = program.process();
    let db = Database::open(program.open(&light)).unwrap();
    db.run(|c| {
        c.execute_batch(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT, body TEXT);
             WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 10000)
             INSERT INTO items SELECT x, 'item ' || x, printf('%0100d', x) FROM n;",
        )
    })
    .unwrap();
    let stop = AtomicBool::new(false);
    let (mut reads, mut saves) = (Vec::new(), Vec::new());
    std::thread::scope(|scope| {
        scope.spawn(|| load(&program, &heavy, &stop));
        std::thread::sleep(Duration::from_millis(300));
        let start = Instant::now();
        let mut n = 0;
        while start.elapsed() < Duration::from_secs(6) {
            n = (n + 7919) % 10_000;
            reads.extend(timed(1, || empty(&db, None), || read_one(&db, n + 1)));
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
        stop.store(true, Ordering::Relaxed);
    });
    shown(&format!("{name}: small read, kernel cache"), reads);
    shown(&format!("{name}: small save"), saves);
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
        done += mb;
    }
    let speed = f64::from(done) / start.elapsed().as_secs_f64();
    println!("    saved {done} MB, {speed:.0} MB/s");
}

fn neighbours() {
    println!("one light process next to: middle, 99 %, slowest, in ms (how many)");
    next_to("nobody", |_, _, _| ());
    next_to(
        "reads without pause on 16 connections",
        |program, heavy, stop| {
            let mut first = program.open(heavy);
            save_again_once(&mut first);
            std::thread::scope(|scope| {
                for _ in 0..16 {
                    scope.spawn(|| {
                        let mut session = program.open(heavy);
                        save_again_once(&mut session);
                        let mut page = [0; PAGE_SIZE];
                        while !stop.load(Ordering::Relaxed) {
                            session.read(1, &mut page).unwrap();
                        }
                    });
                }
            });
        },
    );
    next_to(
        "small saves without pause on 16 connections",
        |program, heavy, stop| {
            std::thread::scope(|scope| {
                for _ in 0..16 {
                    scope.spawn(|| {
                        let mut session = program.open(heavy);
                        while !stop.load(Ordering::Relaxed) {
                            save_again_once(&mut session);
                        }
                    });
                }
            });
        },
    );
    next_to("saves of 16 MB", |program, heavy, stop| {
        save_again(&mut program.open(heavy), 16, stop);
    });
    next_to("saves of 1 GB", |program, heavy, stop| {
        save_again(&mut program.open(heavy), 1024, stop);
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
    // `cargo test` runs this too, with another argument.
    let parts: Vec<String> = std::env::args().skip(1).collect();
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
