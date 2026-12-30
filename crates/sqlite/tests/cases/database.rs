use side::{set_hook, Storage};

use std::fs;
use std::sync::{Arc, Mutex};

use common::{claim_and_open, count, TempDir};
use iso4_sqlite::Database;
use iso4_storage::faults::{Answer, Op};
use iso4_storage::{Error, Refusal};
use rusqlite::types::Value;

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
    db.connection()
        .execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (1)")
        .unwrap();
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
        db.connection().execute_batch(sql).unwrap();
        assert_eq!(last() - before, saves, "{sql}");
    }
    drop(db);
    let size = storage.open_store(worker, store, 1).unwrap().size();
    assert!(size < 10, "VACUUM left {size} pages");
    let db = claim_and_open(&storage, worker, store).unwrap();
    let rows = "SELECT group_concat(n || data) FROM t";
    assert_eq!(text(&db, rows), "2x");
}

/// A table whose changes do not fit into SQLite's cache, so a transaction
/// writes pages before it ends.
const SPILLING: &str = "PRAGMA cache_spill=1; PRAGMA cache_size=3;
    CREATE TABLE t (n INTEGER PRIMARY KEY, x, data BLOB);
    WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 30)
    INSERT INTO t SELECT n, 'old', zeroblob(3500) FROM c";

type Row = (i64, String, Vec<u8>);

/// The rows of [`SPILLING`], after SQLite's own check of the database.
fn rows(db: &Database) -> Vec<Row> {
    assert_eq!(text(db, "PRAGMA integrity_check"), "ok");
    let sql = "SELECT n, x, data FROM t ORDER BY n";
    let mut rows = db.connection().prepare(sql).unwrap();
    let rows = rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)));
    rows.unwrap().map(Result::unwrap).collect()
}

/// What the first `count` of them are.
fn old(count: i64) -> Vec<Row> {
    (1..=count)
        .map(|n| (n, "old".to_owned(), vec![0; 3500]))
        .collect()
}

/// How often SQLite wrote pages before a transaction ended.
fn spills(db: &Database) -> i32 {
    let (mut now, mut most) = (0, 0);
    // SAFETY: the connection is open, and both numbers outlive the call.
    let result = unsafe {
        rusqlite::ffi::sqlite3_db_status(
            db.connection().handle(),
            rusqlite::ffi::SQLITE_DBSTATUS_CACHE_SPILL,
            &mut now,
            &mut most,
            0,
        )
    };
    assert_eq!(result, rusqlite::ffi::SQLITE_OK);
    now
}

#[test]
fn a_rollback_after_a_spill_is_no_save() {
    let dir = TempDir::new("spill");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let last = || storage.open_store(worker, store, 1).unwrap().last();
    let db = claim_and_open(&storage, worker, store).unwrap();
    db.connection().execute_batch(SPILLING).unwrap();
    let before = last();
    let spilled = spills(&db);
    db.connection()
        .execute_batch("BEGIN; UPDATE t SET x = 'new'")
        .unwrap();
    assert!(spills(&db) > spilled);
    db.connection().execute_batch("ROLLBACK").unwrap();
    assert_eq!(last(), before);
    assert!(rows(&db) == old(30));
}

/// Turning `cache_spill` on has a price: a rollback writes the old pages back, and they
/// wait for the next commit. If that is an empty write transaction, it still is a save,
/// with the contents the database already has.
#[test]
fn after_a_rolled_back_spill_an_empty_transaction_saves_the_same_rows_once() {
    for locking in ["EXCLUSIVE", "NORMAL"] {
        let dir = TempDir::new("spill-empty");
        let storage = Storage::open(&dir.0).unwrap();
        let worker = storage.create_worker().unwrap();
        let store = storage.create_store(worker).unwrap();
        let session = || storage.open_store(worker, store, 1).unwrap();
        let db = claim_and_open(&storage, worker, store).unwrap();
        db.connection().execute_batch(SPILLING).unwrap();
        db.connection()
            .execute_batch(&format!("PRAGMA locking_mode={locking}"))
            .unwrap();
        let second = Database::open(session()).unwrap();
        assert!(rows(&second) == old(30));
        let (before, size) = (session().last(), session().size());

        let spilled = spills(&db);
        db.connection()
            .execute_batch("BEGIN; UPDATE t SET x = 'new'")
            .unwrap();
        assert!(spills(&db) > spilled);
        db.connection().execute_batch("ROLLBACK").unwrap();
        assert_eq!(session().last(), before, "{locking}");
        let empty = "BEGIN IMMEDIATE; COMMIT";
        db.connection().execute_batch(empty).unwrap();
        assert_eq!(session().last(), before + 1, "{locking}");
        assert_eq!(session().size(), size, "{locking}");
        assert!(rows(&db) == old(30), "{locking}");
        // The old pages went with that save.
        db.connection().execute_batch(empty).unwrap();
        assert_eq!(session().last(), before + 1, "{locking}");

        // Another connection is behind now, as after any save.
        second
            .connection()
            .execute_batch("INSERT INTO t VALUES (31, 'old', zeroblob(3500))")
            .unwrap_err();
        assert!(
            matches!(
                second.failure(),
                Some(Error::Refused(Refusal::WrongLast { .. }))
            ),
            "{:?}",
            second.failure()
        );
        drop(second);
        let second = Database::open(session()).unwrap();
        assert!(rows(&second) == old(30), "{locking}");
        second
            .connection()
            .execute_batch("DELETE FROM t WHERE n = 30")
            .unwrap();
        assert!(rows(&second) == old(29), "{locking}");
    }
}

