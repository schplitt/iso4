//! Makes SQLite ready for this crate, once per process.

use std::ffi::{c_char, c_int, c_void};
use std::fmt;
use std::ptr;
use std::sync::OnceLock;

use rusqlite::ffi;

use crate::vfs;

/// Empty until the setup has ended, also while it runs.
static RESULT: OnceLock<Result<(), SetupError>> = OnceLock::new();

/// Why SQLite is not ready.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupError {
    /// Other code in this process started SQLite and did not shut it down. None of its
    /// settings or file layers was changed.
    AlreadyInUse,
    /// SQLite refused this step with this code. Earlier steps stay done.
    Failed { step: &'static str, code: i32 },
}

impl fmt::Display for SetupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyInUse => f.write_str("SQLite is already in use in this process"),
            Self::Failed { step, code } => {
                write!(f, "SQLite could not be set up: {step}: code {code}")
            }
        }
    }
}

impl std::error::Error for SetupError {}

/// Sets SQLite up for this crate: its settings for the whole process, then its start,
/// then our file layer in the place of all others, so that SQLite opens no database,
/// journal or temporary file itself.
///
/// Only the first call does this. Calls at the same time wait for it, and every call
/// gives its answer. A setup that failed cannot be tried again in this process.
///
/// # Safety
///
/// SQLite belongs to this crate in the whole process, through any binding. This includes
/// other libraries that call the same SQLite:
///
/// - While the first call runs, no other thread calls SQLite in any way.
/// - If SQLite was used before, that use is over. If it was not shut down, this fails and
///   changes no setting or file layer, but SQLite may call the log function of that use.
///   If it was shut down, its connections were closed and its memory given back before.
///   Some settings of that use can stay in force: functions and memory they
///   name stay valid, also for calls from several threads, and none of them may break
///   what this crate relies on.
/// - After success only this crate uses SQLite: nobody shuts it down, registers a file
///   layer or changes its settings.
/// - After [`SetupError::AlreadyInUse`] the earlier user may use it again. After any other
///   error nobody uses SQLite in this process any more, as some settings may be changed.
pub unsafe fn set_up() -> Result<(), SetupError> {
    // SAFETY: the caller promises what `run` needs.
    *RESULT.get_or_init(|| unsafe { run() })
}

/// The answer of [`set_up`], or `None` before it has one.
pub fn result() -> Option<Result<(), SetupError>> {
    RESULT.get().copied()
}

/// # Safety
/// As for [`set_up`]; runs once.
unsafe fn run() -> Result<(), SetupError> {
    // SAFETY: by contract nothing else uses SQLite now.
    unsafe {
        configure()?;
        check("start", ffi::sqlite3_initialize())?;
        vfs::register_alone()
    }
}

pub fn check(step: &'static str, code: c_int) -> Result<(), SetupError> {
    match code {
        ffi::SQLITE_OK => Ok(()),
        code => Err(SetupError::Failed { step, code }),
    }
}

/// Sets the settings for the whole process that this crate relies on and can set itself,
/// also where they are SQLite's default: a shutdown keeps some of what an
/// earlier user has set.
///
/// # Safety
/// No other thread uses SQLite.
unsafe fn configure() -> Result<(), SetupError> {
    type Log = unsafe extern "C" fn(*mut c_void, c_int, *const c_char);

    // Names with parameters could open an in-memory database that several connections
    // share. The first setting, as it also tells whether SQLite runs.
    // SAFETY: takes one int.
    let code = unsafe { ffi::sqlite3_config(ffi::SQLITE_CONFIG_URI, 0 as c_int) };
    if code == ffi::SQLITE_MISUSE {
        return Err(SetupError::AlreadyInUse);
    }
    check("names with parameters", code)?;

    // Without functions SQLite takes its own. An earlier single thread mode would leave
    // locks that lock nothing.
    // SAFETY: a struct of nullable functions; all zero is all of them null.
    let mut locks: ffi::sqlite3_mutex_methods = unsafe { std::mem::zeroed() };
    // SAFETY: takes a pointer to the functions, which SQLite copies.
    let code = unsafe { ffi::sqlite3_config(ffi::SQLITE_CONFIG_MUTEX, &raw mut locks) };
    check("locks", code)?;
    // SAFETY: takes nothing.
    let code = unsafe { ffi::sqlite3_config(ffi::SQLITE_CONFIG_SERIALIZED) };
    check("thread mode", code)?;

    // SAFETY: a struct of a number, a pointer and nullable functions; all may be zero.
    let mut cache: ffi::sqlite3_pcache_methods2 = unsafe { std::mem::zeroed() };
    // SAFETY: takes a pointer to the functions, which SQLite copies.
    let code = unsafe { ffi::sqlite3_config(ffi::SQLITE_CONFIG_PCACHE2, &raw mut cache) };
    check("page cache", code)?;
    // No memory of an earlier user, and SQLite's default of asking for
    // up to 20 pages at once.
    // SAFETY: takes a pointer, which may be null, and two ints.
    let code = unsafe {
        ffi::sqlite3_config(
            ffi::SQLITE_CONFIG_PAGECACHE,
            ptr::null_mut::<c_void>(),
            0 as c_int,
            20 as c_int,
        )
    };
    check("memory of the page cache", code)?;
    // SAFETY: takes one int.
    let code = unsafe { ffi::sqlite3_config(ffi::SQLITE_CONFIG_MEMSTATUS, 1 as c_int) };
    check("memory count", code)?;
    // SAFETY: takes a function and a pointer for it, both may be null.
    let code = unsafe {
        ffi::sqlite3_config(
            ffi::SQLITE_CONFIG_LOG,
            None::<Log>,
            ptr::null_mut::<c_void>(),
        )
    };
    check("log", code)?;
    // SAFETY: takes one int; no database is open.
    let code = unsafe { ffi::sqlite3_enable_shared_cache(0) };
    check("shared cache", code)
}
