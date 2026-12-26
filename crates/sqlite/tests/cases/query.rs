//! One statement with plain values.

use crate::common::{claim_and_open, count, TempDir};
use crate::side::Storage;
use iso4_sqlite::{Counters, Database, Output, QueryError, Refused, ValueRef};
use rusqlite::types::Value;

/// 2026-01-02 03:04:05.678 UTC.
const NOW: i64 = 1_767_323_045_678;

#[derive(Default)]
struct Table {
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
    /// Refuse the row of this number, counted from 0.
    refuse: Option<usize>,
}

impl Output for Table {
    fn columns(&mut self, names: &mut dyn ExactSizeIterator<Item = &str>) -> Result<(), Refused> {
        assert!(self.columns.is_empty(), "columns come once");
        self.columns = names.map(str::to_owned).collect();
        Ok(())
    }

    fn row(
        &mut self,
        values: &mut dyn ExactSizeIterator<Item = ValueRef<'_>>,
    ) -> Result<(), Refused> {
        assert_eq!(values.len(), self.columns.len());
        if self.refuse == Some(self.rows.len()) {
            return Err(Refused);
        }
        self.rows.push(values.map(owned).collect());
        Ok(())
    }
}

fn owned(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(n) => Value::Integer(n),
        ValueRef::Real(n) => Value::Real(n),
        ValueRef::Text(text) => Value::Text(String::from_utf8(text.to_vec()).unwrap()),
        ValueRef::Blob(bytes) => Value::Blob(bytes.to_vec()),
    }
}

fn query(
    db: &Database,
    sql: &str,
    params: &[ValueRef<'_>],
) -> Result<(Table, Counters), QueryError> {
    let mut table = Table::default();
    let counters = db.query(NOW, sql, params, &mut table)?;
    Ok((table, counters))
}

fn code(db: &Database, sql: &str) -> Option<&'static str> {
    match query(db, sql, &[]).map(|(_, counters)| counters) {
        Err(QueryError::Failed { code, .. }) => code,
        other => panic!("{sql}: {other:?}"),
    }
}

fn with_database(name: &str, test: impl FnOnce(&Database)) {
    let dir = TempDir::new(name);
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let db = claim_and_open(&storage, worker, store).unwrap();
    test(&db);
}

#[test]
fn values_go_in_and_come_out_as_they_are() {
    with_database("query-values", |db| {
        let params = [
            ValueRef::Null,
            ValueRef::Integer(i64::MIN),
            ValueRef::Real(-0.5),
            ValueRef::Text("a\0ü".as_bytes()),
            ValueRef::Blob(&[0, 255]),
            ValueRef::Blob(&[]),
        ];
        let (table, counters) =
            query(db, "SELECT ?1 AS a, ?2 AS a, ?3, ?4, ?5, ?6", &params).unwrap();
        assert_eq!(table.columns, ["a", "a", "?3", "?4", "?5", "?6"]);
        assert_eq!(table.rows, [params.map(owned)]);
        let expected = Counters {
            rows_read: 1,
            ..Counters::default()
        };
        assert_eq!(counters, expected);
        let (table, _) = query(db, "SELECT 1 AS none WHERE 0", &[]).unwrap();
        assert_eq!(table.columns, ["none"]);
        assert!(table.rows.is_empty());
    });
}

#[test]
fn counters_are_of_this_statement_only() {
    with_database("query-counters", |db| {
        let counters = |sql: &str| query(db, sql, &[]).unwrap().1;
        counters("CREATE TABLE t (n INTEGER PRIMARY KEY, x)");
        counters("CREATE TABLE log (x)");
        counters("CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO log VALUES (1), (2); END");
        let inserted = counters("INSERT INTO t VALUES (7, 'a'), (9, 'b')");
        assert_eq!((inserted.changes, inserted.rows_written), (2, 6));
        assert_eq!(inserted.last_insert_rowid, 9);

        let read = counters("SELECT * FROM t WHERE x = 'b'");
        assert_eq!((read.changes, read.rows_written), (0, 0));
        assert_eq!(read.last_insert_rowid, 0);
        assert_eq!(read.rows_read, 2);
        assert_eq!(counters("SELECT * FROM t WHERE n = 9").rows_read, 1);

        let updated = counters("UPDATE t SET x = 'c' WHERE n = 9");
        assert_eq!((updated.changes, updated.last_insert_rowid), (1, 0));
        assert_eq!(counters("DELETE FROM t WHERE n = 1000").changes, 0);
        assert_eq!(counters("CREATE TABLE other (x)").changes, 0);
    });
}

