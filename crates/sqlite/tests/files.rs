//! SQLite itself opens no file. One test in a process of its own: it swaps the
//! call SQLite opens files with, which holds for the whole process.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

use std::ffi::{c_char, c_int};
use std::sync::atomic::{AtomicU32, Ordering};

use common::{claim_and_open, count, TempDir};
use iso4_storage::Storage;
use rusqlite::{ffi, Connection};

static OPENED: AtomicU32 = AtomicU32::new(0);

/// Stands in for open(2) in SQLite's own file layers, and fails.
unsafe extern "C" fn counting_open(_: *const c_char, _: c_int, _: c_int) -> c_int {
    OPENED.fetch_add(1, Ordering::Relaxed);
    -1
}

/// What this process has open, without the directory listing itself.
#[cfg(target_os = "linux")]
fn open_files() -> Vec<String> {
    let mut files: Vec<String> = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|e| std::fs::read_link(e.unwrap().path()).ok())
        .map(|p| p.display().to_string())
        .filter(|p| !p.starts_with("/proc/"))
        .collect();
    files.sort();
    files
}

#[cfg(not(target_os = "linux"))]
fn open_files() -> Vec<String> {
    Vec::new()
}

#[test]
fn sqlite_opens_no_file() {
    let dir = TempDir::new("files");
    let outside = dir.0.join("outside.db");
    let outside = outside.to_str().unwrap();

    // SAFETY: SQLite's own layer is registered; the call has the signature
    // SQLite uses for "open".
    unsafe {
        let unix = ffi::sqlite3_vfs_find(c"unix".as_ptr());
        let set = (*unix).xSetSystemCall.unwrap();
        let open: unsafe extern "C" fn(*const c_char, c_int, c_int) -> c_int = counting_open;
        let open = std::mem::transmute::<*const (), ffi::sqlite3_syscall_ptr>(open as *const ());
        assert_eq!(set(unix, c"open".as_ptr(), open), ffi::SQLITE_OK);
    }
    // The counter counts.
    assert!(Connection::open(outside).is_err());
    assert!(OPENED.swap(0, Ordering::Relaxed) > 0);

    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let owner = storage.claim(worker, store).unwrap();
    // Holds the store's files open for the whole test, so the list is the same
    // with and without a database.
    let watcher = storage.open_store(worker, store, owner).unwrap();
    let before = open_files();

    let db = claim_and_open(&storage, worker, store).unwrap();
    let run = |sql: &str| db.connection.execute_batch(sql);
    run("CREATE TABLE t (n INTEGER PRIMARY KEY, x); INSERT INTO t VALUES (1, 'one')").unwrap();
    // A temporary table, a sort larger than any cache, a plain VACUUM.
    run("PRAGMA temp_store=FILE;").unwrap();
    let temporary = run("CREATE TEMP TABLE big AS
           WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 5000)
           SELECT n, randomblob(1000) AS x FROM c");
    assert!(temporary.is_err());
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
        format!("ATTACH '{outside}' AS o"),
        "ATTACH 'main' AS o".into(),
        format!("ATTACH 'file:{outside}' AS o"),
        format!("ATTACH 'file:{outside}?vfs=unix' AS o"),
        format!("ATTACH 'file:{outside}?vfs=unix-none' AS o"),
        format!("ATTACH 'file:{outside}?vfs=unix-excl' AS o"),
        format!("VACUUM INTO '{outside}'"),
        format!("VACUUM INTO 'file:{outside}?vfs=unix'"),
    ] {
        assert!(run(&sql).is_err(), "{sql}");
    }
    // SAFETY: the connection is open.
    let enabled = unsafe { ffi::sqlite3_enable_load_extension(db.connection.handle(), 1) };
    assert_eq!(enabled, ffi::SQLITE_OK);
    let error = run(&format!("SELECT load_extension('{outside}')"))
        .unwrap_err()
        .to_string();
    // The answer of the file layer itself, not of the system's loader.
    assert_eq!(error, "this file layer loads no extensions");
    assert_eq!(open_files(), before);
    assert_eq!(OPENED.load(Ordering::Relaxed), 0);

    // Both would need a file next to the database.
    for mode in ["DELETE", "WAL"] {
        let write = run(&format!(
            "PRAGMA journal_mode={mode}; INSERT INTO t VALUES (2, 'two')"
        ));
        println!("journal_mode={mode}: {write:?}");
        assert!(write.is_err());
        let _ = run("PRAGMA journal_mode=MEMORY");
        assert_eq!(count(&db, "SELECT count(*) FROM t"), 1);
    }

    // Without syncs a commit still is a save.
    let last = || storage.open_store(worker, store, owner + 1).unwrap().last();
    let saves = last();
    run("PRAGMA synchronous=OFF; INSERT INTO t VALUES (2, 'two')").unwrap();
    assert_eq!(last(), saves + 1);

    assert_eq!(open_files(), before);
    drop(db);
    let db = claim_and_open(&storage, worker, store).unwrap();
    assert_eq!(count(&db, "SELECT count(*) FROM t"), 2);
    assert_eq!(open_files(), before);
    assert_eq!(OPENED.load(Ordering::Relaxed), 0);
    assert!(!std::path::Path::new(outside).exists());
    drop(watcher);
}
