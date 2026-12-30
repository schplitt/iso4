//! Shared by `power.rs` and `faults.rs`: a store whose pages follow from the number
//! of its last save.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::side::{Session, Storage};
use iso4_storage::{Error, Page, Refusal, Save, StoreId, WorkerId, PAGE_SIZE};

/// An empty directory, removed again unless the test fails.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Self {
        // Before any test opens storage.
        iso4_storage::faults::use_small_sizes();
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("{name}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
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

/// The size of the database after save `n`, in pages. It grows and shrinks.
fn size_after(n: u64) -> u32 {
    match n {
        0 => 0,
        _ => [4, 7, 5][(n % 3) as usize],
    }
}

/// The pages save `n` writes: the first, one that differs, and all new ones.
fn written_by(n: u64) -> Vec<u32> {
    let (before, size) = (size_after(n - 1), size_after(n));
    let other = 2 + (n % u64::from(size - 1)) as u32;
    (1..=size)
        .filter(|no| *no == 1 || *no == other || *no > before)
        .collect()
}

/// What page `no` holds once save `n` wrote it, in every eight bytes.
fn content(n: u64, no: u32) -> Page {
    let word = (n << 16 | u64::from(no)).to_le_bytes();
    std::array::from_fn(|i| word[i % 8])
}

/// Makes the next save, which has number `n`.
fn save_next(session: &mut Session, n: u64) -> Result<(), Error> {
    let pages: Vec<(u32, Page)> = written_by(n)
        .into_iter()
        .map(|no| (no, content(n, no)))
        .collect();
    let number = session.save(&Save {
        store: session.store(),
        owner: session.owner(),
        last: session.last(),
        size: size_after(n),
        pages: pages.iter().map(|(no, page)| (*no, page)).collect(),
    })?;
    assert_eq!(number, n);
    Ok(())
}

/// Every page is as the last save left it. Returns the number of that save.
fn check_pages(session: &Session) -> u64 {
    let last = session.last();
    assert_eq!(session.size(), size_after(last), "save {last}");
    for no in 1..=session.size() {
        let by = (1..=last)
            .rev()
            .find(|n| written_by(*n).contains(&no))
            .unwrap();
        let mut page = [0; PAGE_SIZE];
        session.read(no, &mut page).unwrap();
        assert!(page == content(by, no), "page {no} after save {last}");
    }
    last
}

/// What a caller was told so far, and what it had begun.
#[derive(Clone, Copy, Debug, Default)]
pub struct Known {
    pub worker: Option<WorkerId>,
    pub store: Option<StoreId>,
    pub owner: u64,
    /// Claims begun since then; each may have raised the number.
    pub claims: u64,
    /// The last confirmed save; 0 is a store without one.
    pub last: u64,
    /// The next save was begun since then, so it may be there.
    pub saving: bool,
    pub deleting: bool,
    pub deleted: bool,
}

type Told<'a> = &'a mut dyn FnMut(Known);

/// Enough for the log to start over during a save (with the small sizes),
/// and few enough page writes to fail each one.
const LAST_SAVE: u64 = 11;

fn is_deleted<T>(result: Result<T, Error>) -> bool {
    matches!(result, Err(Error::Refused(Refusal::Deleted)))
}

/// A store's life, from its creation to its deletion. Stops at the first error.
pub fn life(storage: &Storage, known: &mut Known, told: Told<'_>) -> Result<(), Error> {
    let worker = storage.create_worker()?;
    known.worker = Some(worker);
    told(*known);
    let store = storage.create_store(worker)?;
    known.store = Some(store);
    told(*known);
    let mut sessions = Vec::new();
    for saves in [1..=LAST_SAVE, LAST_SAVE + 1..=LAST_SAVE + 2] {
        // The second time the store is loaded from disk again.
        sessions.clear();
        known.claims += 1;
        told(*known);
        let owner = storage.claim(worker, store)?;
        assert_eq!(owner, known.owner + 1);
        (known.owner, known.claims) = (owner, 0);
        told(*known);
        let mut session = storage.open_store(worker, store, owner)?;
        for n in saves {
            known.saving = true;
            told(*known);
            save_next(&mut session, n)?;
            (known.last, known.saving) = (n, false);
            told(*known);
        }
        assert_eq!(check_pages(&session), known.last);
        sessions.push(session);
    }
    known.deleting = true;
    told(*known);
    storage.delete_store(worker, store)?;
    known.deleted = true;
    told(*known);
    let late = save_next(&mut sessions[0], known.last + 1);
    assert!(is_deleted(late), "a save after the deletion");
    Ok(())
}

/// Checks that everything the caller was told holds, and that the store goes
/// on from there.
pub fn check(storage: &Storage, known: &mut Known, told: Told<'_>) {
    // A confirmed worker takes a new store, whatever failed after it.
    let worker = known
        .worker
        .unwrap_or_else(|| storage.create_worker().unwrap());
    let store = known
        .store
        .unwrap_or_else(|| storage.create_store(worker).unwrap());
    (known.worker, known.store) = (Some(worker), Some(store));
    known.claims += 1;
    told(*known);
    let owner = match storage.claim(worker, store) {
        Ok(owner) => owner,
        Err(Error::Refused(Refusal::Deleted)) if known.deleting => {
            for owner in 1..=known.owner + 1 {
                assert!(is_deleted(storage.open_store(worker, store, owner)));
            }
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
    // A deletion that failed is settled now: it did not happen.
    known.deleting = false;
    told(*known);

    let old = storage.open_store(worker, store, owner - 1).unwrap_err();
    assert!(matches!(old, Error::Refused(_)), "{old}");
    let mut session = storage.open_store(worker, store, owner).unwrap();
    let last = check_pages(&session);
    assert!(
        last == known.last || known.saving && last == known.last + 1,
        "save {last} after {known:?}"
    );
    (known.last, known.saving) = (last, true);
    told(*known);
    save_next(&mut session, last + 1).unwrap();
    (known.last, known.saving) = (last + 1, false);
    told(*known);
    drop(session);
    let session = storage.open_store(worker, store, owner).unwrap();
    assert_eq!(check_pages(&session), known.last);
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
