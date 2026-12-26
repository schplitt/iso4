//! SQLite's memory has a limit, one for the whole process; so these tests have
//! a process of their own, and run one after the other.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;
mod side;

use std::cell::Cell;
use std::time::Instant;

use common::{claim_and_open, count, exec, TempDir};
use iso4_sqlite::{Counters, Database, Output, QueryError, Refused, Run, ValueRef, MAX_MEMORY};
use iso4_storage::Storage;
use rusqlite::ffi;

struct Nothing;

impl Output for Nothing {
    fn columns(&mut self, _: &mut dyn ExactSizeIterator<Item = &str>) -> Result<(), Refused> {
        Ok(())
    }

    fn row(&mut self, _: &mut dyn ExactSizeIterator<Item = ValueRef<'_>>) -> Result<(), Refused> {
        Ok(())
    }
}

fn query(db: &Database, sql: &str) -> Result<Counters, QueryError> {
    let of = Run {
        now_ms: 0,
        stop: &|| false,
        last_rowid: &Cell::new(0),
    };
    db.query(&of, sql, &[], &mut Nothing)
}

fn no_memory(done: &Result<Counters, QueryError>) -> bool {
    matches!(done, Err(QueryError::Failed { code, .. })
        if ["SQLITE_NOMEM", "SQLITE_IOERR_NOMEM"].map(Some).contains(code))
}

/// The most this process has used at once, in MB; 0 elsewhere than on Linux.
fn peak() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            let line = status.lines().find(|line| line.starts_with("VmHWM"))?;
            line.split_whitespace().nth(1)?.parse::<u64>().ok()
        })
        .map_or(0, |kb| kb / 1024)
}

fn numbers(to: u32) -> String {
    format!("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {to})")
}

#[test]
fn memory_has_a_limit() {
    let dir = TempDir::new("memory");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let open = || {
        let store = storage.create_store(worker).unwrap();
        claim_and_open(&storage, worker, store).unwrap()
    };
    let db = open();
    exec(&db, "CREATE TABLE t (id INTEGER PRIMARY KEY, x)").unwrap();
    for _ in 0..8 {
        // 80 MB, more than SQLite may hold.
        let fill = format!(
            "{} INSERT INTO t (x) SELECT randomblob(1000) FROM n",
            numbers(10_000)
        );
        exec(&db, &fill).unwrap();
    }
    let whole = || {
        assert_eq!(
            count(&db, "SELECT count(*) FROM t WHERE length(x) = 1000"),
            80_000
        );
        assert!(!db.is_stuck());
    };
    let before = peak();
    for sql in [
        format!(
            "{} SELECT i FROM n ORDER BY randomblob(1000)",
            numbers(1 << 30)
        ),
        format!(
            "{} SELECT max(length(x)) FROM (SELECT DISTINCT randomblob(1000) AS x FROM n)",
            numbers(1 << 30)
        ),
        "SELECT x FROM t ORDER BY x".into(),
        "UPDATE t SET x = randomblob(999)".into(),
        "UPDATE t SET x = randomblob(999) RETURNING id".into(),
        "CREATE TABLE copy AS SELECT * FROM t".into(),
        "CREATE INDEX i ON t (x)".into(),
        "VACUUM".into(),
    ] {
        let start = Instant::now();
        let done = query(&db, &sql);
        let took = start.elapsed();
        println!(
            "{took:>10.1?} peak {:>4} MB {:?} {sql:.50}",
            peak(),
            done.as_ref().err()
        );
        assert!(no_memory(&done), "{sql}: {done:?}");
        whole();
    }
    // These need less at once.
    for sql in [
        "SELECT sum(length(x)) FROM t",
        "UPDATE t SET x = randomblob(1000) WHERE id < 5000",
    ] {
        query(&db, sql).unwrap();
    }
    whole();
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM pragma_integrity_check WHERE integrity_check = 'ok'"
        ),
        1
    );

    // Each keeps what it has read: together more than the limit.
    let others: Vec<_> = (0..30).map(|_| open()).collect();
    for db in &others {
        let fill = format!(
            "{} INSERT INTO t SELECT randomblob(1000) FROM n",
            numbers(2200)
        );
        exec(db, "CREATE TABLE t (x)").unwrap();
        query(db, &fill).unwrap();
    }
    for db in others.iter().chain(&others) {
        query(db, "SELECT count(*) FROM t WHERE length(x) = 1000").unwrap();
    }
    // SAFETY: only reads a counter.
    let used = unsafe { ffi::sqlite3_memory_used() };
    println!("31 databases use {} MB", used / 1024 / 1024);
    assert!(used <= MAX_MEMORY * 3 / 4);
    query(&db, "SELECT x FROM t WHERE id < 20000 ORDER BY x").unwrap();

    let grown = peak() - before;
    println!("peak {} MB, {grown} MB more than before", peak());
    // The pages of a save lie beside it.
    assert!(grown < 200, "{grown} MB");
}