#[test]
fn after_a_rolled_back_spill_an_empty_store_gets_its_first_page() {
    let dir = TempDir::new("spill-new");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let state = || {
        let session = storage.open_store(worker, store, 1).unwrap();
        (session.last(), session.size())
    };
    let db = claim_and_open(&storage, worker, store).unwrap();
    let spilling = SPILLING.replacen("CREATE", "BEGIN; CREATE", 1);
    db.connection().execute_batch(&spilling).unwrap();
    assert!(spills(&db) > 0);
    db.connection().execute_batch("ROLLBACK").unwrap();
    assert_eq!(state(), (0, 0));
    db.connection()
        .execute_batch("BEGIN IMMEDIATE; COMMIT")
        .unwrap();
    assert_eq!(state(), (1, 1));
    drop(db);
    let db = claim_and_open(&storage, worker, store).unwrap();
    assert_eq!(text(&db, "PRAGMA integrity_check"), "ok");
    assert_eq!(count(&db, "SELECT count(*) FROM sqlite_schema"), 0);
    db.connection().execute_batch(SPILLING).unwrap();
    assert!(rows(&db) == old(30));
}

/// Without a journal, SQLite could not take back the pages it wrote early.
#[test]
fn a_rollback_holds_after_sql_tried_to_turn_the_journal_off() {
    let dir = TempDir::new("no-journal");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let db = claim_and_open(&storage, worker, store).unwrap();
    db.connection().execute_batch(SPILLING).unwrap();
    db.connection()
        .execute_batch("PRAGMA journal_mode=OFF")
        .unwrap();
    assert_eq!(text(&db, "PRAGMA journal_mode"), "memory", "refused");
    let spilled = spills(&db);
    db.connection()
        .execute_batch("BEGIN; UPDATE t SET x = 'new'")
        .unwrap();
    assert!(spills(&db) > spilled);
    db.connection()
        .execute_batch("ROLLBACK; CREATE TABLE other (x)")
        .unwrap();
    drop(db);
    let db = claim_and_open(&storage, worker, store).unwrap();
    assert!(rows(&db) == old(30));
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
        db.connection()
            .execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (1)")
            .unwrap();
        db.connection().execute_batch(before).unwrap();
        set_hook(Some(Box::new(|op| match op {
            Op::Flush(path) if path.ends_with("log") => Answer::Fail,
            _ => Answer::Go,
        })));
        let committed = db.connection().execute_batch(commit);
        set_hook(None);
        assert_eq!(
            committed.unwrap_err().sqlite_error_code(),
            Some(rusqlite::ErrorCode::SystemIoFailure),
            "{commit}"
        );
        assert!(
            matches!(db.failure(), Some(Error::Io(e)) if e.to_string() == "injected fault"),
            "{commit}"
        );
    }
}

/// The one empty write transaction that saves nothing: the old pages wait on.
#[test]
fn after_a_rolled_back_spill_an_empty_transaction_with_persist_saves_nothing() {
    let dir = TempDir::new("spill-persist");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let last = || storage.open_store(worker, store, 1).unwrap().last();
    let db = claim_and_open(&storage, worker, store).unwrap();
    let run = |sql: &str| db.connection().execute_batch(sql).unwrap();
    run(SPILLING);
    let (before, spilled) = (last(), spills(&db));
    run("BEGIN; UPDATE t SET x = 'new'");
    assert!(spills(&db) > spilled);
    run("ROLLBACK");

    let mode = |to: &str| -> String {
        let sql = format!("PRAGMA journal_mode={to}");
        db.connection().query_row(&sql, [], |r| r.get(0)).unwrap()
    };
    assert_eq!(mode("PERSIST"), "persist");
    run("BEGIN IMMEDIATE; COMMIT");
    assert_eq!(last(), before);
    assert!(rows(&db) == old(30));

    assert_eq!(mode("MEMORY"), "memory");
    run("BEGIN IMMEDIATE; COMMIT");
    assert_eq!(last(), before + 1);
    assert!(rows(&db) == old(30));
}

