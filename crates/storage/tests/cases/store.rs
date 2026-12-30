use side::{set_hook, Session, Storage};

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use iso4_storage::faults::{Answer, Op};
use iso4_storage::{Error, Page, Refusal, Save, StoreId, WorkerId, PAGE_SIZE};

const BLOCK: usize = PAGE_SIZE;
/// Where the first record of the log starts.
const FRONT: usize = 4 * BLOCK;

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

/// Where it really is: storage names files that way.
fn tmp() -> PathBuf {
    fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

fn setup() -> Setup {
    static N: AtomicU32 = AtomicU32::new(0);
    let root = tmp().join(format!(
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

/// The first one takes `data` away again after a failed flush. Another one that
/// came in between would hold a directory that is gone, and a third one a new one.
/// The other one comes the same way or through a link in another directory.
#[test]
fn a_second_user_is_refused_while_the_first_one_still_opens() {
    let dir = tmp().join(format!("opening-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let (root, other) = (dir.join("a"), dir.join("b"));
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&other).unwrap();
    std::os::unix::fs::symlink(root.join("data"), other.join("data")).unwrap();
    for way in [&root, &other] {
        let second = Arc::new(Mutex::new(None));
        let (inside, path, path_above) = (Arc::clone(&second), way.clone(), root.clone());
        set_hook(Some(Box::new(move |op| {
            if matches!(op, Op::CreateDir(_) | Op::FlushDir(_)) {
                let above = fs::File::open(path_above.as_path()).unwrap();
                assert!(matches!(
                    above.try_lock(),
                    Err(fs::TryLockError::WouldBlock)
                ));
            }
            if !matches!(op, Op::FlushDir(_)) {
                return Answer::Go;
            }
            let path = path.clone();
            // On a thread of its own, where nothing fails.
            let opened = std::thread::spawn(move || Storage::open(&path));
            *inside.lock().unwrap() = Some(opened.join().unwrap());
            Answer::Fail
        })));
        let first = Storage::open(&root);
        set_hook(None);
        assert!(
            matches!(&first, Err(Error::Io(e)) if e.to_string() == "injected fault"),
            "{first:?}"
        );
        let second = second.lock().unwrap().take().unwrap();
        assert!(matches!(second, Err(Error::InUse)), "{second:?}");
        drop(Storage::open(&root).unwrap());
        fs::remove_dir(root.join("data")).unwrap();
    }
    fs::remove_dir_all(&dir).unwrap();
}

/// What `masked_child` says if the mask keeps this user from nothing.
const NOT_LOCKED: &str = "the mask locks nothing";

/// Not a test: tries to open the storage while the mask of its process takes every
/// right from what it makes.
#[test]
#[ignore = "started by the test below"]
fn masked_child() {
    let Some(root) = std::env::var_os("ISO4_MASKED_ROOT") else {
        return;
    };
    // Under the same mask, so rules of the folder that go before it count too.
    let locked = Path::new(&root).join("locked");
    fs::create_dir(&locked).unwrap();
    let opens = fs::File::open(&locked).is_ok();
    fs::remove_dir(&locked).unwrap();
    if opens {
        println!("{NOT_LOCKED}");
        return;
    }
    let removed = Arc::new(Mutex::new(false));
    let seen = Arc::clone(&removed);
    set_hook(Some(Box::new(move |op| {
        *seen.lock().unwrap() |= matches!(op, Op::Remove(path) if path.is_dir());
        Answer::Go
    })));
    let opened = Storage::open(Path::new(&root));
    set_hook(None);
    assert!(
        matches!(&opened, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::PermissionDenied),
        "{opened:?}"
    );
    assert!(*removed.lock().unwrap(), "it was made, then removed");
}

/// It was made, but could not be locked. Its name was not flushed, so the next try
/// has to make it again. Where the mask locks nothing, as for root, it is skipped and
/// says so; in CI that is a failure.
#[test]
fn a_new_data_directory_that_cannot_be_opened_is_removed_again() {
    let root = tmp().join(format!("masked-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let child = std::process::Command::new("sh")
        .args([
            "-c",
            "umask 777 && exec \"$0\" --exact --ignored --nocapture masked_child",
        ])
        .arg(std::env::current_exe().unwrap())
        .env("ISO4_MASKED_ROOT", &root)
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&child.stdout);
    assert!(child.status.success(), "{child:?}");
    assert!(out.contains("1 passed"), "{out}");
    if out.contains(NOT_LOCKED) {
        assert!(std::env::var_os("CI").is_none(), "CI must run this test");
        // Straight to stderr: a passing test hides what it prints.
        writeln!(
            std::io::stderr(),
            "SKIPPED a_new_data_directory_that_cannot_be_opened_is_removed_again: \
             {NOT_LOCKED}"
        )
        .unwrap();
        fs::remove_dir_all(&root).unwrap();
        return;
    }
    assert!(!root.join("data").exists());
    drop(Storage::open(&root).unwrap());
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_data_directory_that_is_a_file_is_refused() {
    let root = tmp().join(format!("file-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("data"), "mine").unwrap();
    let opened = Storage::open(&root);
    assert!(
        matches!(&opened, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotADirectory),
        "{opened:?}"
    );
    assert_eq!(fs::read(root.join("data")).unwrap(), b"mine");
    fs::remove_dir_all(&root).unwrap();
}

/// The link leads nowhere until another `Storage` makes the directory. Its parent is
/// not flushed yet, so nobody else may use it.
#[test]
fn a_link_whose_target_was_just_made_is_in_use() {
    let dir = tmp().join(format!("dangling-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let (root, other) = (dir.join("a"), dir.join("b"));
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&other).unwrap();
    let data = root.join("data");
    std::os::unix::fs::symlink(&data, other.join("data")).unwrap();
    let nowhere = Storage::open(&other);
    assert!(
        matches!(&nowhere, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound),
        "{nowhere:?}"
    );

    let made = data.clone();
    set_hook(Some(Box::new(move |op| {
        if matches!(op, Op::CreateDir(_)) {
            fs::create_dir(&made).unwrap();
        }
        Answer::Go
    })));
    let opened = Storage::open(&other);
    set_hook(None);
    assert!(data.exists());
    assert!(matches!(opened, Err(Error::InUse)), "{opened:?}");
    drop(Storage::open(&other).unwrap());
    fs::remove_dir_all(&dir).unwrap();
}

/// As if it were mounted in a second place, where the lock above it is another one.
#[test]
fn a_locked_data_directory_is_in_use() {
    let root = tmp().join(format!("mounted-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("data")).unwrap();
    let elsewhere = fs::File::open(root.join("data")).unwrap();
    elsewhere.try_lock().unwrap();
    let opened = Storage::open(&root);
    assert!(matches!(opened, Err(Error::InUse)), "{opened:?}");
    drop(elsewhere);
    drop(Storage::open(&root).unwrap());
    fs::remove_dir_all(&root).unwrap();
}

/// Two of them on the same files would each confirm saves the other one overwrites.
#[test]
fn links_to_the_same_data_do_not_let_two_in() {
    use std::os::unix::fs::symlink;
    let root = tmp().join(format!("links-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    for name in ["a", "b", "c"] {
        fs::create_dir_all(root.join(name)).unwrap();
    }
    let first = Storage::open(&root.join("a")).unwrap();
    symlink(root.join("a/data"), root.join("b/data")).unwrap();
    let second = Storage::open(&root.join("b"));
    assert!(matches!(second, Err(Error::InUse)), "{second:?}");
    drop(first);

    symlink("/", root.join("c/data")).unwrap();
    let whole = Storage::open(&root.join("c"));
    assert!(
        matches!(&whole, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput),
        "{whole:?}"
    );
    fs::remove_file(root.join("c/data")).unwrap();

    // A link that is pointed elsewhere takes nobody along.
    let link = root.join("link");
    symlink(root.join("a"), &link).unwrap();
    let first = Storage::open(&link).unwrap();
    fs::remove_file(&link).unwrap();
    symlink(root.join("c"), &link).unwrap();
    let second = Storage::open(&link).unwrap();
    let worker = second.create_worker().unwrap();
    let store = second.create_store(worker).unwrap();
    assert!(matches!(
        first.claim(worker, store),
        Err(Error::NoSuchStore)
    ));
    assert_eq!(second.claim(worker, store).unwrap(), 1);
    drop((first, second));
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_session_keeps_the_data_directory_in_use() {
    let root = tmp().join(format!("in-use-{}", std::process::id()));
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

/// Like a mark it has no pages, and it comes right behind another save.
#[test]
fn a_save_of_only_a_size_behind_another_save_is_there() {
    let s = setup();
    let mut session = s.open(1).unwrap();
    save_pages(&mut session, 1, &[1], 1);
    save_pages(&mut session, 3, &[], 2);
    drop(session);
    let session = s.open(1).unwrap();
    assert_eq!((session.last(), all_pages(&session)), (2, vec![1, 0, 0]));
}

#[test]
fn a_store_that_grows_back_changes_no_length_before_its_save_is_there() {
    let s = setup();
    let mut session = s.open(1).unwrap();
    save_pages(&mut session, 3, &[1, 2, 3], 1);
    save_pages(&mut session, 2, &[1], 2);
    // `pages` is cut only after the next save, so it still has room for three.
    let changes = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&changes);
    set_hook(Some(Box::new(move |op| {
        seen.lock().unwrap().push(match op {
            Op::SetLen { path, .. } if path.ends_with("pages") => "length of pages",
            Op::Flush(path) if path.ends_with("log") => "save is there",
            _ => "other",
        });
        Answer::Go
    })));
    save_pages(&mut session, 3, &[3], 3);
    set_hook(None);
    let changes = changes.lock().unwrap();
    let first = |what| changes.iter().position(|c| *c == what);
    assert!(first("save is there").is_some(), "{changes:?}");
    assert!(
        first("length of pages") > first("save is there"),
        "{changes:?}"
    );
}

#[test]
fn a_size_the_disk_cannot_hold_loses_nothing() {
    let s = setup();
    let mut session = s.open(1).unwrap();
    save(&mut session, 7).unwrap();
    // Some file systems hold it, as a file that is mostly a hole.
    set_hook(Some(Box::new(|op| match op {
        Op::SetLen { path, len } if path.ends_with("pages") && *len > 1 << 40 => Answer::Fail,
        _ => Answer::Go,
    })));
    let huge = session.save(&Save {
        store: s.store,
        owner: 1,
        last: 1,
        size: u32::MAX,
        pages: vec![],
    });
    set_hook(None);
    assert!(
        matches!(&huge, Err(Error::Io(e)) if e.to_string() == "injected fault"),
        "{huge:?}"
    );
    assert!(matches!(save(&mut session, 8), Err(Error::Broken)));
    drop(session);
    let mut session = s.open(1).unwrap();
    assert_eq!((session.last(), all_pages(&session)), (1, vec![7]));
    save(&mut session, 8).unwrap();
}

/// Opening fails as `expected` says and leaves every file with the same bytes.
#[track_caller]
fn refuses_the_files(s: &Setup, expected: impl Fn(&Error) -> bool) {
    let before = s.files();
    let opened = s.open(1).unwrap_err();
    assert!(expected(&opened), "{opened:?}");
    assert_eq!(s.files(), before);
}

#[test]
fn an_unknown_format_version_is_refused() {
    // An older one and a newer one.
    for (name, other) in ["owner", "pages", "log"]
        .map(|n| [(n, 0u32), (n, 2)])
        .concat()
    {
        let s = setup();
        save(&mut s.open(1).unwrap(), 7).unwrap();
        let mut bytes = fs::read(s.file(name)).unwrap();
        bytes[..4].copy_from_slice(&other.to_le_bytes());
        fs::write(s.file(name), bytes).unwrap();
        let unknown = |e: &Error| matches!(e, Error::UnknownFormat { file, version } if *version == other && *file == s.file(name));
        let before = s.files();
        refuses_the_files(&s, unknown);
        assert!(unknown(&s.storage.claim(s.worker, s.store).unwrap_err()));
        assert_eq!(s.files(), before);
        let deleted = s.storage.delete_store(s.worker, s.store);
        if name == "owner" {
            assert!(unknown(&deleted.unwrap_err()));
            assert_eq!(s.files(), before);
        } else {
            // `pages` and `log` keep their bytes.
            deleted.unwrap();
            for name in ["pages", "log"] {
                assert_eq!(fs::read(s.file(name)).unwrap(), before[&s.file(name)]);
            }
        }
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
fn a_damaged_save_at_the_end_is_dropped() {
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
fn a_new_session_sees_the_last_save_and_an_old_one_nothing() {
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
/// mark. The test puts the last pages there itself.
#[test]
fn a_full_log_whose_last_save_is_in_pages_already_is_fine() {
    let save_some = |s: &Setup, mut go_on: Box<dyn FnMut(u64) -> bool + '_>| {
        let mut session = s.open(1).unwrap();
        while go_on(session.last()) {
            let i = session.last() as u32;
            assert!(i < 5000, "the log never starts over");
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
    // Two blocks for each save, and room for a mark.
    assert_eq!(log.len(), FRONT + (2 * full as usize + 1) * BLOCK);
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
            // Before it: the save opening kept, of four blocks, and its mark.
            s.flip("log", FRONT + 5 * BLOCK + at);
            let page = [3; PAGE_SIZE];
            let saved = session.save(&Save {
                store: s.store,
                owner: 1,
                last: 2,
                size: 1103,
                pages: (4..4 + next).map(|no| (no, &page)).collect(),
            });
            assert!(
                matches!(&saved, Err(Error::Io(e)) if e.to_string() == "a save was damaged in the log"),
                "{saved:?}"
            );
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
    drop(save(&[1, 2], 1));
    let first = save(&[1], 2);
    drop((save(&[1, 2], 3), first));
    let log = fs::read(s.file("log")).unwrap();
    // Behind it there is room for a mark.
    let last = log.len() - 4 * BLOCK;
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
    for slot in [BLOCK, 2 * BLOCK] {
        let s = three_saves();
        s.flip("log", slot + 3);
        let session = s.open(1).unwrap();
        assert_eq!((session.last(), page(&session, 1).unwrap()), (3, 3));
    }

    let s = three_saves();
    s.flip("log", BLOCK + 3);
    s.flip("log", 2 * BLOCK + 3);
    refuses_the_files(&s, damaged_file("log"));
}

/// Both places hold the same slot before a save follows it, so this takes more
/// than one damage.
#[test]
fn a_damaged_newest_slot_next_to_an_older_one_is_noticed() {
    let s = setup();
    let old = fs::read(s.file("log")).unwrap()[BLOCK..2 * BLOCK].to_vec();
    save(&mut s.open(1).unwrap(), 1).unwrap();
    // Opening writes a new log with new slots.
    save(&mut s.open(1).unwrap(), 2).unwrap();
    let log = fs::File::options().write(true).open(s.file("log")).unwrap();
    log.write_all_at(&old, 2 * BLOCK as u64).unwrap();
    s.flip("log", BLOCK + 3);
    refuses_the_files(&s, damaged_file("log"));
}

/// The page numbers of these saves take more than one block of the record. The
/// first is opened from the log, the second is too large for it.
#[test]
fn a_save_of_more_than_a_thousand_pages_is_there_after_opening_again() {
    for (count, in_log) in [(1015, true), (1100, false)] {
        large_save_opens(count, in_log);
    }
}

fn large_save_opens(count: u32, in_log: bool) {
    let s = setup();
    let pages: Vec<Page> = (0..count)
        .map(|i| [(i % 251) as u8 + 1; PAGE_SIZE])
        .collect();
    let mut session = s.open(1).unwrap();
    let saved = session.save(&Save {
        store: s.store,
        owner: 1,
        last: 0,
        size: count,
        pages: (1..).zip(&pages).collect(),
    });
    assert_eq!(saved.unwrap(), 1);
    let expected: Vec<u8> = pages.iter().map(|page| page[0]).collect();
    assert_eq!(all_pages(&session), expected);
    drop(session);
    // The first of these pages in `pages`, behind the head.
    let first = fs::read(s.file("pages")).unwrap()[BLOCK];
    assert_eq!(first, u8::from(!in_log));
    assert_eq!(all_pages(&s.open(1).unwrap()), expected);
}

/// A second copy of the store in memory would let both sessions save.
#[test]
fn a_store_stays_one_while_others_are_opened() {
    let s = setup();
    let mut first = s.open(1).unwrap();
    for _ in 0..2 {
        let other = s.storage.create_store(s.worker).unwrap();
        s.storage.claim(s.worker, other).unwrap();
        drop(s.storage.open_store(s.worker, other, 1).unwrap());
    }
    let mut second = s.open(1).unwrap();
    save(&mut first, 1).unwrap();
    assert!(matches!(
        refusal(save(&mut second, 2)),
        Refusal::WrongLast { .. }
    ));
}

#[test]
fn a_missing_file_is_noticed() {
    for name in ["pages", "log"] {
        let s = three_saves();
        fs::remove_file(s.file(name)).unwrap();
        refuses_the_files(&s, damaged_file(name));
    }
}

#[test]
fn a_short_file_says_its_version_if_it_is_unknown() {
    for name in ["pages", "log"] {
        let s = three_saves();
        let file = s.file(name);
        let whole = fs::read(&file).unwrap();
        for len in [0, 3, 4, 4095] {
            fs::write(&file, &whole[..len]).unwrap();
            refuses_the_files(
                &s,
                |e| matches!(e, Error::Damaged { what, .. } if *what == "it is too short"),
            );
        }
        for len in [4, 4095] {
            let mut bytes = whole[..len].to_vec();
            bytes[0] = 2;
            fs::write(&file, bytes).unwrap();
            refuses_the_files(&s, |e| matches!(e, Error::UnknownFormat { version: 2, .. }));
        }
    }
}

#[test]
fn an_owner_file_of_another_length_is_noticed() {
    let s = three_saves();
    let owner = fs::read(s.file("owner")).unwrap();
    let longer = [&owner[..], &[0]].concat();
    for (bytes, expected) in [
        (&owner[..0], "it is too short"),
        (&owner[..3], "it is too short"),
        (&owner[..4], "it has the wrong length"),
        (&longer, "it has the wrong length"),
    ] {
        fs::write(s.file("owner"), bytes).unwrap();
        refuses_the_files(
            &s,
            |e| matches!(e, Error::Damaged { what, .. } if *what == expected),
        );
    }
}

/// It has a terabyte, all but the front of it a hole.
#[test]
fn a_huge_owner_file_is_not_read_whole() {
    let s = three_saves();
    let file = fs::OpenOptions::new().write(true).open(s.file("owner"));
    file.unwrap().set_len(1 << 40).unwrap();
    let opened = s.open(1).unwrap_err();
    assert!(
        matches!(&opened, Error::Damaged { what, .. } if *what == "it has the wrong length"),
        "{opened:?}"
    );
}

/// An owner file from before the last claim, as a power loss can bring back.
#[test]
fn a_save_of_a_later_owner_than_the_owner_file_is_noticed() {
    let s = setup();
    let old = fs::read(s.file("owner")).unwrap();
    assert_eq!(s.storage.claim(s.worker, s.store).unwrap(), 2);
    save(&mut s.open(2).unwrap(), 1).unwrap();
    fs::write(s.file("owner"), old).unwrap();
    let reason = "a save has an impossible owner number";
    refuses_the_files(
        &s,
        |e| matches!(e, Error::Damaged { file, what } if *file == s.file("log") && *what == reason),
    );
}

/// Written out, so that no build changes what earlier files start with.
#[test]
fn every_file_starts_with_its_version_kind_and_ids() {
    let s = setup();
    let hex = |id: &str| {
        let digits = &id[4..];
        (0..16)
            .map(|i| u8::from_str_radix(&digits[2 * i..2 * i + 2], 16).unwrap())
            .collect::<Vec<u8>>()
    };
    let ids = [hex(&s.worker.to_string()), hex(&s.store.to_string())].concat();
    for (name, kind) in [("owner", b"OWNR"), ("pages", b"PAGE"), ("log", b"SLOG")] {
        let start = [&[1, 0, 0, 0], &kind[..], &ids].concat();
        assert!(fs::read(s.file(name)).unwrap().starts_with(&start));
    }
}

#[test]
fn every_error_says_what_is_wrong() {
    let id: StoreId = "sto_0000000000000000000000000000000a".parse().unwrap();
    let other: StoreId = "sto_0000000000000000000000000000000b".parse().unwrap();
    let file = PathBuf::from("log");
    let refused = [
        (
            Refusal::WrongStore {
                session: id,
                save: other,
            },
            format!("wrong store: the session is for {id}, the save for {other}"),
        ),
        (Refusal::Deleted, "the store is deleted".into()),
        (Refusal::NeverClaimed, "the store was never claimed".into()),
        (
            Refusal::OldOwner {
                given: 1,
                current: 2,
            },
            "wrong owner number: 1, the current one is 2".into(),
        ),
        (
            Refusal::WrongLast {
                given: 1,
                current: 2,
            },
            "wrong last save: 1, the store is at 2".into(),
        ),
        (
            Refusal::PageOutOfRange { page: 3, size: 2 },
            "page 3 is outside a database of 2 pages".into(),
        ),
    ];
    for (refusal, text) in refused {
        assert_eq!(Error::from(refusal).to_string(), text);
    }
    for (error, text) in [
        (Error::NoSuchWorker, "no such worker"),
        (Error::NoSuchStore, "no such store"),
        (Error::InUse, "the data directory is in use"),
        (
            Error::UnknownFormat {
                file: file.clone(),
                version: 7,
            },
            "log: unknown format version 7",
        ),
        (
            Error::Damaged {
                file,
                what: "why".into(),
            },
            "log: damaged: why",
        ),
        (
            Error::Broken,
            "an earlier error closed the store, it must be opened again",
        ),
        (Error::Io(std::io::Error::other("why")), "why"),
        (
            std::io::Error::from(std::io::ErrorKind::StorageFull).into(),
            "the disk is full; no confirmed save is lost: make room and open the store again",
        ),
    ] {
        assert_eq!(error.to_string(), text);
    }
    assert_eq!(
        "x".parse::<StoreId>().unwrap_err().to_string(),
        "not a valid id"
    );
}

/// Whoever knew them could save a page that looks like the start of a record.
#[test]
fn debug_text_hides_the_random_bytes_of_the_log() {
    let s = setup();
    let mut session = s.open(1).unwrap();
    save(&mut session, 1).unwrap();
    let log = fs::read(s.file("log")).unwrap();
    // Where the slot has them and, the same ones, the head of the record.
    let salt = &log[BLOCK + 20..BLOCK + 36];
    assert_eq!(*salt, log[FRONT + 44..FRONT + 60]);
    let salt = format!("{salt:?}");
    for text in [format!("{session:?}"), format!("{session:#?}")] {
        assert!(!text.contains(&salt), "{text}");
        if REMOTE {
            assert!(!text.contains("salt: "), "{text}");
            continue;
        }
        // The local session shows the slot and record.
        assert!(
            text.contains("Slot {") && text.contains("Record {"),
            "{text}"
        );
        let shown: Vec<_> = text.split("salt: ").skip(1).collect();
        assert_eq!(shown.len(), 2, "{text}");
        // Only the name of the type, and then the next field or the end.
        for shown in shown {
            let behind = shown.strip_prefix("Salt").unwrap();
            assert!(behind.starts_with([',', ' ']), "{text}");
        }
    }
    let text = format!("{:?}", s.storage);
    assert!(!text.contains(&salt), "{text}");
}

/// The host program can read the log and save a block of it as a page. A crash that
/// cuts off exactly that save then looks like damage.
#[test]
fn a_saved_copy_of_the_log_can_refuse_the_store_but_loses_nothing() {
    let s = setup();
    let mut session = s.open(1).unwrap();
    save(&mut session, 1).unwrap();
    save(&mut session, 2).unwrap();
    let log = fs::read(s.file("log")).unwrap();
    let copy: Page = log[FRONT..FRONT + BLOCK].try_into().unwrap();
    let third = Save {
        store: s.store,
        owner: 1,
        last: 2,
        size: 1,
        pages: vec![(1, &copy)],
    };
    set_hook(Some(Box::new(|op| match op {
        Op::Flush(path) if path.ends_with("log") => Answer::Fail,
        _ => Answer::Go,
    })));
    let saved = session.save(&third);
    set_hook(None);
    assert!(
        matches!(&saved, Err(Error::Io(e)) if e.to_string() == "injected fault"),
        "{saved:?}"
    );
    drop(session);
    // Of the third record, which nobody confirmed, only the page reached the disk.
    let end = FRONT + 4 * BLOCK;
    let file = fs::OpenOptions::new()
        .write(true)
        .open(s.file("log"))
        .unwrap();
    file.write_all_at(&[0; BLOCK], end as u64).unwrap();
    let what_is_wrong = "a save in the middle is not whole";
    refuses_the_files(
        &s,
        |e| matches!(e, Error::Damaged { file, what } if *file == s.file("log") && *what == what_is_wrong),
    );
    // The confirmed saves are all there: they show without the cut-off one.
    file.set_len(end as u64).unwrap();
    let session = s.open(1).unwrap();
    assert_eq!(session.last(), 2);
    assert_eq!(page(&session, 1).unwrap(), 2);
}

/// A page can hold what looks like a later record of the same store.
#[test]
fn a_page_that_imitates_a_save_does_not_count() {
    let s = three_saves();
    let mut session = s.open(1).unwrap();
    let log = fs::read(s.file("log")).unwrap();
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
    assert_eq!((session.last(), session.size()), (4, 2));
    let mut read: Page = [0; PAGE_SIZE];
    session.read(1, &mut read).unwrap();
    assert_eq!(read, [4; PAGE_SIZE]);
    session.read(2, &mut read).unwrap();
    assert_eq!(read, imitation);
}
