//! A database works in a process under the unchanged sandbox lock, with the
//! storage program outside.

#![expect(clippy::expect_used, clippy::print_stdout, reason = "test code")]

use std::fs;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use iso4_sqlite::Database;
use iso4_storage_link::message::Attach;
use iso4_storage_link::{Control, Deadline, Endpoint, ProcessStart};
use iso4_storage_server::{Limits, Server};

const CHILD: &str = "ISO4_TEST_DATABASE_CHILD";

fn soon() -> Deadline {
    Deadline::new(Instant::now() + Duration::from_secs(20))
}

/// The sandbox process, locked in the server's own order.
fn child(args: &str) {
    // SAFETY: this process uses SQLite only through iso4-sqlite, starting here.
    unsafe { iso4_sqlite::set_up() }.expect("SQLite setup");
    let [dir, worker, store] = args.split('\n').collect::<Vec<_>>()[..] else {
        panic!("{args}");
    };
    let sandbox = crate::hardening::lock_files(&format!("{dir}/sock"));
    let endpoint = Endpoint::bind(&Path::new(dir).join("storage")).expect("bind");
    crate::hardening::lock_syscalls(sandbox);
    println!("\nlocked");
    let worker = worker.parse().expect("worker");
    let store = store.parse().expect("store");
    for n in 1..=3 {
        // Each round takes a new connection.
        let session = endpoint
            .open_store(worker, store, 1, &soon())
            .expect("open");
        let db = Database::open(session).expect("database");
        let rows: i64 = db
            .run(|c| {
                c.execute_batch(
                    "CREATE TABLE IF NOT EXISTS t (n, data);
                     INSERT INTO t VALUES (random(), zeroblob(1000000));",
                )?;
                c.query_row(
                    "SELECT count(*) FROM t WHERE length(data) = 1000000",
                    [],
                    |r| r.get(0),
                )
            })
            .expect("rows");
        println!("round {n}: {rows} rows");
    }
    println!("passwd {}", std::fs::read("/etc/passwd").is_err());
}

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let pid = std::process::id();
        for n in 0u64.. {
            let path = std::env::temp_dir().join(format!("iso4-db-{pid}-{n}"));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => panic!("{}: {e}", path.display()),
            }
        }
        unreachable!()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let removed = fs::remove_dir_all(&self.0);
        if !std::thread::panicking() {
            removed.expect("remove database test directory");
        }
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_database_works_in_the_locked_process() {
    if let Ok(args) = std::env::var(CHILD) {
        child(&args);
        return;
    }
    let temp = TestDir::new();
    let dir = &temp.0;
    let sandbox_dir = dir.join("sandbox");
    fs::create_dir(&sandbox_dir).expect("directories");
    let control = dir.join("control");
    let server = Server::open(dir, &control, Limits::default()).expect("storage");
    // Ends with this process.
    std::thread::spawn(move || server.run());
    let control = Control::new(&control, soon());
    let worker = control.create_worker().expect("worker");
    let store = control.create_store(worker).expect("store");
    control.claim(worker, store).expect("claim");

    let stdout = dir.join("stdout");
    let stderr = dir.join("stderr");
    let child = Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "database_in_sandbox::a_database_works_in_the_locked_process",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(
            CHILD,
            format!("{}\n{worker}\n{store}", sandbox_dir.display()),
        )
        .stdout(fs::File::create(&stdout).expect("stdout"))
        .stderr(fs::File::create(&stderr).expect("stderr"))
        .spawn()
        .expect("child");
    let mut guard = ChildGuard(child);
    let child = &mut guard.0;
    let diagnostics = || {
        format!(
            "stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&fs::read(&stdout).unwrap_or_default()),
            String::from_utf8_lossy(&fs::read(&stderr).unwrap_or_default()),
        )
    };
    let attach = Attach {
        name: "child".into(),
        process: ProcessStart::of(child.id()).expect("start"),
        socket: sandbox_dir.join("storage"),
        workers: vec![worker],
    };
    let until = Instant::now() + Duration::from_secs(20);
    control.deadline.set(until);
    while let Err(e) = control.attach(attach.clone()) {
        assert!(Instant::now() < until, "{e}\n{}", diagnostics());
        std::thread::sleep(Duration::from_millis(5));
    }
    let until = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().expect("child status") {
            break status;
        }
        assert!(
            Instant::now() < until,
            "locked child timed out\n{}",
            diagnostics()
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    let stdout = fs::read_to_string(stdout).expect("stdout");
    let stderr = fs::read_to_string(stderr).expect("stderr");
    let report = format!("{status:?}\n{stdout}\n{stderr}");
    assert!(status.success(), "{report}");
    for line in [
        "locked",
        "round 1: 1 rows",
        "round 3: 3 rows",
        "passwd true",
    ] {
        assert!(stdout.contains(line), "missing {line:?}\n{report}");
    }
    assert!(stderr.contains("seccomp=on"), "{report}");
}
