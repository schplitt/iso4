//! SQLite on a storage session.

use std::fs;
use std::sync::{Arc, Mutex};

use crate::common::{claim_and_open, count, exec, TempDir};
use crate::side::{set_hook, Storage};
use iso4_sqlite::Database;
use iso4_storage::faults::{Answer, Op};
use iso4_storage::{Error, Refusal};

#[test]
fn a_store_created_again_under_the_same_name_is_empty() {
    let dir = TempDir::new("same-name");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    // Names live with the caller; storage only knows ids.
    let mut names = std::collections::HashMap::new();
    names.insert("shop", storage.create_store(worker).unwrap());
    let first = names["shop"];
    let db = claim_and_open(&storage, worker, first).unwrap();
    exec(&db, "CREATE TABLE t (x); INSERT INTO t VALUES (1)").unwrap();
    drop(db);
    storage.delete_store(worker, first).unwrap();

    names.insert("shop", storage.create_store(worker).unwrap());
    assert_ne!(names["shop"], first);
    let db = claim_and_open(&storage, worker, names["shop"]).unwrap();
    assert_eq!(count(&db, "SELECT count(*) FROM sqlite_schema"), 0);
}

#[test]
fn one_transaction_is_one_save() {
    let dir = TempDir::new("one-save");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let last = || storage.open_store(worker, store, 1).unwrap().last();
    let db = claim_and_open(&storage, worker, store).unwrap();
    let steps = [
        ("CREATE TABLE t (n INTEGER PRIMARY KEY, data BLOB)", 1),
        (
            "BEGIN; INSERT INTO t VALUES (1, zeroblob(500000)); INSERT INTO t VALUES (2, 'x'); COMMIT",
            1,
        ),
        ("BEGIN; INSERT INTO t VALUES (3, 'y'); ROLLBACK", 0),
        ("SELECT * FROM t", 0),
        ("DELETE FROM t WHERE n = 1", 1),
        ("VACUUM", 1),
    ];
    for (sql, saves) in steps {
        let before = last();
        exec(&db, sql).unwrap();
        assert_eq!(last() - before, saves, "{sql}");
    }
    drop(db);
    let size = storage.open_store(worker, store, 1).unwrap().size();
    assert!(size < 10, "VACUUM left {size} pages");
    let db = claim_and_open(&storage, worker, store).unwrap();
    assert_eq!(count(&db, "SELECT n FROM t"), 2);
}

/// A table whose changes do not fit into SQLite's cache, so a transaction
/// writes pages before it ends.
const SPILLING: &str = "PRAGMA cache_spill=1; PRAGMA cache_size=3;
    CREATE TABLE t (n INTEGER PRIMARY KEY, x, data BLOB);
    WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 30)
    INSERT INTO t SELECT n, 'old', zeroblob(3500) FROM c";

#[test]
fn a_rollback_after_a_spill_is_no_save() {
    let dir = TempDir::new("spill");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let last = || storage.open_store(worker, store, 1).unwrap().last();
    let db = claim_and_open(&storage, worker, store).unwrap();
    exec(&db, SPILLING).unwrap();
    let before = last();
    exec(&db, "BEGIN; UPDATE t SET x = 'new'; ROLLBACK").unwrap();
    assert_eq!(last(), before);
    assert_eq!(count(&db, "SELECT count(*) FROM t WHERE x = 'old'"), 30);
}

/// Without a journal, SQLite could not take back the pages it wrote early.
#[test]
fn a_rollback_holds_when_sql_turns_the_journal_off() {
    let dir = TempDir::new("no-journal");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let db = claim_and_open(&storage, worker, store).unwrap();
    exec(&db, SPILLING).unwrap();
    exec(
        &db,
        "PRAGMA journal_mode=OFF;
             BEGIN; UPDATE t SET x = 'new'; ROLLBACK;
             CREATE TABLE other (x)",
    )
    .unwrap();
    drop(db);
    let db = claim_and_open(&storage, worker, store).unwrap();
    assert_eq!(count(&db, "SELECT count(*) FROM t WHERE x = 'old'"), 30);
}

