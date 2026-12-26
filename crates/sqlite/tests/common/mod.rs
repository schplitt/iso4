//! Shared by the tests: directories on a real disk, and a database whose
//! contents follow from the number of its last row.

#![allow(dead_code, reason = "not every test file uses all of it")]

use std::fs;
use std::hash::{BuildHasher as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use iso4_sqlite::Database;
use iso4_storage::{StoreId, WorkerId};

use crate::side::{self, Storage};

/// An empty directory, removed again unless the test fails.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Self {
        // Before any test of a database opens storage.
        iso4_storage::faults::use_small_sizes();
        Self::create(name)
    }

    /// For tests that are not about the pieces of a save: with the small sizes, a
    /// value of 2 MB takes more than 100 flushes. All tests of a file use the same.
    pub fn with_real_sizes(name: &str) -> Self {
        side::use_real_sizes();
        Self::create(name)
    }

    fn create(name: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("{name}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

/// Claims the store and opens its database.
pub fn claim_and_open(
    storage: &Storage,
    worker: WorkerId,
    store: StoreId,
) -> Result<Database, iso4_sqlite::Error> {
    let owner = storage
        .claim(worker, store)
        .map_err(iso4_sqlite::Error::Storage)?;
    let session = storage
        .open_store(worker, store, owner)
        .map_err(iso4_sqlite::Error::Storage)?;
    Database::open(session)
}

pub fn count(db: &Database, sql: &str) -> i64 {
    db.run(|c| c.query_row(sql, [], |r| r.get(0))).unwrap()
}

pub fn exec(db: &Database, sql: &str) -> rusqlite::Result<()> {
    db.run(|c| c.execute_batch(sql))
}

/// SplitMix64.
pub struct Rng(pub u64);

impl Rng {
    /// Seeded anew each time; the seed is printed for a failed test.
    pub fn new() -> Self {
        let seed = std::hash::RandomState::new().build_hasher().finish();
        println!("seed {seed:#x}");
        Self(seed)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Rows whose number says what they hold. Every third is `big` bytes; each
/// change also empties the big row before the last one, so pages get free.
#[derive(Clone, Copy)]
pub struct Rows {
    pub big: usize,
}

impl Rows {
    pub fn create(self, db: &Database) -> rusqlite::Result<()> {
        exec(db, "CREATE TABLE t (n INTEGER PRIMARY KEY, data BLOB)")
    }

    fn data(self, n: i64, last: i64) -> Vec<u8> {
        let len = match n % 3 {
            0 if n + 4 <= last => 0,
            0 => self.big,
            _ => 10 + (n as usize * 977) % 3000,
        };
        vec![(n % 251) as u8; len]
    }

    /// Row `n` and what it changes, as one transaction, which is one save.
    pub fn insert(self, db: &Database, n: i64) -> rusqlite::Result<()> {
        self.insert_and(db, n, || ())
    }

    /// Calls `before` right before the commit.
    pub fn insert_and(self, db: &Database, n: i64, before: impl FnOnce()) -> rusqlite::Result<()> {
        db.run(|c| {
            let tx = c.unchecked_transaction()?;
            tx.execute("INSERT INTO t VALUES (?1, ?2)", (n, self.data(n, n)))?;
            tx.execute(
                "UPDATE t SET data = x'' WHERE n % 3 = 0 AND n + 4 = ?1",
                [n],
            )?;
            before();
            tx.commit()
        })
    }

    /// The number of the last row, after checking every row and SQLite's own
    /// check. `None` without the table.
    pub fn check(self, db: &Database) -> Option<i64> {
        let ok: String = db
            .run(|c| c.query_row("PRAGMA integrity_check", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(ok, "ok");
        if count(db, "SELECT count(*) FROM sqlite_schema") == 0 {
            return None;
        }
        let last = count(db, "SELECT ifnull(max(n), 0) FROM t");
        let rows: Vec<(i64, Vec<u8>)> = db
            .run(|c| {
                c.prepare("SELECT n, data FROM t ORDER BY n")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect()
            })
            .unwrap();
        assert_eq!(rows.len() as i64, last, "a row is missing");
        for (i, (n, data)) in rows.iter().enumerate() {
            assert_eq!(*n, i as i64 + 1);
            assert!(*data == self.data(*n, last), "row {n} of {last} is wrong");
        }
        Some(last)
    }
}

/// What a caller was told so far, and what it had begun.
#[derive(Clone, Copy, Debug, Default)]
pub struct Known {
    pub store: Option<(WorkerId, StoreId)>,
    pub owner: u64,
    /// Claims begun since then; each may have raised the number.
    pub claims: u64,
    /// The last confirmed row; 0 is the empty table.
    pub row: Option<i64>,
    pub deleting: bool,
    pub deleted: bool,
}

type Told<'a> = &'a mut dyn FnMut(Known);

/// Enough for the log to start over during a save (with the small sizes),
/// and few enough page writes to fail each one.
const ROWS: Rows = Rows { big: 20_000 };
const LAST_ROW: i64 = 11;

/// A store's life, from its creation to its deletion. Stops at the first error.
pub fn life(storage: &Storage, known: &mut Known, told: Told<'_>) -> Result<(), String> {
    fn text(e: impl std::fmt::Display) -> String {
        e.to_string()
    }
    let worker = storage.create_worker().map_err(text)?;
    let store = storage.create_store(worker).map_err(text)?;
    known.store = Some((worker, store));
    told(*known);
    for rows in [1..=LAST_ROW, LAST_ROW + 1..=LAST_ROW + 2] {
        known.claims += 1;
        told(*known);
        let owner = storage.claim(worker, store).map_err(text)?;
        (known.owner, known.claims) = (owner, 0);
        told(*known);
        let session = storage.open_store(worker, store, owner).map_err(text)?;
        let db = Database::open(session).map_err(text)?;
        if known.row.is_none() {
            ROWS.create(&db).map_err(text)?;
            known.row = Some(0);
            told(*known);
        }
        for n in rows {
            if n == LAST_ROW {
                side::unfinished_save(storage, worker, store, owner).map_err(text)?;
            }
            ROWS.insert(&db, n).map_err(text)?;
            known.row = Some(n);
            told(*known);
        }
        exec(&db, "VACUUM").map_err(text)?;
    }
    known.deleting = true;
    told(*known);
    storage.delete_store(worker, store).map_err(text)?;
    known.deleted = true;
    told(*known);
    Ok(())
}

/// Checks that everything the caller was told holds, and that the store goes
/// on from there.
pub fn check(storage: &Storage, known: &mut Known, told: Told<'_>) {
    let refused = |e: &iso4_storage::Error| {
        matches!(
            e,
            iso4_storage::Error::Refused(iso4_storage::Refusal::Deleted)
        )
    };
    let Some((worker, store)) = known.store else {
        let worker = storage.create_worker().unwrap();
        storage.create_store(worker).unwrap();
        return;
    };
    known.claims += 1;
    told(*known);
    let owner = match storage.claim(worker, store) {
        Ok(owner) => owner,
        Err(e) if known.deleting && refused(&e) => {
            let opened = storage.open_store(worker, store, known.owner);
            assert!(refused(&opened.unwrap_err()));
            // Now the caller knows, even if the deletion itself failed.
            known.deleted = true;
            told(*known);
            return;
        }
        Err(e) => panic!("claim: {e}"),
    };
    assert!(!known.deleted, "a deleted store was claimed");
    let claimed = known.owner + 1..=known.owner + known.claims;
    assert!(claimed.contains(&owner), "owner {owner} after {known:?}");
    (known.owner, known.claims) = (owner, 0);
    told(*known);

    let open = || Database::open(storage.open_store(worker, store, owner).unwrap()).unwrap();
    let db = open();
    let row = ROWS.check(&db);
    let next = Some(known.row.map_or(0, |n| n + 1));
    assert!(row == known.row || row == next, "{row:?} after {known:?}");
    known.row = row;
    told(*known);
    if row.is_none() {
        ROWS.create(&db).unwrap();
        known.row = Some(0);
        told(*known);
    }
    let n = row.unwrap_or(0) + 1;
    ROWS.insert(&db, n).unwrap();
    known.row = Some(n);
    told(*known);
    drop(db);
    assert_eq!(ROWS.check(&open()), known.row);
}

/// Runs `job` for each of four parts of the work, side by side.
pub fn in_four_parts(job: impl Fn(usize) + Sync) {
    std::thread::scope(|s| {
        let parts: Vec<_> = (0..4)
            .map(|part| {
                s.spawn({
                    let job = &job;
                    move || job(part)
                })
            })
            .collect();
        for part in parts {
            part.join().unwrap();
        }
    });
}
