//! While this SQL runs, SQLite's own file layers do not make the call they open files
//! with. On Linux `trace` also shows the paths that this thread opens, and the test
//! compares the files that are open before and after. One test in a process of its own:
//! it swaps that call, and the swap stays after SQLite is shut down. The setup allows
//! it here: the call belongs only to the layers that it takes out.
//!
//! That process gets no environment variables of whoever runs the tests. So this does not
//! show what they can add: with `TZ` or `TZDIR` the C library looks for time zone files in
//! the place they name, and `LD_PRELOAD` brings code that may open anything.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;
#[cfg(target_os = "linux")]
mod trace;

use std::ffi::{c_char, c_int};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use common::{claim_and_open, count, file_layers, TempDir};
use iso4_storage::Storage;
use rusqlite::{ffi, Connection};

/// The id of the process that started the SQL test.
const ENV: &str = "ISO4_SQLITE_FILES_TEST";

#[cfg(target_os = "linux")]
const ZONE: &str = "/usr/share/zoneinfo/Europe/Berlin";

static OPENED: AtomicU32 = AtomicU32::new(0);

/// Stands in for open(2) in SQLite's own file layers, and fails.
unsafe extern "C" fn counting_open(_: *const c_char, _: c_int, _: c_int) -> c_int {
    OPENED.fetch_add(1, Ordering::Relaxed);
    -1
}

/// What this process has open right now, without the directory that is listed for it.
#[cfg(target_os = "linux")]
fn open_files() -> Vec<String> {
    let own = format!("/proc/{}/fd", std::process::id());
    let mut files: Vec<String> = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .map(|e| std::fs::read_link(e.unwrap().path()).unwrap())
        .map(|p| p.display().to_string())
        .filter(|p| *p != own)
        .collect();
    files.sort();
    files
}

#[cfg(not(target_os = "linux"))]
fn open_files() -> Vec<String> {
    Vec::new()
}

