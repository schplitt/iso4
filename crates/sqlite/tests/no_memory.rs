//! SQLite's memory has a limit, one for the whole process; so this test has a
//! process of its own.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;
mod side;

use std::cell::Cell;

use common::{claim_and_open, TempDir};
use iso4_sqlite::{Output, QueryError, Refused, Run, ValueRef, MAX_MEMORY};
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

/// Whether it is a `VACUUM INTO` is looked up in SQLite, which takes memory too.
#[test]
fn a_vacuum_without_memory_says_so() {
    let dir = TempDir::new("no-memory");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let db = claim_and_open(&storage, worker, store).unwrap();
    // The longer the SQL, the more of it.
    let sql = format!("VACUUM/*{}*/", "x".repeat(90_000));
    let (mut ran, mut lacked) = (0, 0);
    for left in (0..100).map(|n| n * 5000) {
        let of = Run {
            now_ms: 0,
            stop: &|| false,
            last_rowid: &Cell::new(0),
        };
        // SAFETY: reads a counter, and takes a number.
        unsafe { ffi::sqlite3_hard_heap_limit64(ffi::sqlite3_memory_used() + left) };
        let done = db.query(&of, &sql, &[], &mut Nothing);
        // SAFETY: takes a number.
        unsafe { ffi::sqlite3_hard_heap_limit64(MAX_MEMORY) };
        match done {
            Ok(_) => ran += 1,
            Err(QueryError::Failed {
                code: Some("SQLITE_NOMEM" | "SQLITE_IOERR_NOMEM"),
                ..
            }) => lacked += 1,
            other => panic!("{left} bytes left: {other:?}"),
        }
    }
    assert!(ran > 0 && lacked > 0, "{ran} ran, {lacked} lacked memory");
}