/// SQL's own `last_insert_rowid()` lives on from statement to statement.
#[test]
fn sql_sees_the_last_inserted_rowid() {
    with_database("query-rowid-sql", |db| {
        let rowid = |sql: &str| query(db, sql, &[]).unwrap().1.last_insert_rowid;
        rowid("CREATE TABLE parent (n INTEGER PRIMARY KEY)");
        rowid("CREATE TABLE child (parent)");
        assert_eq!(rowid("INSERT INTO parent VALUES (41)"), 41);
        assert_eq!(count(db, "SELECT last_insert_rowid()"), 41);
        let (table, counters) = query(db, "SELECT last_insert_rowid()", &[]).unwrap();
        assert_eq!(table.rows, [[Value::Integer(41)]]);
        assert_eq!(counters.last_insert_rowid, 0);
        assert_eq!(rowid("INSERT INTO child VALUES (last_insert_rowid())"), 1);
        assert_eq!(count(db, "SELECT parent FROM child"), 41);
        assert_eq!(rowid("INSERT INTO parent VALUES (42)"), 42);
        assert_eq!(rowid("UPDATE child SET parent = last_insert_rowid()"), 0);
        assert_eq!(count(db, "SELECT parent FROM child"), 42);
    });
}

#[test]
fn a_rowid_is_only_reported_for_an_insert_of_the_statement_itself() {
    with_database("query-rowid", |db| {
        let rowid = |sql: &str| query(db, sql, &[]).unwrap().1.last_insert_rowid;
        for sql in [
            "CREATE TABLE t (n INTEGER PRIMARY KEY, x UNIQUE)",
            "CREATE TABLE log (x)",
            "CREATE TABLE bare (n INTEGER PRIMARY KEY) WITHOUT ROWID",
            "CREATE VIEW v AS SELECT x FROM t",
            "CREATE TRIGGER inserted AFTER INSERT ON t BEGIN INSERT INTO log VALUES (1), (2); END",
            "CREATE TRIGGER into_v INSTEAD OF INSERT ON v BEGIN INSERT INTO log VALUES (3); END",
        ] {
            assert_eq!(rowid(sql), 0, "{sql}");
        }
        // The last rowid stays 7 through all that inserts nothing.
        for (sql, expected) in [
            ("INSERT INTO t VALUES (7, 'a')", 7),
            ("SELECT * FROM t", 0),
            ("UPDATE t SET n = 8 WHERE n = 7", 0),
            ("UPDATE t SET n = 7 WHERE n = 8", 0),
            ("INSERT OR IGNORE INTO t VALUES (9, 'a')", 0),
            (
                "INSERT INTO t VALUES (9, 'a') ON CONFLICT (x) DO UPDATE SET x = 'a'",
                0,
            ),
            ("INSERT INTO t SELECT 9, 'b' WHERE 0", 0),
            ("INSERT INTO bare VALUES (7)", 0),
            ("INSERT INTO v VALUES ('b')", 0),
            ("CREATE TABLE made AS SELECT 7 AS n", 0),
            ("EXPLAIN INSERT INTO t VALUES (7, 'c')", 0),
            // Inserts, but the last rowid is the same as before.
            ("INSERT OR REPLACE INTO t VALUES (7, 'c')", 7),
            ("REPLACE INTO T VALUES (7, 'd') RETURNING n", 7),
            ("INSERT INTO made (rowid, n) VALUES (7, 1)", 7),
            ("INSERT INTO t VALUES (12, 'e'), (11, 'f')", 11),
            ("DELETE FROM t WHERE n = 11", 0),
            // Zero is a rowid too, also twice in a row.
            ("INSERT INTO t VALUES (0, 'g')", 0),
            ("REPLACE INTO t VALUES (0, 'g')", 0),
        ] {
            assert_eq!(rowid(sql), expected, "{sql}");
        }
        assert_eq!(count(db, "SELECT last_insert_rowid()"), 0);

        rowid("INSERT INTO t VALUES (20, 'h')");
        assert_eq!(
            code(db, "INSERT INTO t VALUES (21, 'h')"),
            Some("SQLITE_CONSTRAINT_UNIQUE")
        );
        assert_eq!(
            code(db, "INSERT INTO missing VALUES (1)"),
            Some("SQLITE_ERROR")
        );
        assert_eq!(rowid("SELECT 1"), 0);
        assert_eq!(rowid("UPDATE t SET x = 'i' WHERE n = 20"), 0);
        assert_eq!(count(db, "SELECT last_insert_rowid()"), 20);
    });
}