#[test]
fn this_sql_opens_no_file() {
    let parent = std::os::unix::process::parent_id().to_string();
    if std::env::var(ENV) != Ok(parent) {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.env_clear().env(ENV, std::process::id().to_string());
        #[cfg(target_os = "linux")]
        {
            // The trace sees attempted opens, including those that fail.
            std::fs::read(ZONE).unwrap();
            command.env("TZ", ZONE);
        }
        let ran = command
            .args(["this_sql_opens_no_file", "--exact"])
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&ran.stdout);
        let errors = String::from_utf8_lossy(&ran.stderr);
        assert!(
            ran.status.success() && said.contains("1 passed"),
            "{}\n{said}\n{errors}",
            ran.status
        );
        return;
    }

    let dir = TempDir::new("files");
    let outside = dir.0.join("outside.db");
    let outside = outside.to_str().unwrap();
    // As it stands between quotes in SQL.
    let quoted = outside.replace('\'', "''");

    // SAFETY: SQLite's own layer is registered; the call has the signature
    // SQLite uses for "open".
    unsafe {
        let unix = ffi::sqlite3_vfs_find(c"unix".as_ptr());
        assert!(!unix.is_null());
        let set = (*unix).xSetSystemCall.unwrap();
        let open: unsafe extern "C" fn(*const c_char, c_int, c_int) -> c_int = counting_open;
        let open = std::mem::transmute::<*const (), ffi::sqlite3_syscall_ptr>(open as *const ());
        assert_eq!(set(unix, c"open".as_ptr(), open), ffi::SQLITE_OK);
    }
    // The counter counts.
    assert!(Connection::open(outside).is_err());
    assert!(OPENED.swap(0, Ordering::Relaxed) > 0);
    // SAFETY: nothing uses SQLite now. It is only set up when it does not run.
    assert_eq!(unsafe { ffi::sqlite3_shutdown() }, ffi::SQLITE_OK);

    #[cfg(target_os = "linux")]
    let trace = trace::Trace::start();
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let owner = storage.claim(worker, store).unwrap();
    let closed = open_files();
    // Holds the store's files open while SQLite is watched, so the list is the same
    // with and without a database.
    let watcher = storage.open_store(worker, store, owner).unwrap();
    let before = open_files();
    #[cfg(target_os = "linux")]
    let (opened, store_paths, store_dir) = {
        use std::collections::BTreeSet;

        // Ignore our descriptor listing and the kernel setting glibc may read
        // before it gives memory back. Compare the other names exactly, including "/.".
        let opened = || {
            trace
                .take()
                .into_iter()
                .filter(|p| p != "/proc/self/fd" && p != "/proc/sys/vm/overcommit_memory")
                .collect::<BTreeSet<_>>()
        };
        let root = dir.0.to_str().unwrap();
        let data = format!("{root}/data");
        let worker_dir = format!("{data}/{worker}");
        let store_dir = format!("{worker_dir}/{store}");
        let store_paths = BTreeSet::from([
            store_dir.clone(),
            format!("{store_dir}/owner"),
            format!("{store_dir}/owner.new"),
            format!("{store_dir}/pages"),
            format!("{store_dir}/log"),
        ]);
        let mut setup = store_paths.clone();
        setup.extend([
            root.to_owned(),
            format!("{root}/."),
            format!("{data}/."),
            data,
            worker_dir,
        ]);
        assert_eq!(opened(), setup);
        (opened, store_paths, store_dir)
    };

    let db = claim_and_open(&storage, worker, store).unwrap();
    assert_eq!(file_layers(), ["iso4"]);
    let run = |sql: &str| db.connection().execute_batch(sql);
    run("CREATE TABLE t (n INTEGER PRIMARY KEY, x); INSERT INTO t VALUES (1, 'one')").unwrap();
    // A temporary table, a sort of 5,000 rows, a plain VACUUM.
    run("PRAGMA temp_store=FILE;").unwrap();
    let temporary = run("CREATE TEMP TABLE big AS
           WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 5000)
           SELECT n, randomblob(1000) AS x FROM c");
    let error = temporary.unwrap_err().to_string();
    assert!(error.contains("unable to open database file"), "{error}");
    run("PRAGMA temp_store=MEMORY").unwrap();
    run("CREATE TEMP TABLE big AS
           WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 5000)
           SELECT n, randomblob(1000) AS x FROM c")
    .unwrap();
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM (SELECT x FROM big ORDER BY x LIMIT -1 OFFSET 1)"
        ),
        4999
    );
    run("DROP TABLE big; VACUUM").unwrap();

    for sql in [
        format!("ATTACH '{quoted}' AS o"),
        "ATTACH 'main' AS o".into(),
        format!("ATTACH 'file:{quoted}' AS o"),
        format!("ATTACH 'file:{quoted}?vfs=unix' AS o"),
        format!("ATTACH 'file:{quoted}?vfs=unix-none' AS o"),
        format!("ATTACH 'file:{quoted}?vfs=unix-excl' AS o"),
        "ATTACH 'file:shared?mode=memory&cache=shared' AS o".into(),
        format!("VACUUM INTO '{quoted}'"),
        format!("VACUUM INTO 'file:{quoted}?vfs=unix'"),
    ] {
        let error = run(&sql).unwrap_err().to_string();
        assert!(error.contains("unable to open database"), "{sql}: {error}");
    }
    // SAFETY: the connection is open.
    let enabled = unsafe { ffi::sqlite3_enable_load_extension(db.connection().handle(), 1) };
    assert_eq!(enabled, ffi::SQLITE_OK);
    let error = run(&format!("SELECT load_extension('{quoted}')"))
        .unwrap_err()
        .to_string();
    // The answer of the file layer itself, not of the system's loader.
    assert_eq!(error, "this file layer loads no extensions");
    assert_eq!(open_files(), before);
    assert_eq!(OPENED.load(Ordering::Relaxed), 0);

    // A journal in a file has no place, and WAL mode is refused.
    for (mode, refusal) in [
        ("DELETE", "unable to open database file"),
        ("PERSIST", "unable to open database file"),
        ("TRUNCATE", "unable to open database file"),
        ("WAL", "there is no WAL mode"),
    ] {
        let write = run(&format!(
            "PRAGMA journal_mode={mode}; INSERT INTO t VALUES (2, 'two')"
        ));
        let error = write.unwrap_err().to_string();
        assert!(error.contains(refusal), "{mode}: {error}");
        run("PRAGMA journal_mode=MEMORY").unwrap();
        assert_eq!(count(&db, "SELECT count(*) FROM t"), 1);
    }

    // The C library finds the time zone, SQLite does not open a file for it.
    #[cfg(target_os = "linux")]
    {
        assert_eq!(opened(), store_paths);
        for change in ["localtime", "utc"] {
            run(&format!("SELECT datetime('2026-07-01 12:00', '{change}')")).unwrap();
        }
        assert_eq!(
            opened(),
            std::collections::BTreeSet::from([ZONE.to_owned()])
        );
    }

    // Without syncs a commit still is a save.
    let last = || storage.open_store(worker, store, owner + 1).unwrap().last();
    let saves = last();
    run("PRAGMA synchronous=OFF; INSERT INTO t VALUES (2, 'two')").unwrap();
    assert_eq!(last(), saves + 1);

    assert_eq!(open_files(), before);
    drop(db);
    drop(watcher);
    // Nobody holds the store now, so what follows is read from the disk.
    assert_eq!(open_files(), closed);
    let db = claim_and_open(&storage, worker, store).unwrap();
    assert_eq!(count(&db, "SELECT count(*) FROM t"), 2);
    assert_eq!(open_files(), before);
    assert_eq!(OPENED.load(Ordering::Relaxed), 0);
    #[cfg(target_os = "linux")]
    {
        // Reopening after the last save replaces the log.
        let mut reopened = store_paths;
        reopened.insert(format!("{store_dir}/log.new"));
        assert_eq!(opened(), reopened);
    }
    assert!(!std::path::Path::new(outside).exists());
}