#[test]
fn a_failed_save_is_reported_by_the_statement_that_commits() {
    for (before, commit) in [
        ("", "INSERT INTO t VALUES (2)"),
        ("BEGIN; INSERT INTO t VALUES (2)", "COMMIT"),
        ("", "VACUUM"),
    ] {
        let dir = TempDir::new("failed-save");
        let storage = Storage::open(&dir.0).unwrap();
        let worker = storage.create_worker().unwrap();
        let store = storage.create_store(worker).unwrap();
        let db = claim_and_open(&storage, worker, store).unwrap();
        exec(&db, "CREATE TABLE t (x); INSERT INTO t VALUES (1)").unwrap();
        exec(&db, before).unwrap();
        set_hook(Some(Box::new(|op| match op {
            Op::Flush(path) if path.ends_with("log") => Answer::Fail,
            _ => Answer::Go,
        })));
        let committed = exec(&db, commit);
        set_hook(None);
        assert!(committed.is_err(), "{commit}");
        assert!(matches!(db.failure(), Some(Error::Io(_))), "{commit}");
    }
}

/// Also when SQL turns SQLite's own syncs off.
#[test]
fn a_save_is_flushed_once_before_the_commit_returns() {
    let dir = TempDir::new("flush");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let db = claim_and_open(&storage, worker, store).unwrap();
    exec(&db, "CREATE TABLE t (x)").unwrap();
    for level in ["FULL", "EXTRA", "OFF"] {
        exec(&db, &format!("PRAGMA synchronous={level}")).unwrap();
        let flushed = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&flushed);
        set_hook(Some(Box::new(move |op| {
            if let Op::Flush(path) = op {
                seen.lock()
                    .unwrap()
                    .push(path.file_name().unwrap().to_owned());
            }
            Answer::Go
        })));
        exec(&db, "INSERT INTO t VALUES (1)").unwrap();
        set_hook(None);
        assert_eq!(*flushed.lock().unwrap(), ["log"], "synchronous={level}");
    }
}

#[test]
fn a_refused_save_ends_the_database_and_names_the_reason() {
    let dir = TempDir::new("refused");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let old = claim_and_open(&storage, worker, store).unwrap();
    exec(&old, "CREATE TABLE t (x); INSERT INTO t VALUES (1)").unwrap();
    assert!(old.failure().is_none());
    let new = claim_and_open(&storage, worker, store).unwrap();

    exec(&old, "INSERT INTO t VALUES (2)").unwrap_err();
    assert!(matches!(
        old.failure(),
        Some(Error::Refused(Refusal::OldOwner {
            given: 1,
            current: 2
        }))
    ));
    for sql in ["SELECT * FROM t", "INSERT INTO t VALUES (3)"] {
        exec(&old, sql).unwrap_err();
    }
    assert_eq!(count(&new, "SELECT count(*) FROM t"), 1);
    exec(&new, "INSERT INTO t VALUES (2)").unwrap();
}

#[test]
fn a_database_of_a_deleted_store_cannot_save() {
    let dir = TempDir::new("deleted");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let db = claim_and_open(&storage, worker, store).unwrap();
    exec(&db, "CREATE TABLE t (x)").unwrap();
    storage.delete_store(worker, store).unwrap();
    exec(&db, "INSERT INTO t VALUES (1)").unwrap_err();
    assert!(matches!(
        db.failure(),
        Some(Error::Refused(Refusal::Deleted))
    ));
    assert!(matches!(
        claim_and_open(&storage, worker, store),
        Err(iso4_sqlite::Error::Storage(Error::Refused(
            Refusal::Deleted
        )))
    ));
}

