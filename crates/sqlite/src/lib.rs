//! SQLite on a storage session: pages are read and saved through
//! `iso4-storage`, SQLite itself opens no database, journal or temporary file.
//!
//! [`set_up`] comes first, once per process: it makes SQLite ready for this crate, and
//! says what the rest of the process must not do with SQLite. Until it has succeeded,
//! [`Database::open`] fails.

mod setup;
mod vfs;

use std::ffi::{c_char, c_int, c_void, CStr};
use std::fmt;
use std::ptr;
use std::sync::{Arc, OnceLock};

use iso4_storage::OpenStore;
use rusqlite::config::DbConfig;
use rusqlite::{ffi, Connection, OpenFlags};

pub use setup::{set_up, SetupError};

#[derive(Debug)]
pub enum Error {
    /// [`set_up`] was not called in this process, or has not ended yet.
    NotSetUp,
    /// [`set_up`] failed with this error.
    Setup(SetupError),
    Storage(iso4_storage::Error),
    Sqlite(rusqlite::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSetUp => f.write_str("SQLite is not set up in this process"),
            Self::Setup(e) => e.fmt(f),
            Self::Storage(e) => e.fmt(f),
            Self::Sqlite(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

/// An open database.
///
/// A statement that returns rows while it writes, as with `RETURNING`, can look
/// successful although its commit failed, if it is not stepped to its end: when its rows
/// are dropped, `rusqlite` drops the error too. [`Database::failure`] knows storage
/// errors, no others.
#[derive(Debug)]
pub struct Database {
    #[cfg_attr(
        not(feature = "connection"),
        expect(dead_code, reason = "only held open; the calls on it do not exist yet")
    )]
    connection: Connection,
    failure: Arc<OnceLock<iso4_storage::Error>>,
}

impl Database {
    /// Opens the database of `session`. Only after [`set_up`] has succeeded; it never
    /// sets anything up itself.
    pub fn open(session: impl OpenStore + 'static) -> Result<Self, Error> {
        match setup::result() {
            None => return Err(Error::NotSetUp),
            Some(Err(e)) => return Err(Error::Setup(e)),
            Some(Ok(())) => {}
        }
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
                connection,
                failure,
            }),
            // The connection is gone, so this is the last reference.
            Err(e) => Err(Arc::into_inner(failure)
                .and_then(OnceLock::into_inner)
                .map_or(e, Error::Storage)),
        }
    }

    #[cfg(feature = "connection")]
    /// Runs SQL. Fails whenever storage has failed, also if SQLite reports
    /// nothing: a statement with `RETURNING` that is not read to its end saves
    /// when it is dropped, and nobody sees the error of that.
    ///
    /// If [`Database::failure`] is set after an error, the commit may exist all
    /// the same.
    pub fn run<T>(
        &self,
        sql: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let done = sql(&self.connection)?;
        if self.failure.get().is_some() {
            return Err(rusqlite::Error::SqliteFailure(
                ffi::Error::new(ffi::SQLITE_IOERR),
                Some("storage failed".into()),
            ));
        }
        Ok(done)
    }

    /// The storage failure that ended this database, if one did: SQLite only
    /// reports an I/O error. Every later read from storage and save fails too.
    pub fn failure(&self) -> Option<&iso4_storage::Error> {
        self.failure.get()
    }

    /// Meant for tests, behind the feature `connection`: whoever has it can take the
    /// checks off.
    #[cfg(feature = "connection")]
    pub fn connection(&self) -> &Connection {
        &self.connection
    }
}

/// Mapped files need no setting: the file layer does not offer them.
fn configure(connection: Connection) -> rusqlite::Result<Connection> {
    // First, so that no statement runs without it.
    // SAFETY: the connection is open, and `authorize` takes no data.
    let code = unsafe {
        ffi::sqlite3_set_authorizer(connection.handle(), Some(authorize), ptr::null_mut())
    };
    if code != ffi::SQLITE_OK {
        return Err(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None));
    }
    // Keeps SQL from turning the journal off: ROLLBACK could then not take back
    // pages SQLite wrote early, and the next commit would store them.
    // The file layer refuses WAL mode.
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    connection.execute_batch(
        "PRAGMA locking_mode=EXCLUSIVE;
         PRAGMA journal_mode=MEMORY;
         PRAGMA temp_store=MEMORY;
         PRAGMA cache_spill=OFF;",
    )?;
    Ok(connection)
}

/// PRAGMAs that set or show something for all databases of the process.
const DENIED_PRAGMAS: [&CStr; 4] = [
    c"soft_heap_limit",
    c"hard_heap_limit",
    c"temp_store_directory",
    c"data_store_directory",
];

/// `sqlite_log` writes to the log of the process, `fts3_tokenizer` takes and gives
/// addresses of native code.
const DENIED_FUNCTIONS: [&CStr; 2] = [c"sqlite_log", c"fts3_tokenizer"];

/// SQLite asks this while it compiles a statement, also one inside a view or a trigger.
/// A connection has room for one such function: more rules belong in here, after these.
unsafe extern "C" fn authorize(
    _: *mut c_void,
    action: c_int,
    first: *const c_char,
    second: *const c_char,
    _: *const c_char,
    _: *const c_char,
) -> c_int {
    let (name, denied) = match action {
        ffi::SQLITE_PRAGMA => (first, &DENIED_PRAGMAS[..]),
        ffi::SQLITE_FUNCTION => (second, &DENIED_FUNCTIONS[..]),
        _ => return ffi::SQLITE_OK,
    };
    if name.is_null() {
        return ffi::SQLITE_DENY;
    }
    // SAFETY: not null, and SQLite passes a string that ends with a zero.
    let name = unsafe { CStr::from_ptr(name) }.to_bytes();
    if denied
        .iter()
        .any(|d| d.to_bytes().eq_ignore_ascii_case(name))
    {
        return ffi::SQLITE_DENY;
    }
    ffi::SQLITE_OK
}