/// SQLite commits when the statement is reset, and a reset by `rusqlite` reports no
/// error.
#[test]
fn a_failed_save_of_an_unfinished_returning_shows_in_the_database() {
    for to_the_end in [false, true] {
        let dir = TempDir::new("returning");
        let storage = Storage::open(&dir.0).unwrap();
        let worker = storage.create_worker().unwrap();
        let store = storage.create_store(worker).unwrap();
        let db = claim_and_open(&storage, worker, store).unwrap();
        db.connection()
            .execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (1)")
            .unwrap();
        let mut insert = db
            .connection()
            .prepare("INSERT INTO t VALUES (2) RETURNING x")
            .unwrap();
        let mut rows = insert.query([]).unwrap();
        let row = rows.next().unwrap().unwrap();
        assert_eq!(row.get::<_, i64>(0).unwrap(), 2);
        assert!(db.failure().is_none());
        set_hook(Some(Box::new(|op| match op {
            Op::Flush(path) if path.ends_with("log") => Answer::Fail,
            _ => Answer::Go,
        })));
        if to_the_end {
            let error = rows.next().unwrap_err();
            let io = Some(rusqlite::ErrorCode::SystemIoFailure);
            assert_eq!(error.sqlite_error_code(), io, "{error}");
        }
        drop(rows);
        drop(insert);
        set_hook(None);
        assert!(
            matches!(db.failure(), Some(Error::Io(e)) if e.to_string() == "injected fault"),
            "{:?}",
            db.failure()
        );
    }
}

/// Also when SQL turns SQLite's own syncs off.
#[test]
fn a_small_save_flushes_the_log_once_before_the_commit_returns() {
    let dir = TempDir::new("flush");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let db = claim_and_open(&storage, worker, store).unwrap();
    db.connection().execute_batch("CREATE TABLE t (x)").unwrap();
    for level in ["FULL", "EXTRA", "OFF"] {
        db.connection()
            .execute_batch(&format!("PRAGMA synchronous={level}"))
            .unwrap();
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
        db.connection()
            .execute_batch("INSERT INTO t VALUES (1)")
            .unwrap();
        set_hook(None);
        assert_eq!(
            std::mem::take(&mut *flushed.lock().unwrap()),
            ["log"],
            "synchronous={level}"
        );
    }
}

#[test]
fn a_refused_save_ends_the_database_and_names_the_reason() {
    let dir = TempDir::new("refused");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let old = claim_and_open(&storage, worker, store).unwrap();
    old.connection()
        .execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (1)")
        .unwrap();
    assert!(old.failure().is_none());
    let mut new = claim_and_open(&storage, worker, store).unwrap();

    for (now, sql) in [
        (2, "INSERT INTO t VALUES (2)"),
        (3, "SELECT * FROM t"),
        (4, "INSERT INTO t VALUES (3)"),
    ] {
        if now > 2 {
            new = claim_and_open(&storage, worker, store).unwrap();
        }
        let error = old.connection().execute_batch(sql).unwrap_err();
        let io = Some(rusqlite::ErrorCode::SystemIoFailure);
        assert_eq!(error.sqlite_error_code(), io, "{sql}: {error}");
        // The first reason stays, though storage would name another one by now.
        let asked = storage.open_store(worker, store, 1).unwrap_err();
        assert!(
            matches!(asked, Error::Refused(Refusal::OldOwner { given: 1, current }) if current == now),
            "{asked:?}"
        );
        assert!(
            matches!(
                old.failure(),
                Some(Error::Refused(Refusal::OldOwner {
                    given: 1,
                    current: 2
                }))
            ),
            "{sql}: {:?}",
            old.failure()
        );
        assert_eq!(count(&new, "SELECT count(*) FROM t"), 1);
    }
    new.connection()
        .execute_batch("INSERT INTO t VALUES (2)")
        .unwrap();
}

