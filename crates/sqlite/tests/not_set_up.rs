//! A database is refused before SQLite is set up. One test in a process of its own: the
//! setup counts for the whole process.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

use common::{count, file_layers, TempDir};
use iso4_sqlite::{set_up, Database, Error};
use iso4_storage::Storage;

#[test]
fn opening_before_the_setup_fails_and_starts_nothing() {
    let dir = TempDir::new("not-set-up");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let owner = storage.claim(worker, store).unwrap();
    let open = || Database::open(storage.open_store(worker, store, owner).unwrap());
    let error = open().unwrap_err();
    assert!(matches!(error, Error::NotSetUp));
    assert_eq!(error.to_string(), "SQLite is not set up in this process");

    // It would fail if the opening had started SQLite.
    // SAFETY: nothing uses SQLite.
    assert_eq!(unsafe { set_up() }, Ok(()));
    assert_eq!(file_layers(), ["iso4"]);
    let db = open().unwrap();
    // SAFETY: the setup is over, so this only gives its answer again.
    assert_eq!(unsafe { set_up() }, Ok(()));
    assert_eq!(count(&db, "SELECT count(*) FROM sqlite_schema"), 0);
}
