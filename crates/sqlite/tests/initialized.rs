//! SQLite already runs when it is to be set up. One test in a process of its own: the
//! setup counts for the whole process.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

use common::{file_layers, TempDir};
use iso4_sqlite::{set_up, Database, Error, SetupError};
use iso4_storage::Storage;
use rusqlite::{ffi, Connection, OpenFlags};

#[test]
fn a_setup_while_sqlite_runs_keeps_file_layers_and_names_and_fails_for_good() {
    let dir = TempDir::new("initialized");
    // Without `SQLITE_OPEN_URI`, so that only the setting of the process allows such names.
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE;
    let ordinary = Connection::open_with_flags(dir.0.join("ordinary.db"), flags).unwrap();
    let works = || {
        // A name with parameters, which the setup would turn off. Taken as a plain name it
        // lies in a folder that is not there.
        ordinary.execute_batch(
            "CREATE TABLE IF NOT EXISTS t (x);
             ATTACH 'file:none/m?mode=memory' AS m; DETACH m",
        )
    };
    works().unwrap();
    let before = file_layers();
    assert!(before.len() > 1, "{before:?}");

    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let owner = storage.claim(worker, store).unwrap();
    let refused = || {
        // SAFETY: nothing uses SQLite while this runs.
        assert_eq!(unsafe { set_up() }, Err(SetupError::AlreadyInUse));
        let session = storage.open_store(worker, store, owner).unwrap();
        let error = Database::open(session).unwrap_err();
        assert!(matches!(error, Error::Setup(SetupError::AlreadyInUse)));
        let text = "SQLite is already in use in this process";
        assert_eq!(error.to_string(), text);
    };
    refused();
    assert_eq!(file_layers(), before);
    works().unwrap();

    drop(ordinary);
    // SAFETY: nothing uses SQLite now.
    assert_eq!(unsafe { ffi::sqlite3_shutdown() }, ffi::SQLITE_OK);
    refused();
}
