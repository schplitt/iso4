//! A test file of its own: the working directory belongs to the whole process.

use std::fs;
use std::path::Path;

use iso4_storage::{Error, Storage};

#[test]
fn a_relative_root_stays_where_it_was_opened() {
    let dir =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("relative-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for name in ["a", "b"] {
        fs::create_dir_all(dir.join(name)).unwrap();
    }

    std::env::set_current_dir(dir.join("a")).unwrap();
    let a = Storage::open(Path::new(".")).unwrap();
    std::env::set_current_dir(dir.join("b")).unwrap();
    let b = Storage::open(Path::new(".")).unwrap();
    let worker = b.create_worker().unwrap();
    let store = b.create_store(worker).unwrap();
    assert_eq!(b.claim(worker, store).unwrap(), 1);

    // The store is in `b`, which only the second one has locked.
    assert!(matches!(a.claim(worker, store), Err(Error::NoSuchStore)));
    assert!(b.open_store(worker, store, 1).is_ok());

    drop((a, b));
    std::env::set_current_dir(env!("CARGO_TARGET_TMPDIR")).unwrap();
    fs::remove_dir_all(&dir).unwrap();
}