/// The rows a trigger inserts are not the statement's, also in its own table.
#[test]
fn an_upsert_whose_trigger_inserts_into_the_table_reports_no_rowid() {
    with_database("query-rowid-upsert", |db| {
        let rowid = |sql: &str| query(db, sql, &[]).unwrap().1.last_insert_rowid;
        rowid("CREATE TABLE t (n INTEGER PRIMARY KEY, x UNIQUE)");
        rowid(
            "CREATE TRIGGER updated AFTER UPDATE ON t BEGIN \
               INSERT INTO t VALUES (old.n + 100, 'copy' || old.n); END",
        );
        assert_eq!(rowid("INSERT INTO t VALUES (7, 'a')"), 7);
        let upsert = "INSERT INTO t VALUES (9, 'a') ON CONFLICT (x) DO UPDATE SET x = 'b'";
        assert_eq!(rowid(upsert), 0);
        assert_eq!(count(db, "SELECT count(*) FROM t WHERE n = 107"), 1);
    });
}

/// SQLite tells no hook of inserts into virtual tables.
#[test]
fn an_insert_into_a_virtual_table_reports_its_rowid() {
    with_database("query-rowid-virtual", |db| {
        let rowid = |sql: &str| query(db, sql, &[]).unwrap().1.last_insert_rowid;
        rowid("CREATE TABLE t (n INTEGER PRIMARY KEY)");
        assert_eq!(rowid("CREATE VIRTUAL TABLE words USING fts5(x)"), 0);
        assert_eq!(rowid("INSERT INTO words (rowid, x) VALUES (3, 'a')"), 3);
        assert_eq!(rowid("INSERT INTO t VALUES (5)"), 5);
        assert_eq!(rowid("INSERT INTO words (rowid, x) VALUES (5, 'b')"), 5);
        assert_eq!(rowid("UPDATE words SET x = 'c' WHERE rowid = 3"), 0);
        assert_eq!(rowid("DELETE FROM words"), 0);
    });
}

#[test]
fn errors_carry_the_name_of_the_code() {
    with_database("query-errors", |db| {
        for sql in [
            "CREATE TABLE t (n INTEGER PRIMARY KEY, x UNIQUE NOT NULL CHECK (x <> 'no'))",
            "CREATE TABLE child (n REFERENCES t (n) DEFERRABLE INITIALLY DEFERRED)",
            "INSERT INTO t VALUES (1, 'a')",
        ] {
            query(db, sql, &[]).unwrap();
        }
        for (sql, expected) in [
            ("SELEC 1", "SQLITE_ERROR"),
            ("SELECT * FROM missing", "SQLITE_ERROR"),
            ("INSERT INTO t VALUES (2, 'a')", "SQLITE_CONSTRAINT_UNIQUE"),
            (
                "INSERT INTO t VALUES (2, NULL)",
                "SQLITE_CONSTRAINT_NOTNULL",
            ),
            ("INSERT INTO t VALUES (2, 'no')", "SQLITE_CONSTRAINT_CHECK"),
            (
                "INSERT INTO t VALUES (1, 'b')",
                "SQLITE_CONSTRAINT_PRIMARYKEY",
            ),
            (
                "INSERT INTO child VALUES (5)",
                "SQLITE_CONSTRAINT_FOREIGNKEY",
            ),
            // Fails only at the commit, which is one of this file's own.
            (
                "INSERT INTO child VALUES (5) RETURNING n",
                "SQLITE_CONSTRAINT_FOREIGNKEY",
            ),
            ("INSERT INTO t VALUES ('x', 'b')", "SQLITE_MISMATCH"),
        ] {
            assert_eq!(code(db, sql), Some(expected), "{sql}");
        }
        assert_eq!(count(db, "SELECT count(*) FROM child"), 0);

        // None of these reaches SQLite as a statement.
        for sql in [
            "",
            " -- nothing",
            "SELECT 1; SELECT 2",
            "SELECT 1\0",
            "SELECT ?1",
        ] {
            assert_eq!(code(db, sql), None, "{sql}");
        }
        let extra = query(db, "SELECT 1", &[ValueRef::Null]);
        assert!(matches!(extra, Err(QueryError::Failed { code: None, .. })));

        let Err(QueryError::Failed { message, .. }) = query(db, "SELECT * FROM missing", &[])
        else {
            panic!("the table does not exist")
        };
        assert_eq!(message, "no such table: missing");
        // A trailing semicolon or comment is no second statement.
        query(db, "SELECT 1; -- done", &[]).unwrap();
        // The connection is still good, with no transaction left open.
        query(db, "INSERT INTO t VALUES (3, 'c')", &[]).unwrap();
        assert!(db.run(|c| Ok(c.is_autocommit())).unwrap());
    });
}

