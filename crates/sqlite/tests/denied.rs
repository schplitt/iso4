//! In a process of its own: the memory limits it watches are those of the process.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

use common::{claim_and_open, count, TempDir};
use iso4_sqlite::Database;
use iso4_storage::Storage;
use rusqlite::ffi;

/// The soft and the hard memory limit of the process.
fn limits() -> [i64; 2] {
    // SAFETY: SQLite runs; a negative number only asks.
    unsafe {
        [
            ffi::sqlite3_soft_heap_limit64(-1),
            ffi::sqlite3_hard_heap_limit64(-1),
        ]
    }
}

#[test]
fn sql_reaches_no_setting_of_the_process() {
    let dir = TempDir::new("denied");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let [db, other] = [(); 2].map(|()| {
        let store = storage.create_store(worker).unwrap();
        let db = claim_and_open(&storage, worker, store).unwrap();
        let table = "CREATE TABLE t (x); INSERT INTO t VALUES (1)";
        db.connection().execute_batch(table).unwrap();
        db
    });
    let before = limits();
    let denied = |sql: &str| {
        let error = db.connection().execute_batch(sql).unwrap_err();
        assert!(
            error.to_string().contains("not authorized"),
            "{sql}: {error}"
        );
        assert_eq!(limits(), before, "{sql}");
    };

    for name in [
        "soft_heap_limit",
        "hard_heap_limit",
        "temp_store_directory",
        "data_store_directory",
    ] {
        let capitals = name.to_uppercase();
        for sql in [
            format!("PRAGMA {name}"),
            format!("PRAGMA {name}=1000000"),
            format!("PRAGMA {name}('1000000')"),
            format!("PRAGMA {capitals}=1000000"),
            format!("PRAGMA \"{name}\"=1000000"),
            format!("PRAGMA [{capitals}]=1000000"),
            format!("PRAGMA main.{name}=1000000"),
            format!("PRAGMA temp.`{name}`"),
        ] {
            denied(&sql);
        }
    }

    // The table form runs its PRAGMA only when it is read. It takes no value here.
    for name in ["soft_heap_limit", "hard_heap_limit", "HARD_HEAP_LIMIT"] {
        denied(&format!("SELECT * FROM pragma_{name}"));
        denied(&format!(
            "CREATE VIEW v_{name} AS SELECT * FROM pragma_{name};
             SELECT * FROM v_{name}"
        ));
        denied(&format!(
            "CREATE TRIGGER r_{name} AFTER INSERT ON t BEGIN
               UPDATE t SET x = (SELECT count(*) FROM pragma_{name});
             END;
             INSERT INTO t VALUES (2)"
        ));
        db.connection()
            .execute_batch(&format!("DROP TRIGGER r_{name}; DROP VIEW v_{name}"))
            .unwrap();
    }

    for call in [
        "sqlite_log(1, 'x')",
        "SQLite_Log(1, 'x')",
        "\"sqlite_log\"(1, 'x')",
        "fts3_tokenizer(?1)",
        "fts3_tokenizer(?1, ?2)",
        "FTS3_Tokenizer('simple')",
    ] {
        denied(&format!("SELECT {call}"));
        denied(&format!("SELECT x FROM t WHERE {call} IS NOT NULL"));
    }
    // In a view SQLite refuses it by itself.
    let view = "CREATE VIEW logs AS SELECT sqlite_log(1, 'x') AS x; SELECT x FROM logs";
    let error = db.connection().execute_batch(view).unwrap_err().to_string();
    assert!(error.contains("unsafe use of sqlite_log()"), "{error}");
    works(&db);
    works(&other);
}

#[test]
fn a_statement_compiled_again_is_checked_again() {
    let dir = TempDir::new("denied-again");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let db = claim_and_open(&storage, worker, store).unwrap();
    db.connection().execute_batch("CREATE TABLE t (x)").unwrap();
    let mut insert = db.connection().prepare("INSERT INTO t VALUES (1)").unwrap();
    assert_eq!(insert.execute([]), Ok(1));
    db.connection()
        .execute_batch("CREATE TRIGGER r AFTER INSERT ON t BEGIN SELECT sqlite_log(1, 'x'); END")
        .unwrap();
    let error = insert.execute([]).unwrap_err().to_string();
    assert!(error.contains("not authorized"), "{error}");
    drop(insert);
    db.connection().execute_batch("DROP TRIGGER r").unwrap();
    works(&db);
}

fn works(db: &Database) {
    assert!(db.failure().is_none());
    assert_eq!(count(db, "SELECT count(*) FROM t"), 1);
    // A VACUUM attaches a database inside SQLite.
    db.connection()
        .execute_batch("INSERT INTO t VALUES (2); DELETE FROM t WHERE x = 2; VACUUM")
        .unwrap();
}
