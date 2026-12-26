//! SQLite on a storage session: pages are read and saved through
//! `iso4-storage`, SQLite itself opens no file.
//!
//! The first [`Database::open`] takes SQLite's own file layers out for the
//! whole process: no other user of the same SQLite can open a file afterwards.

mod vfs;

use std::fmt;
use std::sync::{Arc, OnceLock};

use iso4_storage::Session;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};

#[derive(Debug)]
pub enum Error {
    Storage(iso4_storage::Error),
    Sqlite(rusqlite::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(e) => e.fmt(f),
            Self::Sqlite(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

/// An open database.
///
/// A statement with `RETURNING` that is not stepped to its end can look
/// successful although its save failed. Step it to the end, or check
/// [`Database::failure`] once the statement is reset or dropped.
#[derive(Debug)]
pub struct Database {
    pub connection: Connection,
    failure: Arc<OnceLock<iso4_storage::Error>>,
}

impl Database {
    /// Opens the database of `session`. From the first call on SQLite has no
    /// other file layer in this process.
    pub fn open(session: Session) -> Result<Self, Error> {
        let failure = Arc::new(OnceLock::new());
        let file = vfs::File::new(session, Arc::clone(&failure));
        let opened = vfs::with_file(file, || {
            Connection::open_with_flags_and_vfs(
                "main",
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                vfs::NAME,
            )
        })
        .and_then(configure)
        .map_err(Error::Sqlite);
        match opened {
            Ok(connection) => Ok(Self {
                connection,
                failure,
            }),
            // The connection is gone, so this is the last reference.
            Err(e) => Err(Arc::into_inner(failure)
                .and_then(OnceLock::into_inner)
                .map_or(e, Error::Storage)),
        }
    }

    /// The storage failure that ended this database, if one did: SQLite only
    /// reports an I/O error. Every later read from storage and save fails too.
    pub fn failure(&self) -> Option<&iso4_storage::Error> {
        self.failure.get()
    }
}

/// Mapped files need no setting: the file layer does not offer them.
fn configure(connection: Connection) -> rusqlite::Result<Connection> {
    // Keeps SQL from turning the journal off: ROLLBACK could then not take back
    // pages SQLite wrote early, and the next commit would store them.
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    connection.execute_batch(
        "PRAGMA locking_mode=EXCLUSIVE;
         PRAGMA journal_mode=MEMORY;
         PRAGMA temp_store=MEMORY;
         PRAGMA cache_spill=OFF;",
    )?;
    Ok(connection)
}