/// Not only invisible here: a second connection reads what is stored.
#[test]
fn a_refused_row_leaves_nothing_behind() {
    let dir = TempDir::new("query-refused");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let db = claim_and_open(&storage, worker, store).unwrap();
    query(&db, "CREATE TABLE t (n)", &[]).unwrap();
    for refuse in [0, 1] {
        let mut table = Table {
            refuse: Some(refuse),
            ..Table::default()
        };
        let sql = "INSERT INTO t VALUES (1), (2) RETURNING n";
        assert_eq!(
            db.query(NOW, sql, &[], &mut table),
            Err(QueryError::Refused)
        );
        assert_eq!(count(&db, "SELECT count(*) FROM t"), 0);
    }
    let (table, counters) = query(&db, "INSERT INTO t VALUES (3) RETURNING n", &[]).unwrap();
    assert_eq!(table.rows, [[Value::Integer(3)]]);
    assert_eq!((counters.changes, counters.last_insert_rowid), (1, 1));
    drop(db);
    let db = claim_and_open(&storage, worker, store).unwrap();
    assert_eq!(count(&db, "SELECT n FROM t"), 3);
}

/// Every way SQL has to ask for the time.
#[test]
fn sql_sees_the_given_time() {
    with_database("query-time", |db| {
        let text = |sql: &str| {
            let (table, _) = query(db, &format!("SELECT CAST({sql} AS TEXT)"), &[]).unwrap();
            match &table.rows[0][0] {
                Value::Text(text) => text.clone(),
                other => panic!("{sql}: {other:?}"),
            }
        };
        for (sql, expected) in [
            ("CURRENT_TIMESTAMP", "2026-01-02 03:04:05"),
            ("CURRENT_DATE", "2026-01-02"),
            ("CURRENT_TIME", "03:04:05"),
            ("date()", "2026-01-02"),
            ("date('now')", "2026-01-02"),
            ("time('now', 'subsec')", "03:04:05.678"),
            ("datetime('now')", "2026-01-02 03:04:05"),
            ("datetime('subsec')", "2026-01-02 03:04:05.678"),
            ("unixepoch()", "1767323045"),
            ("unixepoch('now', 'subsec')", "1767323045.678"),
            ("strftime('%s %f', 'now')", "1767323045 05.678"),
            ("strftime('%Y')", "2026"),
            (
                "timediff('now', '2026-01-02 03:04:05')",
                "+0000-00-00 00:00:00.678",
            ),
            (
                "round((julianday('now') - 2440587.5) * 86400000)",
                "1767323045678.0",
            ),
        ] {
            assert_eq!(text(sql), expected, "{sql}");
        }
        query(db, "CREATE TABLE t (n, at DEFAULT CURRENT_TIMESTAMP)", &[]).unwrap();
        let (table, _) = query(db, "INSERT INTO t (n) VALUES (1) RETURNING at", &[]).unwrap();
        assert_eq!(table.rows, [[Value::Text("2026-01-02 03:04:05".into())]]);
        // The next statement gets its own time.
        let mut later = Table::default();
        db.query(NOW + 1000, "SELECT unixepoch()", &[], &mut later)
            .unwrap();
        assert_eq!(later.rows, [[Value::Integer(NOW / 1000 + 1)]]);
    });
}