#[test]
fn a_database_of_a_deleted_store_cannot_save() {
    let dir = TempDir::new("deleted");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let db = claim_and_open(&storage, worker, store).unwrap();
    db.connection().execute_batch("CREATE TABLE t (x)").unwrap();
    storage.delete_store(worker, store).unwrap();
    db.connection()
        .execute_batch("INSERT INTO t VALUES (1)")
        .unwrap_err();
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
    db.connection()
        .execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (zeroblob(50000)), (1)")
        .unwrap();
    let unchanged = |db: &Database| {
        let mut rows = db
            .connection()
            .prepare("SELECT x FROM t ORDER BY rowid")
            .unwrap();
        let rows = rows.query_map([], |r| r.get(0)).unwrap();
        let rows: Vec<Value> = rows.map(Result::unwrap).collect();
        rows == [Value::Blob(vec![0; 50_000]), Value::Integer(1)]
    };
    for (journal, size) in [
        ("MEMORY", 1024),
        ("MEMORY", 8192),
        ("OFF", 1024),
        ("OFF", 8192),
    ] {
        // Turning it off is refused without an error.
        assert_eq!(
            text(&db, &format!("PRAGMA journal_mode={journal}")),
            "memory"
        );
        let error = db
            .connection()
            .execute_batch(&format!("PRAGMA page_size={size}"))
            .unwrap_err();
        assert!(error.to_string().contains("always 4096"), "{error}");
        // The connection goes on as before.
        db.connection().execute_batch("VACUUM").unwrap();
        assert!(db.failure().is_none());
        assert!(unchanged(&db));
        db.connection()
            .execute_batch("INSERT INTO t VALUES (2); DELETE FROM t WHERE x = 2")
            .unwrap();
    }
    let error = db
        .connection()
        .execute_batch("PRAGMA main.Page_Size(512)")
        .unwrap_err();
    assert!(error.to_string().contains("always 4096"), "{error}");
    // What has to be taken for 4096: worked out by hand from how SQLite reads a number
    // here (`sqlite3GetInt32`).
    for (value, same) in [
        ("4096", true),
        ("04096", true),
        ("+4096", true),
        ("'4096'", true),
        ("4096.5", true),
        ("'4096abc'", true),
        ("0x1000", true),
        ("'0X001000'", true),
        ("'0x1000g'", true),
        ("40960", false),
        ("8192", false),
        ("0x10000", false),
        ("0x1000a", false),
        ("0x2000", false),
        ("-4096", false),
        ("'x4096'", false),
        ("'+0x1000'", false),
    ] {
        let set = db
            .connection()
            .execute_batch(&format!("PRAGMA page_size={value}"));
        match set {
            Ok(()) => assert!(same, "{value}"),
            Err(e) => assert!(
                !same && e.to_string().contains("always 4096"),
                "{value}: {e}"
            ),
        }
    }
    // SQLite takes a size for a database in memory without asking the file layer, and
    // VACUUM then tries it for the main one.
    db.connection()
        .execute_batch("ATTACH ':memory:' AS memory")
        .unwrap();
    for (other, size) in [
        ("temp", 1024),
        ("temp", 8192),
        ("memory", 1024),
        ("memory", 8192),
    ] {
        db.connection()
            .execute_batch(&format!("PRAGMA {other}.page_size={size}"))
            .unwrap();
        let error = db.connection().execute_batch("VACUUM").unwrap_err();
        let io = Some(rusqlite::ErrorCode::SystemIoFailure);
        assert_eq!(error.sqlite_error_code(), io, "{other} {size}: {error}");
        assert!(db.failure().is_none());
        db.connection()
            .execute_batch("INSERT INTO t VALUES (2); DELETE FROM t WHERE x = 2")
            .unwrap();
        db.connection()
            .execute_batch("PRAGMA page_size=4096; VACUUM")
            .unwrap();
    }
    drop(db);
    let db = claim_and_open(&storage, worker, store).unwrap();
    assert_eq!(count(&db, "PRAGMA page_size"), 4096);
    assert!(unchanged(&db));
    assert_eq!(text(&db, "PRAGMA integrity_check"), "ok");
}

fn text(db: &Database, sql: &str) -> String {
    db.connection().query_row(sql, [], |r| r.get(0)).unwrap()
}

/// The change is refused before it can be run at all.
#[test]
fn a_change_to_wal_mode_does_not_turn_the_journal_off() {
    let dir = TempDir::new("half-wal");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let db = claim_and_open(&storage, worker, store).unwrap();
    db.connection().execute_batch(SPILLING).unwrap();
    let error = db
        .connection()
        .prepare("PRAGMA journal_mode=WAL")
        .unwrap_err();
    assert!(error.to_string().contains("no WAL mode"), "{error}");
    assert_eq!(text(&db, "PRAGMA journal_mode"), "memory");
    let spilled = spills(&db);
    db.connection()
        .execute_batch("BEGIN; UPDATE t SET x = 'new'")
        .unwrap();
    assert!(spills(&db) > spilled);
    db.connection()
        .execute_batch("ROLLBACK; CREATE TABLE a (x)")
        .unwrap();
    drop(db);
    let db = claim_and_open(&storage, worker, store).unwrap();
    assert_eq!(count(&db, "SELECT count(*) FROM t"), 30);
    assert_eq!(count(&db, "SELECT count(*) FROM t WHERE x = 'old'"), 30);

    for change in [
        "journal_mode=w",
        "main.Journal_Mode='Wa'",
        "journal_mode(wal)",
    ] {
        let error = db
            .connection()
            .execute_batch(&format!("PRAGMA {change}"))
            .unwrap_err();
        assert!(error.to_string().contains("no WAL mode"), "{error}");
    }
    assert_eq!(text(&db, "PRAGMA journal_mode"), "memory");
}

