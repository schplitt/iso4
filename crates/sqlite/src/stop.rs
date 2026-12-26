//! Ends SQL that runs too long. Whoever starts a statement gives a check. It is
//! asked every few steps, before a page is read, and whenever SQLite wants
//! memory: a step without that is short, or one of [`crate::functions`].
//! Whoever ends a run can also use [`crate::Database::interrupter`], which
//! SQLite looks at for every row.

use std::cell::Cell;
use std::ffi::{c_int, c_void};
use std::marker::PhantomData;
use std::ptr;
use std::sync::OnceLock;

use rusqlite::{ffi, Connection};

/// Steps between two checks. One can copy a value of 2 MB, so not many more.
const STEPS: c_int = 100;

type Check<'a> = dyn Fn() -> bool + 'a;

thread_local! {
    static CHECK: Cell<Option<*const Check<'static>>> = const { Cell::new(None) };
    /// The running statement was told to stop.
    static TOLD: Cell<bool> = const { Cell::new(false) };
    /// SQLite asks for memory it can do without: it would go on after a stop.
    static OPTIONAL: Cell<u32> = const { Cell::new(0) };
}

/// Lets `check` stop the SQL of this thread until dropped.
pub struct Stop<'a>(PhantomData<&'a Check<'a>>);

impl<'a> Stop<'a> {
    pub fn set(check: &'a Check<'a>) -> Self {
        // SAFETY: only the lifetime changes. Dropping the guard, which borrows
        // the check, takes the pointer away; it is never leaked in this crate.
        let check =
            unsafe { std::mem::transmute::<*const Check<'a>, *const Check<'static>>(check) };
        CHECK.set(Some(check));
        TOLD.set(false);
        Self(PhantomData)
    }
}

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        end();
    }
}

/// From here on nothing is stopped, so that a rollback always works.
pub fn end() {
    CHECK.set(None);
}

pub fn install(connection: &Connection) {
    // SAFETY: the handle is open, and the handler uses no data.
    unsafe {
        ffi::sqlite3_progress_handler(connection.handle(), STEPS, Some(progress), ptr::null_mut());
    }
}

pub fn must_stop() -> bool {
    // SAFETY: `Stop` keeps the check alive as long as the pointer is set.
    let stop = CHECK.get().is_some_and(|check| unsafe { (*check)() });
    if stop {
        TOLD.set(true);
    }
    stop
}

/// True once per statement at most: what SQLite reads or allocates after it was
/// told to stop belongs to the rollback.
pub fn must_stop_now() -> bool {
    !TOLD.get() && must_stop()
}

/// SQLite was told to stop since the last [`Stop::set`].
pub fn told() -> bool {
    TOLD.get()
}

type Allocate = unsafe extern "C" fn(c_int) -> *mut c_void;
type Reallocate = unsafe extern "C" fn(*mut c_void, c_int) -> *mut c_void;

/// SQLite's own.
static MEMORY: OnceLock<(Allocate, Reallocate)> = OnceLock::new();

/// Lets a stop refuse memory. Only before SQLite is used for the first time in
/// this process.
pub fn hook_memory() -> c_int {
    // SAFETY: plain numbers and nullable pointers, for which zeros are valid.
    let mut methods: ffi::sqlite3_mem_methods = unsafe { std::mem::zeroed() };
    // SAFETY: SQLite fills the methods it uses otherwise, and copies ours.
    unsafe {
        let rc = ffi::sqlite3_config(ffi::SQLITE_CONFIG_GETMALLOC, &raw mut methods);
        if rc != ffi::SQLITE_OK {
            return rc;
        }
        let (Some(own), Some(own_again)) = (methods.xMalloc, methods.xRealloc) else {
            return ffi::SQLITE_ERROR;
        };
        MEMORY.get_or_init(|| (own, own_again));
        let ours = ffi::sqlite3_mem_methods {
            xMalloc: Some(allocate),
            xRealloc: Some(reallocate),
            ..methods
        };
        // It has no other way to learn this. `no_stop_gets_lost` fails without.
        ffi::sqlite3_test_control(
            ffi::SQLITE_TESTCTRL_BENIGN_MALLOC_HOOKS,
            optional as unsafe extern "C" fn(),
            needed as unsafe extern "C" fn(),
        );
        ffi::sqlite3_config(ffi::SQLITE_CONFIG_MALLOC, &raw const ours)
    }
}

unsafe extern "C" fn optional() {
    OPTIONAL.set(OPTIONAL.get() + 1);
}

unsafe extern "C" fn needed() {
    OPTIONAL.set(OPTIONAL.get().saturating_sub(1));
}

fn refuse() -> bool {
    OPTIONAL.get() == 0 && must_stop_now()
}

unsafe extern "C" fn allocate(bytes: c_int) -> *mut c_void {
    match MEMORY.get() {
        // SAFETY: SQLite calls its own function through ours.
        Some((own, _)) if !refuse() => unsafe { own(bytes) },
        _ => ptr::null_mut(),
    }
}

unsafe extern "C" fn reallocate(memory: *mut c_void, bytes: c_int) -> *mut c_void {
    match MEMORY.get() {
        // SAFETY: as above.
        Some((_, own)) if !refuse() => unsafe { own(memory, bytes) },
        _ => ptr::null_mut(),
    }
}

unsafe extern "C" fn progress(_: *mut c_void) -> c_int {
    must_stop().into()
}
