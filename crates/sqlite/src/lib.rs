//! SQLite on a storage session: pages are read and saved through
//! `iso4-storage`, SQLite itself opens no file.
//!
//! The first [`Database::open`] takes SQLite's own file layers out for the
//! whole process: no other user of the same SQLite can open a file afterwards.

mod functions;
mod hooks;
mod kept;
mod query;
mod rules;
mod stop;
mod vfs;

use std::ffi::c_int;
use std::fmt;
use std::sync::{Arc, OnceLock};

use iso4_storage::OpenStore;
use rusqlite::config::DbConfig;
use rusqlite::{ffi, Connection, OpenFlags};

pub use query::{BatchError, Counters, Output, QueryError, Refused, Run, Statement};
pub use rules::{MAX_MEMORY, MAX_PARAMS, MAX_SQL, MAX_VALUE};
pub use rusqlite::types::ValueRef;
pub use rusqlite::InterruptHandle;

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
#[derive(Debug)]
pub struct Database {
    connection: Connection,
    /// Behind the connection, which uses them until it is dropped.
    hooks: Arc<hooks::Hooks>,
    failure: Arc<OnceLock<vfs::Failure>>,
    kept: kept::Kept,
}

impl Database {
    /// Opens the database of `session`. From the first call on SQLite has no
    /// other file layer in this process.
    pub fn open(session: impl OpenStore + 'static) -> Result<Self, Error> {
        let failure = Arc::new(OnceLock::new());
        let file = vfs::File::new(Box::new(session), Arc::clone(&failure));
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
                hooks: hooks::Hooks::install(&connection),
                connection,
                failure,
                kept: kept::Kept::default(),
            }),
            // The connection is gone, so this is the last reference.
            Err(e) => Err(Arc::into_inner(failure)
                .and_then(OnceLock::into_inner)
                .map_or(e, |failure| Error::Storage(failure.error))),
        }
    }

    /// Runs SQL. Fails whenever storage has failed, also if SQLite reports
    /// nothing: a statement with `RETURNING` that is not read to its end saves
    /// when it is dropped, and nobody sees the error of that.
    ///
    /// If [`Database::outcome_unknown`] after an error, the commit may exist all
    /// the same.
    pub fn run<T>(
        &self,
        sql: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let done = sql(&self.connection);
        // It can have changed the schema.
        self.kept.clear(&self.connection);
        let done = done?;
        if self.failure.get().is_some() {
            return Err(storage_failed());
        }
        Ok(done)
    }

    /// Whether a commit of [`Database::query_unsaved`] waits for its save.
    pub fn is_unsaved(&self) -> bool {
        self.control(vfs::UNSAVED) == ffi::SQLITE_ROW
    }

    /// Sends the save that waits, if one does, and waits for the answer. After
    /// an error see [`Database::failure`] and [`Database::outcome_unknown`].
    pub fn save(&self) -> rusqlite::Result<()> {
        match self.control(vfs::SAVE) {
            ffi::SQLITE_OK => Ok(()),
            _ => Err(storage_failed()),
        }
    }

    /// Asks the file layer directly.
    fn control(&self, request: c_int) -> c_int {
        // SAFETY: the connection is open, the name ends with a NUL, and our file
        // layer uses no argument.
        unsafe {
            ffi::sqlite3_file_control(
                self.connection.handle(),
                c"main".as_ptr(),
                request,
                std::ptr::null_mut(),
            )
        }
    }

    /// Ends, from any thread, the statement that runs now, before its next row.
    pub fn interrupter(&self) -> InterruptHandle {
        self.connection.get_interrupt_handle()
    }

    /// A statement failed and could not be taken back, which needs memory too.
    /// What comes next would belong to it, so this database is of no more use.
    pub fn is_stuck(&self) -> bool {
        !self.connection.is_autocommit()
    }

    /// The storage failure that ended this database, if one did: SQLite only
    /// reports an I/O error. Every later read from storage and save fails too.
    pub fn failure(&self) -> Option<&iso4_storage::Error> {
        self.failure.get().map(|failure| &failure.error)
    }

    /// The failure ended a commit that may exist or not. See
    /// [`iso4_storage::LinkError::Unconfirmed`] for what opening the store again
    /// can tell.
    pub fn outcome_unknown(&self) -> bool {
        self.failure
            .get()
            .is_some_and(|failure| failure.outcome_unknown)
    }
}

fn interrupted() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(ffi::Error::new(ffi::SQLITE_INTERRUPT), None)
}

fn no_memory() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        ffi::Error::new(ffi::SQLITE_NOMEM),
        Some("out of memory".into()),
    )
}

fn storage_failed() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        ffi::Error::new(ffi::SQLITE_IOERR),
        Some("storage failed".into()),
    )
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
    rules::install(&connection);
    functions::install(&connection)?;
    stop::install(&connection);
    kept::Kept::install(&connection);
    Ok(connection)
}