#[test]
fn settings_that_need_other_files_leave_a_usable_database() {
    let dir = TempDir::new("settings");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let (size, wal) = ("the page size is always 4096", "there is no WAL mode");
    for (sql, refusal) in [
        ("PRAGMA page_size=8192; CREATE TABLE a (x)", size),
        ("PRAGMA journal_mode=WAL; CREATE TABLE a (x)", wal),
        (
            "PRAGMA locking_mode=NORMAL; PRAGMA journal_mode=WAL; CREATE TABLE a (x)",
            wal,
        ),
        (
            "CREATE TABLE b (x); PRAGMA journal_mode=WAL; CREATE TABLE a (x)",
            wal,
        ),
        (
            "PRAGMA journal_mode=DELETE; CREATE TABLE a (x)",
            "unable to open database file",
        ),
    ] {
        let store = storage.create_store(worker).unwrap();
        let db = claim_and_open(&storage, worker, store).unwrap();
        let error = db.connection().execute_batch(sql).unwrap_err().to_string();
        assert!(error.contains(refusal), "{sql}: {error}");
        drop(db);
        let db = claim_and_open(&storage, worker, store).unwrap();
        db.connection()
            .execute_batch("CREATE TABLE c (x); INSERT INTO c VALUES (1)")
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        drop(db);
        let db = claim_and_open(&storage, worker, store).unwrap();
        assert_eq!(count(&db, "SELECT x FROM c"), 1, "{sql}");
        assert_eq!(count(&db, "PRAGMA page_size"), 4096, "{sql}");
        assert_eq!(text(&db, "PRAGMA journal_mode"), "memory", "{sql}");
    }
}

#[test]
fn claiming_reports_a_file_of_another_version() {
    let dir = TempDir::new("version");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    drop(claim_and_open(&storage, worker, store).unwrap());
    let pages = dir.0.join(format!("data/{worker}/{store}/pages"));
    let mut bytes = fs::read(&pages).unwrap();
    bytes[0] = 9;
    fs::write(&pages, &bytes).unwrap();
    let error = storage.claim(worker, store).unwrap_err();
    assert!(matches!(&error, Error::UnknownFormat { version: 9, .. }));
    assert_eq!(
        iso4_sqlite::Error::Storage(error).to_string(),
        format!("{}: unknown format version 9", pages.display())
    );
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
    std::thread::spawn(move || db.connection().execute_batch("CREATE TABLE t (x)").unwrap())
        .join()
        .unwrap();
}

/// The save goes out when the statement is dropped, after its first row was
/// read, and SQLite tells nobody that it failed.
#[test]
fn a_failed_save_of_a_statement_that_is_not_read_to_its_end_is_reported() {
    let dir = TempDir::new("run-returning");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let db = claim_and_open(&storage, worker, store).unwrap();
    db.run(|c| c.execute_batch("CREATE TABLE t (x)")).unwrap();
    let read = std::cell::Cell::new(false);
    let insert = |db: &Database| {
        db.run(|c| {
            let mut statement = c.prepare("INSERT INTO t VALUES (1), (2) RETURNING x")?;
            let first: i64 = statement.query([])?.next()?.unwrap().get(0)?;
            read.set(true);
            Ok(first)
        })
    };
    assert_eq!(insert(&db).unwrap(), 1);
    read.set(false);
    set_hook(Some(Box::new(|op| match op {
        Op::Flush(path) if path.ends_with("log") => Answer::Fail,
        _ => Answer::Go,
    })));
    let failed = insert(&db);
    set_hook(None);
    assert!(read.get());
    let failed = failed.unwrap_err();
    assert_eq!(
        failed.sqlite_error_code(),
        Some(rusqlite::ErrorCode::SystemIoFailure)
    );
    assert!(matches!(db.failure(), Some(Error::Io(_))));
    // Nor does anything later look successful.
    assert!(db.run(|_| Ok(())).is_err());
}
