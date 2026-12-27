//! Saves, refusals and damaged files, through the public API.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use iso4_storage::{Error, Page, Refusal, Save, StoreId, WorkerId, PAGE_SIZE};

use crate::side::{Session, Storage};

const BLOCK: usize = PAGE_SIZE;
/// Where the first record of the log starts.
const FRONT: usize = 3 * BLOCK;

/// A claimed store in a directory of its own.
struct Setup {
    root: PathBuf,
    storage: Storage,
    worker: WorkerId,
    store: StoreId,
}

impl Drop for Setup {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn setup() -> Setup {
    static N: AtomicU32 = AtomicU32::new(0);
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "store-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let storage = Storage::open(&root).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    assert_eq!(storage.claim(worker, store).unwrap(), 1);
    Setup {
        root,
        storage,
        worker,
        store,
    }
}

impl Setup {
    fn open(&self, owner: u64) -> Result<Session, Error> {
        self.storage.open_store(self.worker, self.store, owner)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.root
            .join("data")
            .join(self.worker.to_string())
            .join(self.store.to_string())
            .join(name)
    }

    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    out.insert(path.clone(), fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.root, &mut out);
        out
    }

    fn flip(&self, name: &str, at: usize) {
        let mut bytes = fs::read(self.file(name)).unwrap();
        bytes[at] ^= 1;
        fs::write(self.file(name), bytes).unwrap();
    }
}

/// Saves page 1 filled with `fill`, naming what the session knows.
fn save(session: &mut Session, fill: u8) -> Result<u64, Error> {
    let (owner, last) = (session.owner(), session.last());
    save_as(session, session.store(), owner, last, fill)
}

fn save_as(
    session: &mut Session,
    store: StoreId,
    owner: u64,
    last: u64,
    fill: u8,
) -> Result<u64, Error> {
    session.save(&Save {
        store,
        owner,
        last,
        size: 1,
        pages: vec![(1, &[fill; PAGE_SIZE])],
    })
}

fn page(session: &Session, no: u32) -> Result<u8, Error> {
    let mut page: Page = [0; PAGE_SIZE];
    session.read(no, &mut page)?;
    assert!(page.iter().all(|b| *b == page[0]));
    Ok(page[0])
}

#[track_caller]
fn refusal<T: std::fmt::Debug>(result: Result<T, Error>) -> Refusal {
    match result {
        Err(Error::Refused(r)) => r,
        other => panic!("not refused: {other:?}"),
    }
}

#[test]
fn a_save_is_there_after_opening_again() {
    let s = setup();
    let mut session = s.open(1).unwrap();
    assert_eq!((session.last(), session.size()), (0, 0));
    assert_eq!(save(&mut session, 7).unwrap(), 1);
    assert_eq!(save(&mut session, 8).unwrap(), 2);
    drop(session);
    let session = s.open(1).unwrap();
    assert_eq!((session.last(), session.size()), (2, 1));
    assert_eq!(page(&session, 1).unwrap(), 8);
}

#[test]
fn a_save_for_another_store_is_refused() {
    let s = setup();
    let other = s.storage.create_store(s.worker).unwrap();
    let mut session = s.open(1).unwrap();
    save(&mut session, 7).unwrap();
    let before = s.files();
    assert_eq!(
        refusal(save_as(&mut session, other, 1, 1, 9)),
        Refusal::WrongStore {
            session: s.store,
            save: other
        }
    );
    assert_eq!(s.files(), before);
    assert_eq!(save(&mut session, 9).unwrap(), 2);
}

#[test]
fn an_old_owner_is_refused() {
    let s = setup();
    let mut old = s.open(1).unwrap();
    save(&mut old, 7).unwrap();
    assert_eq!(s.storage.claim(s.worker, s.store).unwrap(), 2);
    let before = s.files();
    let expected = Refusal::OldOwner {
        given: 1,
        current: 2,
    };
    assert_eq!(refusal(save(&mut old, 9)), expected);
    // Naming the new owner does not help a session of the old one.
    assert_eq!(refusal(save_as(&mut old, s.store, 2, 1, 9)), expected);
    assert_eq!(refusal(page(&old, 1)), expected);
    // Nor does coming back with the old number.
    drop(old);
    assert_eq!(refusal(s.open(1)), expected);
    assert_eq!(s.files(), before);

    let mut new = s.open(2).unwrap();
    let before = s.files();
    assert_eq!(refusal(save_as(&mut new, s.store, 1, 1, 9)), expected);
    assert_eq!(s.files(), before);
    assert_eq!(save(&mut new, 9).unwrap(), 2);
}

