//! Statements with plain values, one or several.

use std::cell::Cell;

use crate::common::{claim_and_open, count, exec, TempDir};
use crate::side::Storage;
use iso4_sqlite::{
    BatchError, Counters, Database, Output, QueryError, Refused, Run, Statement, ValueRef, MAX_SQL,
};
use rusqlite::types::Value;

/// 2026-01-02 03:04:05.678 UTC.
const NOW: i64 = 1_767_323_045_678;

#[derive(Debug, Default)]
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

/// All these belong to one run.
fn query(
    db: &Database,
    sql: &str,
    params: &[ValueRef<'_>],
) -> Result<(Table, Counters), QueryError> {
    let last = db.run(|c| Ok(c.last_insert_rowid())).unwrap();
    query_of(db, &Cell::new(last), sql, params)
}

/// The run has inserted the row `last_rowid`.
fn query_of(
    db: &Database,
    last_rowid: &Cell<i64>,
    sql: &str,
    params: &[ValueRef<'_>],
) -> Result<(Table, Counters), QueryError> {
    let mut table = Table::default();
    let counters = db.query(&run(NOW, last_rowid), sql, params, &mut table)?;
    Ok((table, counters))
}

fn run(now_ms: i64, last_rowid: &Cell<i64>) -> Run<'_> {
    Run {
        now_ms,
        stop: &|| false,
        last_rowid,
    }
}

fn code(db: &Database, sql: &str) -> Option<&'static str> {
    match query(db, sql, &[]).map(|(_, counters)| counters) {
        Err(QueryError::Failed { code, .. }) => code,
        other => panic!("{sql}: {other:?}"),
    }
}

