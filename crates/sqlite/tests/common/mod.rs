//! Shared by the tests: directories, and a database whose contents follow from the
//! number of its last row.

#![expect(
    dead_code,
    reason = "each test file is a target of its own, and none uses all of it"
)]

use std::fs;
use std::hash::{BuildHasher as _, Hasher as _};
use std::path::{Path, PathBuf};

use crate::side::Storage;
use iso4_sqlite::Database;
use iso4_storage::{StoreId, WorkerId};
use rusqlite::ffi;

/// An empty directory, removed again unless the test fails.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Self {
        // Before any test of a database opens storage.
        iso4_storage::faults::use_small_sizes();
        // Random: containers that share this folder can have the same process ids.
        let n = std::hash::RandomState::new().build_hasher().finish();
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{n:x}"));
        fs::create_dir_all(&dir).unwrap();
        // Storage names files by where they really are.
        Self(fs::canonicalize(dir).unwrap())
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
    open(session)
}

/// Opens a database, after setting SQLite up if that has not happened yet.
pub fn open(
    session: impl iso4_storage::OpenStore + 'static,
) -> Result<Database, iso4_sqlite::Error> {
    // SAFETY: a test that uses SQLite before the first database is alone in its process
    // and has shut SQLite down again.
    unsafe { iso4_sqlite::set_up() }.unwrap();
    Database::open(session)
}

/// The names of the file layers SQLite can use now.
pub fn file_layers() -> Vec<String> {
    let mut names = Vec::new();
    // SAFETY: the list only changes when a layer is added or removed, which nothing
    // does meanwhile; each name is a C string.
    unsafe {
        let mut layer = ffi::sqlite3_vfs_find(std::ptr::null());
        while !layer.is_null() {
            let name = std::ffi::CStr::from_ptr((*layer).zName);
            names.push(name.to_str().unwrap().to_owned());
            layer = (*layer).pNext;
        }
    }
    names
}

pub fn count(db: &Database, sql: &str) -> i64 {
    db.connection().query_row(sql, [], |r| r.get(0)).unwrap()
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

/// Rows whose number says what they hold. Every third is `big` bytes at first and
/// emptied four inserts later, so pages get free.
#[derive(Clone, Copy)]
pub struct Rows {
    pub big: usize,
}

impl Rows {
    pub fn create(self, db: &Database) -> rusqlite::Result<()> {
        db.connection()
            .execute_batch("CREATE TABLE t (n INTEGER PRIMARY KEY, data BLOB)")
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
        let tx = db.connection().unchecked_transaction()?;
        tx.execute("INSERT INTO t VALUES (?1, ?2)", (n, self.data(n, n)))?;
        tx.execute(
            "UPDATE t SET data = x'' WHERE n % 3 = 0 AND n + 4 = ?1",
            [n],
        )?;
        tx.commit()
    }

    /// The number of the last row, after checking every row and SQLite's own
    /// check. `None` without the table.
    pub fn check(self, db: &Database) -> Option<i64> {
        let ok: String = db
            .connection()
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ok, "ok");
        if count(db, "SELECT count(*) FROM sqlite_schema") == 0 {
            return None;
        }
        let last = count(db, "SELECT ifnull(max(n), 0) FROM t");
        let mut rows = db
            .connection()
            .prepare("SELECT n, data FROM t ORDER BY n")
            .unwrap();
        let rows: Vec<(i64, Vec<u8>)> = rows
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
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
    /// The table or the next row was begun since then, so it may be there.
    pub adding: bool,
    pub deleting: bool,
    pub deleted: bool,
}

/// Enough for the log to start over during a save (with the small sizes),
/// and few enough page writes to fail each one.
const ROWS: Rows = Rows { big: 20_000 };
const LAST_ROW: i64 = 11;

/// A store's life, from its creation to its deletion. Stops at the first error.
pub fn life(storage: &Storage, known: &mut Known) -> Result<(), String> {
    fn text(e: impl std::fmt::Display) -> String {
        e.to_string()
    }
    fn cause(db: &Database, e: impl std::fmt::Display) -> String {
        format!("{e}: {:?}", db.failure())
    }
    let worker = storage.create_worker().map_err(text)?;
    let store = storage.create_store(worker).map_err(text)?;
    known.store = Some((worker, store));
    for rows in [1..=LAST_ROW, LAST_ROW + 1..=LAST_ROW + 2] {
        known.claims += 1;
        let owner = storage.claim(worker, store).map_err(text)?;
        assert_eq!(owner, known.owner + 1);
        (known.owner, known.claims) = (owner, 0);
        let session = storage.open_store(worker, store, owner).map_err(text)?;
        let db = open(session).map_err(text)?;
        if known.row.is_none() {
            known.adding = true;
            ROWS.create(&db).map_err(|e| cause(&db, e))?;
            (known.row, known.adding) = (Some(0), false);
        }
        for n in rows {
            if n == LAST_ROW {
                crate::side::unfinished_save(storage, worker, store, owner).map_err(text)?;
            }
            known.adding = true;
            ROWS.insert(&db, n).map_err(|e| cause(&db, e))?;
            (known.row, known.adding) = (Some(n), false);
        }
        db.connection()
            .execute_batch("VACUUM")
            .map_err(|e| cause(&db, e))?;
    }
    known.deleting = true;
    storage.delete_store(worker, store).map_err(text)?;
    known.deleted = true;
    Ok(())
}

/// Checks that everything confirmed holds, and that the store goes
/// on from there.
pub fn check(storage: &Storage, known: &mut Known) {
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
    let owner = match storage.claim(worker, store) {
        Ok(owner) => owner,
        Err(e) if known.deleting && refused(&e) => {
            let opened = storage.open_store(worker, store, known.owner);
            assert!(refused(&opened.unwrap_err()));
            // Now the caller knows, even if the deletion itself failed.
            known.deleted = true;
            return;
        }
        Err(e) => panic!("claim: {e}"),
    };
    assert!(!known.deleted, "a deleted store was claimed");
    let claimed = known.owner + 1..=known.owner + known.claims;
    assert!(claimed.contains(&owner), "owner {owner} after {known:?}");
    (known.owner, known.claims) = (owner, 0);
    // A deletion that failed is settled now: it did not happen.
    known.deleting = false;

    let again = || open(storage.open_store(worker, store, owner).unwrap()).unwrap();
    let db = again();
    let row = ROWS.check(&db);
    let next = Some(known.row.map_or(0, |n| n + 1));
    assert!(
        row == known.row || known.adding && row == next,
        "{row:?} after {known:?}"
    );
    (known.row, known.adding) = (row, row.is_none());
    if row.is_none() {
        ROWS.create(&db).unwrap();
        known.row = Some(0);
    }
    known.adding = true;
    let n = row.unwrap_or(0) + 1;
    ROWS.insert(&db, n).unwrap();
    (known.row, known.adding) = (Some(n), false);
    drop(db);
    assert_eq!(ROWS.check(&again()), known.row);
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