#[test]
fn a_wrong_last_save_is_refused() {
    let s = setup();
    let mut session = s.open(1).unwrap();
    save(&mut session, 7).unwrap();
    save(&mut session, 8).unwrap();
    let before = s.files();
    for given in [0, 1, 3] {
        assert_eq!(
            refusal(save_as(&mut session, s.store, 1, given, 9)),
            Refusal::WrongLast { given, current: 2 }
        );
    }
    assert_eq!(s.files(), before);
    assert_eq!(save(&mut session, 9).unwrap(), 3);
}

#[test]
fn a_session_that_missed_a_save_is_refused() {
    let s = setup();
    let mut first = s.open(1).unwrap();
    let mut second = s.open(1).unwrap();
    save(&mut first, 7).unwrap();
    let before = s.files();
    let expected = Refusal::WrongLast {
        given: 0,
        current: 1,
    };
    assert_eq!(refusal(save(&mut second, 8)), expected);
    assert_eq!(
        refusal(save_as(&mut second, s.store, 1, 1, 8)),
        expected,
        "naming the right save does not help"
    );
    assert_eq!(refusal(page(&second, 1)), expected);
    assert_eq!(s.files(), before);
}

#[test]
fn a_page_outside_the_database_is_refused() {
    let s = setup();
    let mut session = s.open(1).unwrap();
    save(&mut session, 7).unwrap();
    let before = s.files();
    for no in [0, 2] {
        let expected = Refusal::PageOutOfRange { page: no, size: 1 };
        let outside = session.save(&Save {
            store: s.store,
            owner: 1,
            last: 1,
            size: 1,
            pages: vec![(no, &[9; PAGE_SIZE])],
        });
        assert_eq!(refusal(outside), expected);
        assert_eq!(refusal(page(&session, no)), expected);
    }
    assert_eq!(s.files(), before);
}

#[test]
fn a_deleted_store_stays_deleted() {
    let s = setup();
    let mut session = s.open(1).unwrap();
    save(&mut session, 7).unwrap();
    s.storage.delete_store(s.worker, s.store).unwrap();
    let before = s.files();
    assert_eq!(refusal(save(&mut session, 9)), Refusal::Deleted);
    assert_eq!(
        refusal(save_as(&mut session, s.store, 2, 1, 9)),
        Refusal::Deleted
    );
    assert_eq!(refusal(page(&session, 1)), Refusal::Deleted);
    drop(session);
    for owner in [0, 1, 2] {
        assert_eq!(refusal(s.open(owner)), Refusal::Deleted);
    }
    assert_eq!(
        refusal(s.storage.claim(s.worker, s.store)),
        Refusal::Deleted
    );
    assert_eq!(
        refusal(s.storage.delete_store(s.worker, s.store)),
        Refusal::Deleted
    );
    assert_eq!(s.files(), before);
    assert!(s.file("pages").exists() && s.file("log").exists());
}

#[test]
fn a_store_has_to_be_claimed_first() {
    let s = setup();
    let store = s.storage.create_store(s.worker).unwrap();
    assert_eq!(
        refusal(s.storage.open_store(s.worker, store, 0)),
        Refusal::NeverClaimed
    );
}

#[test]
fn a_store_is_only_found_under_its_worker() {
    let s = setup();
    let other = s.storage.create_worker().unwrap();
    assert!(matches!(
        s.storage.open_store(other, s.store, 1),
        Err(Error::NoSuchStore)
    ));
    let nobody = format!("wrk_{:032x}", 1).parse().unwrap();
    assert!(matches!(
        s.storage.create_store(nobody),
        Err(Error::NoSuchWorker)
    ));
}