#[test]
fn another_page_size_is_refused_and_changes_nothing() {
    let dir = TempDir::new("page-size");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let db = claim_and_open(&storage, worker, store).unwrap();
    exec(
        &db,
        "CREATE TABLE t (x); INSERT INTO t VALUES (zeroblob(50000)), (1)",
    )
    .unwrap();
    for (journal, size) in [
        ("MEMORY", 1024),
        ("MEMORY", 8192),
        ("OFF", 1024),
        ("OFF", 8192),
    ] {
        exec(
            &db,
            &format!("PRAGMA journal_mode={journal}; PRAGMA page_size={size}; VACUUM"),
        )
        .unwrap_err();
        // The connection goes on as before.
        assert!(db.failure().is_none());
        assert_eq!(count(&db, "SELECT count(*) FROM t"), 2);
        exec(&db, "INSERT INTO t VALUES (2); DELETE FROM t WHERE x = 2").unwrap();
    }
    drop(db);
    let db = claim_and_open(&storage, worker, store).unwrap();
    assert_eq!(count(&db, "PRAGMA page_size"), 4096);
    assert_eq!(count(&db, "SELECT count(*) FROM t"), 2);
    let ok: String = db
        .run(|c| c.query_row("PRAGMA integrity_check", [], |r| r.get(0)))
        .unwrap();
    assert_eq!(ok, "ok");
}

/// Stored in the database, they would keep it from ever opening again.
#[test]
fn settings_that_need_other_files_are_never_stored() {
    let dir = TempDir::new("settings");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    for sql in [
        "PRAGMA page_size=8192; CREATE TABLE a (x)",
        "PRAGMA journal_mode=WAL; CREATE TABLE a (x)",
        "PRAGMA locking_mode=NORMAL; PRAGMA journal_mode=WAL; CREATE TABLE a (x)",
        "CREATE TABLE b (x); PRAGMA journal_mode=WAL; CREATE TABLE a (x)",
        "PRAGMA journal_mode=DELETE; CREATE TABLE a (x)",
    ] {
        let store = storage.create_store(worker).unwrap();
        let db = claim_and_open(&storage, worker, store).unwrap();
        // Some fail at once, some keep the old setting.
        let _ = exec(&db, sql);
        drop(db);
        let db = claim_and_open(&storage, worker, store).unwrap();
        exec(&db, "CREATE TABLE c (x); INSERT INTO c VALUES (1)")
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

#[test]
fn a_file_of_another_version_is_reported_through_sqlite() {
    let dir = TempDir::new("version");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    drop(claim_and_open(&storage, worker, store).unwrap());
    let pages = dir.0.join(format!("data/{worker}/{store}/pages"));
    let mut bytes = fs::read(&pages).unwrap();
    bytes[0] = 9;
    fs::write(&pages, &bytes).unwrap();
    assert!(matches!(
        claim_and_open(&storage, worker, store),
        Err(iso4_sqlite::Error::Storage(Error::UnknownFormat {
            version: 9,
            ..
        }))
    ));
    assert_eq!(fs::read(&pages).unwrap(), bytes);
}

/// A connection can move to another thread.
#[test]
fn a_database_moves_between_threads() {
    let dir = TempDir::new("threads");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let db: Database = claim_and_open(&storage, worker, store).unwrap();
    std::thread::spawn(move || exec(&db, "CREATE TABLE t (x)").unwrap())
        .join()
        .unwrap();
}

/// The save goes out when the statement is dropped, after its first row was
/// read, and SQLite tells nobody that it failed.
#[test]
fn a_failed_save_of_a_statement_that_is_not_read_to_its_end_is_reported() {
    let dir = TempDir::new("returning");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let db = claim_and_open(&storage, worker, store).unwrap();
    exec(&db, "CREATE TABLE t (x)").unwrap();
    let mut read = false;
    let mut insert = |db: &Database| {
        db.run(|c| {
            let mut statement = c.prepare("INSERT INTO t VALUES (1), (2) RETURNING x")?;
            let first: i64 = statement.query([])?.next()?.unwrap().get(0)?;
            read = true;
            Ok(first)
        })
    };
    assert_eq!(insert(&db).unwrap(), 1);
    set_hook(Some(Box::new(|op| match op {
        Op::Flush(path) if path.ends_with("log") => Answer::Fail,
        _ => Answer::Go,
    })));
    let failed = insert(&db);
    set_hook(None);
    assert!(read);
    let failed = failed.unwrap_err();
    assert_eq!(
        failed.sqlite_error_code(),
        Some(rusqlite::ErrorCode::SystemIoFailure)
    );
    assert!(matches!(db.failure(), Some(Error::Io(_))));
    // Nor does anything later look successful.
    assert!(db.run(|_| Ok(())).is_err());
}
