//! SQLite cannot start. One test in a process of its own: the setup counts for the whole
//! process.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

use std::ffi::{c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

use common::TempDir;
use iso4_sqlite::{set_up, Database, Error, SetupError};
use iso4_storage::{Session, Storage};
use rusqlite::ffi;

static SESSION: Mutex<Option<Session>> = Mutex::new(None);
static OPENED: Mutex<Option<Error>> = Mutex::new(None);
static ASKED: AtomicU32 = AtomicU32::new(0);

unsafe extern "C" fn no_memory(_: c_int) -> *mut c_void {
    ASKED.fetch_add(1, Ordering::Relaxed);
    if let Some(session) = SESSION.lock().unwrap().take() {
        *OPENED.lock().unwrap() = Database::open(session).err();
    }
    ptr::null_mut()
}
unsafe extern "C" fn free(_: *mut c_void) {}
unsafe extern "C" fn no_more(_: *mut c_void, _: c_int) -> *mut c_void {
    ptr::null_mut()
}
unsafe extern "C" fn size(_: *mut c_void) -> c_int {
    0
}
unsafe extern "C" fn round_up(n: c_int) -> c_int {
    n
}
unsafe extern "C" fn init(_: *mut c_void) -> c_int {
    ffi::SQLITE_OK
}

#[test]
fn a_failed_start_is_named_and_final() {
    let mut memory = ffi::sqlite3_mem_methods {
        xMalloc: Some(no_memory),
        xFree: Some(free),
        xRealloc: Some(no_more),
        xSize: Some(size),
        xRoundup: Some(round_up),
        xInit: Some(init),
        xShutdown: Some(free),
        pAppData: ptr::null_mut(),
    };
    // SAFETY: nothing uses SQLite yet; it copies the functions.
    let code = unsafe { ffi::sqlite3_config(ffi::SQLITE_CONFIG_MALLOC, &raw mut memory) };
    assert_eq!(code, ffi::SQLITE_OK);

    let dir = TempDir::new("no-start");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let owner = storage.claim(worker, store).unwrap();
    let session = || storage.open_store(worker, store, owner).unwrap();
    *SESSION.lock().unwrap() = Some(session());

    let failed = SetupError::Failed {
        step: "start",
        code: ffi::SQLITE_NOMEM,
    };
    for again in [false, true] {
        // SAFETY: nothing uses SQLite.
        assert_eq!(unsafe { set_up() }, Err(failed));
        // The second one asks for no memory.
        assert_eq!(ASKED.swap(0, Ordering::Relaxed) == 0, again);
        let error = Database::open(session()).unwrap_err();
        assert!(matches!(error, Error::Setup(e) if e == failed), "{error}");
        let text = "SQLite could not be set up: start: code 7";
        assert_eq!(error.to_string(), text);
    }
    let during = OPENED.lock().unwrap().take();
    assert!(matches!(during, Some(Error::NotSetUp)), "{during:?}");
}