#[test]
fn the_data_directory_has_one_user() {
    let s = setup();
    assert!(matches!(Storage::open(&s.root), Err(Error::InUse)));
}

#[test]
fn a_session_keeps_the_data_directory_in_use() {
    let root =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("in-use-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let storage = Storage::open(&root).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let owner = storage.claim(worker, store).unwrap();
    let mut session = storage.open_store(worker, store, owner).unwrap();
    drop(storage);
    assert!(matches!(Storage::open(&root), Err(Error::InUse)));
    save(&mut session, 7).unwrap();
    drop(session);
    let storage = Storage::open(&root).unwrap();
    let session = storage.open_store(worker, store, owner).unwrap();
    assert_eq!(page(&session, 1).unwrap(), 7);
    drop((session, storage));
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_size_the_disk_cannot_hold_loses_nothing() {
    let s = setup();
    let mut session = s.open(1).unwrap();
    save(&mut session, 7).unwrap();
    let huge = session.save(&Save {
        store: s.store,
        owner: 1,
        last: 1,
        size: u32::MAX,
        pages: vec![],
    });
    // Some file systems hold it, as a file that is mostly a hole.
    if huge.is_err() {
        assert!(matches!(save(&mut session, 8), Err(Error::Broken)));
    }
    drop(session);
    let mut session = s.open(1).unwrap();
    assert_eq!(page(&session, 1).unwrap(), 7);
    save(&mut session, 8).unwrap();
}

/// Claiming and opening fail as `expected` says and change nothing.
#[track_caller]
fn refuses_the_files(s: &Setup, expected: impl Fn(&Error) -> bool) {
    let before = s.files();
    let opened = s.open(1).unwrap_err();
    assert!(expected(&opened), "{opened:?}");
    assert_eq!(s.files(), before);
}

#[test]
fn an_unknown_format_version_is_refused() {
    for name in ["owner", "pages", "log"] {
        let s = setup();
        save(&mut s.open(1).unwrap(), 7).unwrap();
        let mut bytes = fs::read(s.file(name)).unwrap();
        bytes[..4].copy_from_slice(&2u32.to_le_bytes());
        fs::write(s.file(name), bytes).unwrap();
        let unknown = |e: &Error| matches!(e, Error::UnknownFormat { file, version: 2 } if *file == s.file(name));
        refuses_the_files(&s, unknown);
        let before = s.files();
        assert!(unknown(&s.storage.claim(s.worker, s.store).unwrap_err()));
        assert!(unknown(
            &s.storage.delete_store(s.worker, s.store).unwrap_err()
        ));
        assert_eq!(s.files(), before);
    }
}

fn damaged_file(name: &'static str) -> impl Fn(&Error) -> bool {
    move |e| matches!(e, Error::Damaged { file, .. } if file.ends_with(name))
}

/// Three saves of one page: three records of two blocks each.
fn three_saves() -> Setup {
    let s = setup();
    let mut session = s.open(1).unwrap();
    for fill in 1..=3 {
        save(&mut session, fill).unwrap();
    }
    s
}

#[test]
fn a_damaged_save_in_the_middle_is_noticed() {
    // A byte of the record's head, one of its page, for the first and second.
    for at in [30, BLOCK + 5, 2 * BLOCK + 30, 3 * BLOCK + 5] {
        let s = three_saves();
        s.flip("log", FRONT + at);
        refuses_the_files(&s, damaged_file("log"));
    }
}

#[test]
fn a_torn_save_at_the_end_never_happened() {
    let s = three_saves();
    s.flip("log", FRONT + 5 * BLOCK + 5);
    let session = s.open(1).unwrap();
    assert_eq!(session.last(), 2);
    assert_eq!(page(&session, 1).unwrap(), 2);
}

/// Saves `pages` filled with `fill` in a database of `size` pages.
fn save_pages(session: &mut Session, size: u32, pages: &[u32], fill: u8) {
    let page = [fill; PAGE_SIZE];
    let save = Save {
        store: session.store(),
        owner: session.owner(),
        last: session.last(),
        size,
        pages: pages.iter().map(|no| (*no, &page)).collect(),
    };
    session.save(&save).unwrap();
}

fn all_pages(session: &Session) -> Vec<u8> {
    (1..=session.size())
        .map(|no| page(session, no).unwrap())
        .collect()
}

#[test]
fn every_reader_sees_the_last_save_before_the_next_one() {
    let s = setup();
    let mut writer = s.open(1).unwrap();
    save_pages(&mut writer, 3, &[1, 2, 3], 1);
    // Overwrites, shrinks, grows over a page that was cut off.
    let steps: [(u32, &[u32], &[u8]); 4] = [
        (3, &[2], &[1, 2, 1]),
        (1, &[1], &[3]),
        (3, &[3], &[3, 0, 4]),
        (3, &[2, 3], &[3, 5, 5]),
    ];
    for (i, (size, pages, expected)) in steps.into_iter().enumerate() {
        let before = s.open(1).unwrap();
        save_pages(&mut writer, size, pages, i as u8 + 2);
        assert_eq!(all_pages(&writer), expected);
        assert_eq!(all_pages(&s.open(1).unwrap()), expected);
        // Who does not know of the save gets nothing, not the old page.
        assert!(matches!(
            refusal(page(&before, 1)),
            Refusal::WrongLast { .. }
        ));
    }
    drop(writer);
    assert_eq!(all_pages(&s.open(1).unwrap()), [3, 5, 5]);
}

/// A log as full as it gets, with the pages of all its saves in `pages` and no
/// mark: an earlier build left files like this.
#[test]
fn a_full_log_whose_last_save_is_in_pages_already_is_fine() {
    let save_some = |s: &Setup, mut go_on: Box<dyn FnMut(u64) -> bool + '_>| {
        let mut session = s.open(1).unwrap();
        while go_on(session.last()) {
            let i = session.last() as u32;
            save_pages(&mut session, 3, &[i % 3 + 1], (i % 251) as u8);
        }
        (session.last(), all_pages(&session))
    };
    // How many fit depends on the sizes the test runs with: the save after them
    // makes the log start over, which writes a slot.
    let s = setup();
    drop(s.open(1).unwrap());
    let slots = || {
        let mut slots = [0; 2 * BLOCK];
        let log = fs::File::open(s.file("log")).unwrap();
        log.read_exact_at(&mut slots, BLOCK as u64).unwrap();
        slots
    };
    let mut before = None;
    let too_many = save_some(
        &s,
        Box::new(|_| *before.get_or_insert_with(slots) == slots()),
    );
    let full = too_many.0 - 1;
    let s = setup();
    let (last, expected) = save_some(&s, Box::new(|last| last < full));
    let log = fs::read(s.file("log")).unwrap();
    // Two blocks for each save.
    assert_eq!(log.len(), FRONT + 2 * full as usize * BLOCK);
    assert!(full >= 8);
    let mut pages = fs::read(s.file("pages")).unwrap();
    for (no, fill) in expected.iter().enumerate() {
        pages[(no + 1) * BLOCK..(no + 2) * BLOCK].fill(*fill);
    }
    fs::write(s.file("pages"), pages).unwrap();
    let mut session = s.open(1).unwrap();
    assert_eq!((session.last(), all_pages(&session)), (last, expected));
    save_pages(&mut session, 3, &[1, 2, 3], 9);
    drop(session);
    assert_eq!(all_pages(&s.open(1).unwrap()), [9; 3]);
}

/// The damage comes while the store is open, before the pages of the save are
/// copied from the log.
#[test]
fn a_last_save_damaged_while_the_store_is_open_is_noticed() {
    // The second page number, 3 becomes 2, and a byte of a page.
    for at in [104, BLOCK + 5] {
        // The next save goes behind it, or is so large that the log starts over.
        for next in [1, 1100] {
            let s = setup();
            save_pages(&mut s.open(1).unwrap(), 3, &[1, 2, 3], 1);
            let mut session = s.open(1).unwrap();
            save_pages(&mut session, 3, &[2, 3], 2);
            s.flip("log", FRONT + at);
            let page = [3; PAGE_SIZE];
            let saved = session.save(&Save {
                store: s.store,
                owner: 1,
                last: 2,
                size: 1103,
                pages: (4..4 + next).map(|no| (no, &page)).collect(),
            });
            assert!(matches!(saved, Err(Error::Io(_))), "{saved:?}");
            assert!(matches!(save(&mut session, 4), Err(Error::Broken)));
            drop(session);
            refuses_the_files(&s, damaged_file("log"));
        }
    }
}

/// Page 1 is in the save before too, page 2 is not.
#[test]
fn a_damaged_last_save_of_two_pages_leaves_neither() {
    let s = setup();
    let save = |pages: &[u32], fill| {
        let mut session = s.open(1).unwrap();
        save_pages(&mut session, 2, pages, fill);
        session
    };
    // Opening the store again starts the log over; the last two share a log.
    drop(save(&[1, 2], 1));
    let first = save(&[1], 2);
    drop((save(&[1, 2], 3), first));
    let log = fs::read(s.file("log")).unwrap();
    let last = log.len() - 3 * BLOCK;
    s.flip("log", last + BLOCK + 5);
    let session = s.open(1).unwrap();
    assert_eq!(session.last(), 2);
    assert_eq!(page(&session, 1).unwrap(), 2);
    assert_eq!(page(&session, 2).unwrap(), 1);
}

#[test]
fn damaged_heads_are_noticed() {
    for (name, at) in [("owner", 41), ("owner", 80), ("pages", 9), ("log", 9)] {
        let s = three_saves();
        s.flip(name, at);
        refuses_the_files(&s, damaged_file(name));
    }
    for name in ["owner", "pages", "log"] {
        let s = three_saves();
        fs::write(s.file(name), [1, 0, 0, 0]).unwrap();
        refuses_the_files(&s, damaged_file(name));
    }
}

#[test]
fn pages_shorter_than_its_database_is_noticed() {
    let s = three_saves();
    drop(s.open(1).unwrap());
    fs::OpenOptions::new()
        .write(true)
        .open(s.file("pages"))
        .unwrap()
        .set_len(BLOCK as u64)
        .unwrap();
    refuses_the_files(&s, damaged_file("pages"));
}

#[test]
fn one_damaged_slot_does_no_harm_two_do() {
    // The first opening wrote the slot in block 2; the one in block 1 is older.
    let s = three_saves();
    s.flip("log", BLOCK + 3);
    let session = s.open(1).unwrap();
    assert_eq!((session.last(), page(&session, 1).unwrap()), (3, 3));

    let s = three_saves();
    s.flip("log", BLOCK + 3);
    s.flip("log", 2 * BLOCK + 3);
    refuses_the_files(&s, damaged_file("log"));
}

#[test]
fn a_damaged_newest_slot_with_saves_after_it_is_noticed() {
    let s = three_saves();
    s.flip("log", 2 * BLOCK + 3);
    refuses_the_files(&s, damaged_file("log"));

    // With nothing saved after it, the older slot still leads to every save.
    let s = three_saves();
    drop(s.open(1).unwrap());
    s.flip("log", BLOCK + 3);
    let session = s.open(1).unwrap();
    assert_eq!((session.last(), page(&session, 1).unwrap()), (3, 3));
}

/// A page can hold what looks like a later record of the same store.
#[test]
fn a_page_that_imitates_a_save_does_not_count() {
    let s = three_saves();
    let log = fs::read(s.file("log")).unwrap();
    let mut session = s.open(1).unwrap();
    let mut imitation: Page = log[FRONT..FRONT + BLOCK].try_into().unwrap();
    imitation[28..36].copy_from_slice(&9u64.to_le_bytes());
    session
        .save(&Save {
            store: s.store,
            owner: 1,
            last: 3,
            size: 2,
            pages: vec![(1, &[4; PAGE_SIZE]), (2, &imitation)],
        })
        .unwrap();
    drop(session);
    let session = s.open(1).unwrap();
    assert_eq!((session.last(), page(&session, 1).unwrap()), (4, 4));
}