fn with_database(name: &str, test: impl FnOnce(&Database)) {
    let dir = TempDir::with_real_sizes(name);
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

/// All runs of a program share one connection, and see their own rows only.
#[test]
fn sql_sees_the_last_rowid_of_its_own_run() {
    with_database("query-rowid-runs", |db| {
        let runs = [Cell::new(0), Cell::new(0)];
        let of = |run: usize, sql: &str| query_of(db, &runs[run], sql, &[]).unwrap();
        let last = |run: usize| match of(run, "SELECT last_insert_rowid()").0.rows[0][0] {
            Value::Integer(n) => n,
            ref other => panic!("{other:?}"),
        };
        of(0, "CREATE TABLE t (n INTEGER PRIMARY KEY, x UNIQUE)");
        of(0, "CREATE TABLE log (n, last)");
        of(
            0,
            "CREATE TRIGGER g AFTER INSERT ON t WHEN new.n < 10
             BEGIN INSERT INTO log VALUES (new.n, last_insert_rowid()); END",
        );
        of(0, "INSERT INTO t VALUES (7, 'a')");
        assert_eq!((last(0), last(1)), (7, 0));
        assert_eq!(
            of(1, "INSERT INTO t VALUES (20, 'b')").1.last_insert_rowid,
            20
        );
        assert_eq!((last(0), last(1)), (7, 20));
        // A trigger sees the row that fired it, as SQLite has it.
        assert_eq!(count(db, "SELECT last FROM log WHERE n = 7"), 7);
        // The same number as in the other run is an insert like any other.
        assert_eq!(
            of(0, "REPLACE INTO t VALUES (20, 'c')").1.last_insert_rowid,
            20
        );
        // Nothing of a statement that fails is there, its last row neither.
        let fails = "INSERT INTO t VALUES (30, 'd'), (31, 'c')";
        assert!(query_of(db, &runs[1], fails, &[]).is_err());
        assert_eq!((last(0), last(1)), (20, 20));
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
    let dir = TempDir::with_real_sizes("query-refused");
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
            db.query(&run(NOW, &Cell::new(0)), sql, &[], &mut table),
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
        let last_rowid = Cell::new(0);
        let of = run(NOW + 1000, &last_rowid);
        db.query(&of, "SELECT unixepoch()", &[], &mut later)
            .unwrap();
        assert_eq!(later.rows, [[Value::Integer(NOW / 1000 + 1)]]);
    });
}

fn blocked(db: &Database, sql: &str) -> String {
    match query(db, sql, &[]).map(|(_, counters)| counters) {
        Err(QueryError::Blocked(why)) => why,
        other => panic!("{sql}: {other:?}"),
    }
}

/// What a batch returns, all rows in one list.
fn batch(
    db: &Database,
    statements: &[(&str, &[ValueRef<'_>])],
) -> Result<(Vec<Vec<Value>>, Vec<Counters>), BatchError> {
    let last = db.run(|c| Ok(c.last_insert_rowid())).unwrap();
    batch_of(db, &Cell::new(last), statements, None)
}

fn batch_of(
    db: &Database,
    last_rowid: &Cell<i64>,
    statements: &[(&str, &[ValueRef<'_>])],
    refuse: Option<usize>,
) -> Result<(Vec<Vec<Value>>, Vec<Counters>), BatchError> {
    let statements: Vec<_> = statements
        .iter()
        .map(|&(sql, params)| Statement { sql, params })
        .collect();
    let mut rows = Rows {
        rows: Vec::new(),
        tables: 0,
        refuse,
    };
    let counters = db.batch_unsaved(&run(NOW, last_rowid), &statements, &mut rows)?;
    assert_eq!(rows.tables, statements.len());
    db.save().unwrap();
    Ok((rows.rows, counters))
}

struct Rows {
    rows: Vec<Vec<Value>>,
    /// How often columns came.
    tables: usize,
    /// Refuse the row of this number, counted from 0.
    refuse: Option<usize>,
}

impl Output for Rows {
    fn columns(&mut self, _: &mut dyn ExactSizeIterator<Item = &str>) -> Result<(), Refused> {
        self.tables += 1;
        Ok(())
    }

    fn row(
        &mut self,
        values: &mut dyn ExactSizeIterator<Item = ValueRef<'_>>,
    ) -> Result<(), Refused> {
        if self.refuse == Some(self.rows.len()) {
            return Err(Refused);
        }
        self.rows.push(values.map(owned).collect());
        Ok(())
    }
}

fn script(db: &Database, sql: &str) -> Result<(), QueryError> {
    let last = db.run(|c| Ok(c.last_insert_rowid())).unwrap();
    db.exec_unsaved(&run(NOW, &Cell::new(last)), sql)?;
    db.save().unwrap();
    Ok(())
}

#[test]
fn a_batch_is_saved_together_or_not_at_all() {
    with_database("batch", |db| {
        script(
            db,
            "CREATE TABLE t (n UNIQUE, x);
             CREATE TRIGGER g BEFORE INSERT ON t WHEN new.n = 99
             BEGIN SELECT RAISE(ROLLBACK, 'taken back'); END;
             INSERT INTO t VALUES (0, 'a')",
        )
        .unwrap();
        let state = || {
            (
                count(db, "SELECT count(*) FROM t"),
                count(db, "SELECT count(*) FROM sqlite_schema"),
            )
        };
        let one = [ValueRef::Integer(1)];
        let good: [(&str, &[ValueRef<'_>]); 3] = [
            ("INSERT INTO t VALUES (?, 'b')", &one),
            ("CREATE TABLE other (x)", &[]),
            ("INSERT INTO other SELECT x FROM t RETURNING x", &[]),
        ];
        for (bad, code) in [
            ("SELEC 1", Some("SQLITE_ERROR")),
            ("INSERT INTO missing VALUES (1)", Some("SQLITE_ERROR")),
            (
                "INSERT INTO t VALUES (7, 'c'), (0, 'c')",
                Some("SQLITE_CONSTRAINT_UNIQUE"),
            ),
            // These two keep the first row, and end the transaction.
            (
                "INSERT OR FAIL INTO t VALUES (7, 'c'), (0, 'c')",
                Some("SQLITE_CONSTRAINT_UNIQUE"),
            ),
            (
                "INSERT OR ROLLBACK INTO t VALUES (7, 'c'), (0, 'c')",
                Some("SQLITE_CONSTRAINT_UNIQUE"),
            ),
            (
                "INSERT INTO t VALUES (99, 'c')",
                Some("SQLITE_CONSTRAINT_TRIGGER"),
            ),
            ("SELECT ?", None),
            ("SELECT 1; SELECT 2", None),
            ("", None),
            ("SELECT '\0'", None),
            ("VACUUM", Some("SQLITE_ERROR")),
        ] {
            for at in 0..=good.len() {
                let before = state();
                let mut statements = good.to_vec();
                statements.insert(at, (bad, &[]));
                let failed = batch(db, &statements).unwrap_err();
                assert_eq!(failed.statement, Some(at), "{bad}: {failed:?}");
                assert!(
                    matches!(&failed.error, QueryError::Failed { code: got, .. } if *got == code),
                    "{bad} at {at}: {failed:?}"
                );
                assert!(!db.is_unsaved() && !db.is_stuck());
                assert_eq!(state(), before, "{bad} at {at}");
            }
        }
        // The caller takes the first statement's row, and not the last one's.
        let before = state();
        let taken = [("SELECT 1", [].as_slice()), good[0], ("SELECT 2", &[])];
        let refused = batch_of(db, &Cell::new(0), &taken, Some(1)).unwrap_err();
        assert_eq!(
            refused,
            BatchError {
                statement: Some(2),
                error: QueryError::Refused,
            }
        );
        assert_eq!(state(), before);

        let (rows, counters) = batch(db, &good).unwrap();
        assert_eq!(rows, [[Value::Text("a".into())], [Value::Text("b".into())]]);
        let seen = counters.iter().map(|c| (c.changes, c.last_insert_rowid));
        assert_eq!(seen.collect::<Vec<_>>(), [(1, 2), (0, 0), (2, 2)]);
        assert_eq!(state().0, 2);
        assert_eq!(batch(db, &[]).unwrap(), (vec![], vec![]));
    });
}

/// SQLite looks at it only in the end, so it is no single statement's.
#[test]
fn a_foreign_key_can_fail_the_batch_in_the_end() {
    with_database("batch-deferred", |db| {
        script(
            db,
            "CREATE TABLE parent (n PRIMARY KEY);
             CREATE TABLE child (n REFERENCES parent DEFERRABLE INITIALLY DEFERRED)",
        )
        .unwrap();
        let child = ("INSERT INTO child VALUES (1)", [].as_slice());
        let failed = batch(db, &[child, ("SELECT 1", &[])]).unwrap_err();
        assert_eq!(failed.statement, None);
        assert!(
            matches!(&failed.error, QueryError::Failed { message, code }
                if *code == Some("SQLITE_CONSTRAINT_FOREIGNKEY")
                    && message.ends_with("nothing of the batch is saved")),
            "{failed:?}"
        );
        script(db, "INSERT INTO child VALUES (1); SELECT 1").unwrap_err();
        assert!(!db.is_stuck());
        assert_eq!(count(db, "SELECT count(*) FROM child"), 0);
        batch(db, &[child, ("INSERT INTO parent VALUES (1)", &[])]).unwrap();
        assert_eq!(count(db, "SELECT count(*) FROM child"), 1);
    });
}

/// From one statement to the next, and after a failed batch what it was before.
#[test]
fn a_batch_keeps_the_last_rowid_of_the_run() {
    with_database("batch-rowid", |db| {
        script(db, "CREATE TABLE t (n INTEGER PRIMARY KEY, x)").unwrap();
        let of_run = Cell::new(0);
        let insert = (
            "INSERT INTO t VALUES (5, last_insert_rowid())",
            [].as_slice(),
        );
        let next = (
            "INSERT INTO t (x) VALUES (last_insert_rowid())",
            [].as_slice(),
        );
        batch_of(db, &of_run, &[insert, next, ("SELEC", &[])], None).unwrap_err();
        assert_eq!(of_run.get(), 0);
        batch_of(db, &of_run, &[insert, next], None).unwrap();
        assert_eq!(of_run.get(), 6);
        assert_eq!(count(db, "SELECT x FROM t WHERE n = 5"), 0);
        assert_eq!(count(db, "SELECT x FROM t WHERE n = 6"), 5);
    });
}

#[test]
fn exec_runs_all_statements_or_none() {
    with_database("exec", |db| {
        let good = [
            "CREATE TABLE a (x UNIQUE)",
            "CREATE TRIGGER g AFTER INSERT ON a WHEN new.x < 3
             BEGIN INSERT INTO a VALUES (new.x + 10); SELECT 1; END",
            "INSERT INTO a VALUES (1), (2) RETURNING x",
            "/* c; */ SELECT * FROM a -- d;",
        ];
        for (bad, blocked) in [
            ("SELEC 1", false),
            ("INSERT INTO sqlite_schema VALUES (1)", false),
            ("SELECT ?", false),
            ("SELECT '\0'", false),
            ("VACUUM", false),
            ("ROLLBACK", true),
            ("VACUUM INTO ''", true),
        ] {
            for at in 0..=good.len() {
                let mut statements = good.to_vec();
                statements.insert(at, bad);
                let failed = script(db, &statements.join("\n;")).unwrap_err();
                assert_eq!(
                    matches!(failed, QueryError::Blocked(_)),
                    blocked,
                    "{bad} at {at}: {failed:?}"
                );
                assert!(!db.is_unsaved() && !db.is_stuck());
                assert_eq!(count(db, "SELECT count(*) FROM sqlite_schema"), 0);
            }
        }
        for nothing in ["", " \n", ";;", "-- only this"] {
            script(db, nothing).unwrap();
        }
        script(db, &format!(";{};;", good.join(";\n"))).unwrap();
        assert_eq!(count(db, "SELECT sum(x) FROM a"), 26);
    });
}

/// For SQLite it is a letter, for Rust a blank.
#[test]
fn a_blank_that_belongs_to_a_name_stays() {
    with_database("blank", |db| {
        script(
            db,
            "CREATE TABLE t (x); INSERT INTO t VALUES (1);
             CREATE TABLE t\u{a0} (x); INSERT INTO t\u{a0} VALUES (2)",
        )
        .unwrap();
        let sql = "SELECT x FROM t\u{a0}";
        assert_eq!(count(db, sql), 2);
        query(db, "DELETE FROM t\u{a0}", &[]).unwrap();
        assert_eq!(count(db, "SELECT count(*) FROM t"), 1);
        assert_eq!(count(db, "SELECT count(*) FROM t\u{a0}"), 0);
    });
}

/// They are cut off only where that changes nothing.
#[test]
fn blanks_at_the_end_count() {
    with_database("blanks", |db| {
        let (table, _) = query(db, "SELECT 1 /* ", &[]).unwrap();
        assert_eq!(table.rows, [[Value::Integer(1)]]);
        let long = format!("SELECT 1{}", " ".repeat(MAX_SQL));
        assert_eq!(code(db, &long), Some("SQLITE_TOOBIG"));
    });
}

#[test]
fn a_text_of_many_statements_is_refused_and_no_crash() {
    with_database("many", |db| {
        for sql in ["SELECT 1;".repeat(11_111), ";".repeat(100_000)] {
            let done = query(db, &sql, &[]);
            assert!(matches!(done, Err(QueryError::Failed { .. })), "{done:?}");
        }
        query(db, &format!("SELECT 1{}", ";".repeat(99_000)), &[]).unwrap();
    });
}

/// How many compiled statements the connection has. Asking ends them.
fn kept(db: &Database) -> usize {
    db.run(|c| {
        let mut statement = std::ptr::null_mut();
        let mut found = 0;
        loop {
            // SAFETY: the connection is open, and the statement is one of its own.
            statement = unsafe { rusqlite::ffi::sqlite3_next_stmt(c.handle(), statement) };
            if statement.is_null() {
                return Ok(found);
            }
            found += 1;
        }
    })
    .unwrap()
}

#[test]
fn plain_statements_are_kept() {
    with_database("kept", |db| {
        script(db, "CREATE TABLE t (n INTEGER PRIMARY KEY, x)").unwrap();
        // The other helpers ask the connection first, which ends what is kept.
        let last = Cell::new(0);
        let ask = |sql: &str| query_of(db, &last, sql, &[]).map(|_| ());
        let all = |statements: &[_]| batch_of(db, &last, statements, None).map(|_| ());
        assert_eq!(kept(db), 0);
        for _ in 0..3 {
            ask("SELECT * FROM t").unwrap();
            ask(" SELECT * FROM t\n").unwrap();
            all(&[("DELETE FROM t", &[]), ("SELECT * FROM t", &[])]).unwrap();
        }
        assert_eq!(kept(db), 2);
        // What a failed statement or batch compiled is as good.
        ask("SELECT ?").unwrap_err();
        all(&[("SELECT 1", &[]), ("SELEC", &[])]).unwrap_err();
        assert_eq!(kept(db), 2);
        // They are not kept, and those that write a schema end the others.
        for (sql, others) in [
            ("PRAGMA table_info(t)", 1),
            ("VACUUM", 0),
            ("CREATE TABLE IF NOT EXISTS t (x)", 0),
            (&format!("SELECT '{}'", "x".repeat(90_000)), 1),
            (&format!("SELECT 1{}", ";".repeat(50)), 1),
        ] {
            ask("SELECT 1").unwrap();
            ask(sql).unwrap();
            assert_eq!(kept(db), others, "{sql:.40}");
        }
        for i in 0..100 {
            ask(&format!("SELECT {i}")).unwrap();
        }
        assert_eq!(kept(db), 32);
        // A change of the schema ends them, also one that is taken back.
        for change in [
            ("CREATE INDEX i ON t (x)", true),
            ("DROP INDEX i", true),
            ("ALTER TABLE t RENAME TO u", false),
        ] {
            ask("SELECT 1").unwrap();
            let end = if change.1 { "SELECT 2" } else { "SELEC" };
            let done = all(&[(change.0, &[]), ("SELECT 3", &[]), (end, &[])]);
            assert_eq!(done.is_ok(), change.1);
            assert_eq!(kept(db), 0, "{}", change.0);
        }
        script(db, "SELECT 1; SELECT 2").unwrap();
        assert_eq!(kept(db), 0);
    });
}

/// SQLite compiles a kept statement again by itself, and is checked less then.
#[test]
fn a_kept_statement_follows_the_rules_of_a_new_schema() {
    with_database("kept-rules", |db| {
        let (good, bad) = (
            "CREATE VIEW v AS SELECT 1 AS n",
            "CREATE VIEW v AS SELECT data_version AS n FROM pragma_data_version",
        );
        let read = ("SELECT n FROM v", [].as_slice());
        let drop = ("DROP VIEW v", [].as_slice());
        let refused = |done: Result<(), QueryError>| {
            assert!(matches!(done, Err(QueryError::Blocked(_))), "{done:?}");
        };
        let last = Cell::new(0);
        let ask = || query_of(db, &last, read.0, &[]).map(|_| ());
        let all = |statements: &[_]| {
            let done = batch_of(db, &last, statements, None);
            done.map(|_| ()).map_err(|e| e.error)
        };

        query(db, good, &[]).unwrap();
        ask().unwrap();
        // In the batch that changes it, and after that was taken back.
        refused(all(&[drop, (bad, &[]), read]));
        ask().unwrap();
        // The other way round.
        all(&[drop, (bad, &[])]).unwrap();
        refused(ask());
        let failing = [drop, (good, &[]), read, read, ("SELEC", &[])];
        assert!(matches!(all(&failing), Err(QueryError::Failed { .. })));
        refused(ask());
        // Not `script`, which ends what is kept before.
        let exec = |view: &str| {
            let sql = format!("DROP VIEW v; {view}");
            db.exec_unsaved(&run(NOW, &last), &sql).unwrap();
            db.save().unwrap();
        };
        exec(good);
        ask().unwrap();
        exec(bad);
        refused(ask());
    });
}

/// What a statement tells does not depend on whether it was compiled just now.
#[test]
fn a_kept_statement_tells_the_same() {
    with_database("kept-same", |db| {
        script(
            db,
            "CREATE TABLE t (n INTEGER PRIMARY KEY, x);
             CREATE TABLE log (x);
             CREATE TRIGGER g AFTER INSERT ON t BEGIN INSERT INTO log VALUES (1), (2); END;
             CREATE VIRTUAL TABLE words USING fts5(x)",
        )
        .unwrap();
        let last = Cell::new(0);
        for _ in 0..3 {
            let all = [
                ("DELETE FROM t", None, 0),
                ("INSERT INTO t VALUES (?, 'a')", Some(7), 7),
                ("UPDATE t SET x = ?", Some(8), 0),
                ("SELECT x FROM t WHERE n <> ?", Some(1), 0),
                ("REPLACE INTO t VALUES (?, 'b')", Some(7), 7),
                ("REPLACE INTO words (rowid, x) VALUES (?, 'b')", Some(7), 7),
                ("INSERT INTO t (x) VALUES (?) RETURNING n", Some(1), 8),
            ];
            for (sql, param, rowid) in all {
                let params: Vec<_> = param.into_iter().map(ValueRef::Integer).collect();
                let (table, counters) = query_of(db, &last, sql, &params).unwrap();
                assert_eq!(counters.last_insert_rowid, rowid, "{sql}");
                match sql {
                    "SELECT x FROM t WHERE n <> ?" => {
                        assert_eq!(table.columns, ["x"]);
                        assert_eq!(table.rows, [[Value::Integer(8)]]);
                        assert_eq!((counters.changes, counters.rows_read), (0, 1));
                    }
                    "INSERT INTO t VALUES (?, 'a')" => {
                        assert_eq!((counters.changes, counters.rows_written), (1, 3));
                    }
                    _ => {}
                }
            }
        }
        // 0 if nothing was given, not the value of the last time.
        let error = query_of(db, &last, "SELECT x FROM t WHERE n <> ?", &[]).map(|_| ());
        assert!(matches!(error, Err(QueryError::Failed { code: None, .. })));
    });
}

#[test]
fn refused_statements_are_refused_in_any_spelling() {
    with_database("query-blocked", |db| {
        query(db, "CREATE TABLE t (x)", &[]).unwrap();
        for (sql, why) in [
            ("BEGIN", "BEGIN"),
            ("/* a */ bEgIn -- b\n IMMEDIATE;", "BEGIN"),
            ("COMMIT", "BEGIN"),
            ("END TRANSACTION", "BEGIN"),
            ("ROLLBACK", "BEGIN"),
            ("SAVEPOINT a", "SAVEPOINT"),
            ("RELEASE a", "SAVEPOINT"),
            ("ROLLBACK TO a", "SAVEPOINT"),
            ("EXPLAIN BEGIN", "BEGIN"),
            ("ATTACH '' AS a", "ATTACH"),
            ("aTTaCH/**/DATABASE ':memory:' AS a", "ATTACH"),
            ("ATTACH 'a' || 'b' AS a", "ATTACH"),
            ("DETACH main", "DETACH"),
            ("VACUUM INTO 'copy'", "VACUUM INTO"),
            ("vacuum/**/main INTO 'a' || 'b'", "VACUUM INTO"),
            ("VACUUM INTO ''", "VACUUM INTO"),
            ("-- a\n vAcuum temp /**/ iNTo (SELECT '')", "VACUUM INTO"),
            ("VACUUM INTO NULL", "VACUUM INTO"),
            ("; /**/;\u{feff}\x0c;--\n vacuum INTO ''", "VACUUM INTO"),
            ("CREATE TEMP TABLE a (x)", "temporary"),
            ("CREATE TEMPORARY TABLE a AS SELECT 1", "temporary"),
            ("CREATE TABLE temp.a (x)", "temporary"),
            ("CREATE TABLE \"TEMP\".a (x)", "temporary"),
            ("CREATE TEMP VIEW a AS SELECT 1", "temporary"),
            ("CREATE VIEW temp.a AS SELECT 1", "temporary"),
            ("CREATE VIRTUAL TABLE temp.a USING fts5(x)", "temporary"),
            (
                "CREATE TEMP TRIGGER a AFTER INSERT ON t BEGIN SELECT 1; END",
                "temporary",
            ),
            ("SELECT load_extension('a')", "extensions"),
            ("SELECT Load_Extension('a', 'b') WHERE 0", "extensions"),
            ("SELECT rtreecheck('t')", "rtree"),
            ("SELECT changes()", "meta.changes"),
            ("INSERT INTO t SELECT Total_Changes()", "meta.changes"),
            ("UPDATE t SET x = \"changes\"()", "meta.changes"),
            ("SELECT json_patch('{}', '{}')", "json_set"),
            ("SELECT JSONB_patch('{}', '{}')", "json_set"),
            ("CREATE VIRTUAL TABLE a USING rtree(i, b, c)", "'rtree'"),
            ("CREATE VIRTUAL TABLE a USING fts3(x)", "'fts3'"),
            ("CREATE VIRTUAL TABLE a USING \"DbStat\"", "'DbStat'"),
            ("PRAGMA cache_size", "cache_size"),
            ("pragma /**/ main . Cache_Size = 5", "Cache_Size"),
            ("PRAGMA journal_mode(OFF)", "journal_mode"),
            ("PRAGMA writable_schema=1", "writable_schema"),
            ("PRAGMA user_version", "user_version"),
            ("PRAGMA data_version", "data_version"),
            ("SELECT * FROM pragma_data_version", "pragma_data_version"),
            ("SELECT * FROM pragma_cache_size", "cache_size"),
            ("SELECT * FROM pragma_hard_heap_limit", "hard_heap_limit"),
        ] {
            let text = blocked(db, sql);
            assert!(text.contains(why), "{sql}: {text}");
            // The same among others that are saved together.
            let failed = batch(db, &[("INSERT INTO t VALUES (1)", &[]), (sql, &[])]).unwrap_err();
            assert_eq!(failed.statement, Some(1), "{sql}");
            assert_eq!(failed.error, QueryError::Blocked(text.clone()), "{sql}");
            let failed = script(db, &format!("INSERT INTO t VALUES (1); {sql}")).unwrap_err();
            assert_eq!(failed, QueryError::Blocked(text), "{sql}");
        }
        assert_eq!(count(db, "SELECT count(*) FROM t"), 0);
        assert_eq!(
            code(db, "SELECT * FROM dbstat"),
            Some("SQLITE_ERROR"),
            "usable without creating it"
        );
        // Nothing of it is left behind.
        let names = "SELECT group_concat(name) FROM sqlite_schema";
        let (table, _) = query(db, names, &[]).unwrap();
        assert_eq!(table.rows, [[Value::Text("t".into())]]);
    });
}

#[test]
fn a_long_vacuum_is_no_vacuum_into() {
    with_database("query-long-vacuum", |db| {
        let long =
            |sql: &str, bytes: usize| format!("{sql}/*{}*/", "x".repeat(bytes - sql.len() - 4));
        query(db, &long("VACUUM", 100_000), &[]).unwrap();
        assert!(blocked(db, &long("VACUUM INTO ''", 100_000)).contains("VACUUM INTO"));
        // The limit of the SQL is the same afterwards.
        for sql in ["VACUUM", "SELECT 1"] {
            let done = query(db, &long(sql, 100_001), &[]).map(|_| ());
            let too_long = matches!(
                done,
                Err(QueryError::Failed {
                    code: Some("SQLITE_TOOBIG"),
                    ..
                })
            );
            assert!(too_long, "{sql}: {done:?}");
        }
    });
}

/// They are compiled only with the statement that uses them.
#[test]
fn views_and_triggers_follow_the_rules_too() {
    with_database("query-blocked-inside", |db| {
        for sql in [
            "CREATE TABLE t (x)",
            "CREATE VIEW v AS SELECT changes() AS n",
            "CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE t SET x = total_changes(); END",
        ] {
            query(db, sql, &[]).unwrap();
        }
        for sql in ["SELECT n FROM v", "INSERT INTO t VALUES (1)"] {
            let text = blocked(db, sql);
            assert!(text.contains("meta.changes"), "{sql}: {text}");
        }
        assert_eq!(count(db, "SELECT count(*) FROM t"), 0);
    });
}

#[test]
fn what_is_allowed_still_works() {
    with_database("query-allowed", |db| {
        for sql in [
            "CREATE TABLE t (id INTEGER PRIMARY KEY, x UNIQUE, _iso4_column)",
            "INSERT INTO t VALUES (1, 'begin', 'attach')",
            "UPDATE t SET _iso4_column = 2",
            "SELECT _iso4_column FROM t",
            "CREATE VIRTUAL TABLE f USING fts5(x)",
            "INSERT INTO f VALUES ('one two')",
            "SELECT * FROM f WHERE f MATCH 'two'",
            "CREATE VIRTUAL TABLE v USING fts5vocab('f', 'row')",
            "SELECT * FROM v",
            "SELECT * FROM json_each('[1]'), json_tree('[1]')",
            "PRAGMA table_info(t)",
            "PRAGMA main.index_list('t')",
            "PRAGMA integrity_check",
            "SELECT * FROM pragma_table_xinfo('t')",
            "ALTER TABLE t RENAME TO u",
            "ALTER TABLE u ADD COLUMN y",
            "ANALYZE",
            "REINDEX",
            "VACUUM",
            ";/* into */ VACUUM",
            "UPDATE u SET y = 'vacuum into'",
            "DROP TABLE u",
        ] {
            if let Err(e) = query(db, sql, &[]) {
                panic!("{sql}: {e:?}");
            }
        }
    });
}

#[test]
fn tables_of_the_runtime_are_out_of_reach() {
    with_database("query-reserved", |db| {
        exec(
            db,
            "CREATE TABLE t (x);
             CREATE TABLE _iso4_kv (x);
             CREATE INDEX kv_x ON _iso4_kv (x);
             INSERT INTO _iso4_kv VALUES ('secret');
             CREATE VIEW v AS SELECT * FROM _iso4_kv;
             CREATE TRIGGER g AFTER UPDATE ON t BEGIN DELETE FROM _iso4_kv; END;",
        )
        .unwrap();
        for sql in [
            "SELECT * FROM _iso4_kv",
            "SELECT count(*) FROM main.\"_ISO4_kv\"",
            "SELECT 1 WHERE EXISTS (SELECT 1 FROM [_iso4_kv])",
            "SELECT * FROM v",
            "INSERT INTO _iso4_kv VALUES (1)",
            "UPDATE _iso4_kv SET x = 1",
            "UPDATE t SET x = 1",
            "DELETE FROM _iso4_kv",
            "DROP TABLE _iso4_kv",
            "DROP INDEX kv_x",
            "CREATE TABLE _iso4_new (x)",
            "CREATE TABLE copy AS SELECT * FROM _iso4_kv",
            "CREATE VIEW _Iso4_v AS SELECT 1",
            "CREATE INDEX _iso4_i ON t (x)",
            "CREATE INDEX i ON _iso4_kv (x)",
            "CREATE TRIGGER h AFTER INSERT ON _iso4_kv BEGIN SELECT 1; END",
            "ALTER TABLE _iso4_kv RENAME TO kv",
            "ALTER TABLE _iso4_kv ADD COLUMN y",
            "ALTER TABLE t RENAME TO _iso4_t",
            "ALTER TABLE t RENAME TO \"_ISO4_t\"",
            "CREATE VIRTUAL TABLE _iso4_f USING fts5(x)",
            "PRAGMA table_info(_iso4_kv)",
            "PRAGMA main.index_list('_ISO4_kv')",
            "SELECT * FROM pragma_table_xinfo('_iso4_kv')",
        ] {
            let text = blocked(db, sql);
            assert!(text.contains("belong to the runtime"), "{sql}: {text}");
        }
        let sql = "SELECT * FROM pragma_table_info(?)";
        let done = query(db, sql, &[ValueRef::Text(b"_iso4_kv")]).map(|_| ());
        assert!(matches!(done, Err(QueryError::Blocked(_))), "{done:?}");
        // Another table can name it as its content, and reads it only later.
        let reads = [
            "CREATE VIRTUAL TABLE f USING fts5(x, content='_iso4_kv')",
            "INSERT INTO f (f) VALUES ('rebuild')",
            "SELECT x FROM f",
        ]
        .map(|sql| query(db, sql, &[]).map(|(table, _)| table.rows));
        assert!(reads.iter().any(Result::is_err), "{reads:?}");
        assert!(!format!("{reads:?}").contains("secret"));

        for sql in ["ANALYZE t", "VACUUM"] {
            query(db, sql, &[]).unwrap();
        }
        assert_eq!(count(db, "SELECT count(*) FROM _iso4_kv"), 1);
    });
}

#[test]
fn a_statement_has_fixed_limits() {
    with_database("query-limits", |db| {
        let list = |n: usize| vec!["1"; n].join(",");
        assert!(query(db, &format!("SELECT {}", list(100)), &[]).is_ok());
        for sql in [
            format!("SELECT {}", list(101)),
            format!("SELECT 1 /* {} */", " ".repeat(100_000)),
            "SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 \
             UNION ALL SELECT 6"
                .into(),
            format!("SELECT {}1{}", "(1+".repeat(101), ")".repeat(101)),
            "SELECT ?101".into(),
            format!("SELECT 'a' LIKE '{}'", "%".repeat(51)),
            format!("SELECT max({})", list(128)),
        ] {
            let start = &sql[..sql.len().min(60)];
            assert!(query(db, &sql, &[]).is_err(), "{start}");
        }
    });
}

#[test]
fn a_value_has_at_most_two_megabytes() {
    const MB2: usize = 2_000_000;
    with_database("query-value", |db| {
        let too_big = |result: Result<(Table, Counters), QueryError>| match result.map(|r| r.1) {
            Err(QueryError::Failed { message, code }) => {
                assert_eq!(code, Some("SQLITE_TOOBIG"));
                assert!(message.contains("at most 2 MB"), "{message}");
            }
            other => panic!("{other:?}"),
        };
        query(db, "CREATE TABLE t (x)", &[]).unwrap();
        let insert = "INSERT INTO t VALUES (?)";
        let fits = vec![b'a'; MB2];
        for value in [ValueRef::Text(&fits), ValueRef::Blob(&fits)] {
            query(db, insert, &[value]).unwrap();
        }
        let (table, _) = query(db, "SELECT x FROM t LIMIT 1", &[]).unwrap();
        assert!(matches!(&table.rows[0][0], Value::Text(text) if text.len() == MB2));

        let large = vec![b'a'; MB2 + 100_000];
        for value in [ValueRef::Text(&large), ValueRef::Blob(&large)] {
            too_big(query(db, insert, &[value]));
        }
        too_big(query(db, "SELECT zeroblob(3000000)", &[]));
        too_big(query(db, "SELECT x || x FROM t", &[]));
        too_big(query(db, "UPDATE t SET x = zeroblob(3000000)", &[]));
        assert_eq!(
            count(db, "SELECT count(*) FROM t WHERE length(x) = 2000000"),
            2
        );
    });
}

/// The commit and its save are two steps, also on two threads. Storage knows
/// nothing in between.
#[test]
fn a_commit_can_be_saved_later() {
    let dir = TempDir::new("later");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let owner = storage.claim(worker, store).unwrap();
    let open = || Database::open(storage.open_store(worker, store, owner).unwrap()).unwrap();
    let db = open();
    let run_unsaved = |db: &Database, sql: &str| {
        let last_rowid = Cell::new(0);
        db.query_unsaved(&run(NOW, &last_rowid), sql, &[], &mut Table::default())
            .unwrap();
    };
    exec(&db, "CREATE TABLE t (x)").unwrap();
    for sql in [
        "INSERT INTO t VALUES (1)",
        "INSERT INTO t VALUES (2) RETURNING x",
        "CREATE TABLE other (x)",
    ] {
        run_unsaved(&db, sql);
        assert!(db.is_unsaved(), "{sql}");
        let known = "SELECT count(*) + (SELECT count(*) FROM sqlite_schema) FROM t";
        let before = count(&open(), known);
        db.save().unwrap();
        assert!(!db.is_unsaved(), "{sql}");
        assert_eq!(count(&open(), known), before + 1, "{sql}");
    }
    run_unsaved(&db, "SELECT x FROM t");
    assert!(!db.is_unsaved(), "nothing to save");
    db.save().unwrap();

    // A refused save: SQLite is ahead, so the connection answers nothing more.
    run_unsaved(&db, "INSERT INTO t VALUES (3)");
    storage.claim(worker, store).unwrap();
    let db = std::thread::spawn(move || {
        db.save().unwrap_err();
        db
    })
    .join()
    .unwrap();
    assert!(db.failure().is_some() && !db.outcome_unknown());
    exec(&db, "SELECT x FROM t").unwrap_err();
    let db = claim_and_open(&storage, worker, store).unwrap();
    assert_eq!(count(&db, "SELECT count(*) FROM t"), 2);
}
