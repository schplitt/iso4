//! A database works in a process under the unchanged sandbox lock, with the
//! storage program outside.

#![expect(clippy::expect_used, clippy::print_stdout, reason = "test code")]

use std::path::Path;
use std::process::{Command, Stdio};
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

#[test]
fn a_database_works_in_the_locked_process() {
    if let Ok(args) = std::env::var(CHILD) {
        child(&args);
        return;
    }
    let dir = std::env::temp_dir().join(format!("iso4-db-{}", std::process::id()));
    let sandbox_dir = dir.join("sandbox");
    std::fs::create_dir_all(&sandbox_dir).expect("directories");
    let control = dir.join("control");
    let server = Server::open(&dir, &control, Limits::default()).expect("storage");
    // Ends with this process.
    std::thread::spawn(move || server.run());
    let control = Control::new(&control, soon());
    let worker = control.create_worker().expect("worker");
    let store = control.create_store(worker).expect("store");
    control.claim(worker, store).expect("claim");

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
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("child");
    let attach = Attach {
        name: "child".into(),
        process: ProcessStart::of(child.id()).expect("start"),
        socket: sandbox_dir.join("storage"),
        workers: vec![worker],
    };
    let until = Instant::now() + Duration::from_secs(20);
    while let Err(e) = control.attach(attach.clone()) {
        assert!(Instant::now() < until, "{e}");
        std::thread::sleep(Duration::from_millis(5));
    }
    let out = child.wait_with_output().expect("child ends");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let report = format!("{:?}\n{stdout}\n{stderr}", out.status);
    assert!(out.status.success(), "{report}");
    for line in [
        "locked",
        "round 1: 1 rows",
        "round 3: 3 rows",
        "passwd true",
    ] {
        assert!(stdout.contains(line), "missing {line:?}\n{report}");
    }
    assert!(stderr.contains("seccomp=on"), "{report}");
    std::fs::remove_dir_all(&dir).ok();
}
