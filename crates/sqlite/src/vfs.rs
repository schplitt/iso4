//! SQLite's file layer (VFS) over a storage session. The only file it opens is
//! the database handed over by [`with_file`]; there are no journal, temporary
//! or attached files. Writes stay here until SQLite commits, then leave as one
//! save: at once, or with [`Later`] when [`SAVE`] asks for it.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use iso4_storage::{Error, LinkError, OpenStore, Page, Save, PAGE_SIZE};
use rusqlite::ffi;

use crate::rules::MAX_MEMORY;
use crate::stop;

pub const NAME: &CStr = c"iso4";

/// Our own requests to an open file, for `sqlite3_file_control`. SQL has no way
/// to make them.
///
/// Sends the save that waits, if one does.
pub const SAVE: c_int = 0x6973_6f34;
/// `SQLITE_ROW` if a save waits.
pub const UNSAVED: c_int = SAVE + 1;
/// Drops the save that waits, and the file fails from then on.
pub const DISCARD: c_int = SAVE + 2;

/// The Unix epoch as SQLite counts time: milliseconds of the Julian day.
const EPOCH_JULIAN_MS: i64 = 210_866_760_000_000;

/// Where page 1 names the page size, big-endian, and says twice whether the
/// database has a WAL file. With any other value stored, this file layer could
/// not open the database again.
const SETTINGS: std::ops::Range<usize> = 16..20;

thread_local! {
    /// The file the next open on this thread gets. SQLite opens the main
    /// database inside `sqlite3_open_v2`, so any later open finds nothing.
    static HANDOVER: Cell<Option<Box<File>>> = const { Cell::new(None) };

    /// What SQL on this thread sees as now, in Unix milliseconds; without it,
    /// the system's clock.
    static NOW: Cell<Option<i64>> = const { Cell::new(None) };

    /// A commit on this thread does not save by itself.
    static LATER: Cell<bool> = const { Cell::new(false) };
}

/// Until dropped, what this thread commits waits for [`SAVE`].
pub struct Later(());

impl Later {
    pub fn set() -> Self {
        LATER.set(true);
        Self(())
    }
}

impl Drop for Later {
    fn drop(&mut self) {
        LATER.set(false);
    }
}

/// Stops SQL's clock on this thread until dropped.
pub struct Clock(());

impl Clock {
    pub fn set(now_ms: i64) -> Self {
        NOW.set(Some(now_ms));
        Self(())
    }
}

impl Drop for Clock {
    fn drop(&mut self) {
        NOW.set(None);
    }
}

/// Runs `open`, whose first database is `file`.
pub fn with_file<T>(file: File, open: impl FnOnce() -> rusqlite::Result<T>) -> rusqlite::Result<T> {
    static REGISTERED: OnceLock<c_int> = OnceLock::new();
    let rc = *REGISTERED.get_or_init(register);
    if rc != ffi::SQLITE_OK {
        return Err(rusqlite::Error::SqliteFailure(ffi::Error::new(rc), None));
    }
    HANDOVER.set(Some(Box::new(file)));
    let opened = open();
    HANDOVER.set(None);
    opened
}

/// Makes this file layer the only one in the process, so that no SQL, such as
/// `ATTACH 'file:x?vfs=unix'`, reaches one that opens real files.
fn register() -> c_int {
    let rc = stop::hook_memory();
    if rc != ffi::SQLITE_OK {
        return rc;
    }
    let vfs = Box::leak(Box::new(ffi::sqlite3_vfs {
        iVersion: 2,
        szOsFile: size_of::<Handle>() as c_int,
        mxPathname: 512,
        pNext: ptr::null_mut(),
        zName: NAME.as_ptr(),
        pAppData: ptr::null_mut(),
        xOpen: Some(open),
        xDelete: Some(delete),
        xAccess: Some(access),
        xFullPathname: Some(full_pathname),
        xDlOpen: Some(dl_open),
        xDlError: Some(dl_error),
        xDlSym: None,
        xDlClose: None,
        xRandomness: Some(randomness),
        xSleep: Some(sleep),
        // SQLite calls the i64 variant from version 2 on.
        xCurrentTime: None,
        xGetLastError: None,
        xCurrentTimeInt64: Some(current_time),
        xSetSystemCall: None,
        xGetSystemCall: None,
        xNextSystemCall: None,
    }));
    // SAFETY: takes a number.
    unsafe { ffi::sqlite3_hard_heap_limit64(MAX_MEMORY) };
    // SAFETY: find initialises SQLite and returns registered file layers, which
    // live as long as the process; ours is leaked and fully set.
    unsafe {
        loop {
            let other = ffi::sqlite3_vfs_find(ptr::null());
            if other.is_null() {
                break;
            }
            let rc = ffi::sqlite3_vfs_unregister(other);
            if rc != ffi::SQLITE_OK {
                return rc;
            }
        }
        ffi::sqlite3_vfs_register(vfs, 1)
    }
}

/// What SQLite allocates per open file; `base` comes first by contract.
#[repr(C)]
struct Handle {
    base: ffi::sqlite3_file,
    file: *mut File,
}

/// The open database: the stored pages and, on top, what SQLite wrote since
/// the last save.
pub struct File {
    session: Box<dyn OpenStore>,
    /// The last save and the size it left, in pages.
    last: u64,
    stored: u32,
    size: u32,
    written: BTreeMap<u32, Box<Page>>,
    /// What was written is committed but not saved.
    unsaved: bool,
    /// The first storage failure. Nothing is read or saved after it.
    failure: Arc<OnceLock<Failure>>,
}

#[derive(Debug)]
pub struct Failure {
    pub error: Error,
    /// It ended a save, which may exist or not.
    pub outcome_unknown: bool,
}

/// A connection may move to another thread, and its file with it.
const _: () = {
    const fn moves_between_threads<T: Send>() {}
    moves_between_threads::<File>();
};

impl File {
    pub fn new(session: Box<dyn OpenStore>, failure: Arc<OnceLock<Failure>>) -> Self {
        Self {
            last: session.last(),
            stored: session.size(),
            size: session.size(),
            session,
            written: BTreeMap::new(),
            unsaved: false,
            failure,
        }
    }

    fn fail(&self, error: Error, outcome_unknown: bool) {
        // A second failure changes nothing: the first one is the reason.
        let _ = self.failure.set(Failure {
            error,
            outcome_unknown,
        });
    }

    /// Reads `out` at `offset`, which SQLite keeps inside one page.
    fn read(&self, offset: i64, out: &mut [u8]) -> c_int {
        let Some((page, at)) = locate(offset) else {
            return ffi::SQLITE_IOERR_READ;
        };
        let end = at + out.len();
        if end > PAGE_SIZE || self.failure.get().is_some() {
            return ffi::SQLITE_IOERR_READ;
        }
        if page > self.size {
            out.fill(0);
            return ffi::SQLITE_IOERR_SHORT_READ;
        }
        if let Some(written) = self.written.get(&page) {
            out.copy_from_slice(&written[at..end]);
            return ffi::SQLITE_OK;
        }
        if page > self.stored {
            out.fill(0);
            return ffi::SQLITE_OK;
        }
        // One step can read the whole database, such as DROP TABLE.
        if stop::must_stop_now() {
            return ffi::SQLITE_INTERRUPT;
        }
        let read = match <&mut Page>::try_from(&mut *out) {
            Ok(whole) => self.session.read(page, whole),
            Err(_) => {
                let mut whole = [0; PAGE_SIZE];
                self.session
                    .read(page, &mut whole)
                    .map(|()| out.copy_from_slice(&whole[at..end]))
            }
        };
        match read {
            Ok(()) => ffi::SQLITE_OK,
            Err(e) => {
                self.fail(e, false);
                ffi::SQLITE_IOERR_READ
            }
        }
    }

    /// Takes one whole page. A change to another page size or to a WAL file is
    /// refused, which makes SQLite roll it back.
    fn write(&mut self, offset: i64, data: &[u8]) -> c_int {
        let (Some((page, 0)), Ok(data)) = (locate(offset), Page::try_from(data)) else {
            return self.refuse_write();
        };
        if page == 1 && data[SETTINGS] != [0x10, 0, 1, 1] {
            return self.refuse_write();
        }
        self.written.insert(page, Box::new(data));
        self.size = self.size.max(page);
        ffi::SQLITE_OK
    }

    /// Forgets the transaction's writes: without a journal, SQLite would leave
    /// them for the next save.
    fn refuse_write(&mut self) -> c_int {
        self.written.clear();
        self.size = self.stored;
        ffi::SQLITE_IOERR_WRITE
    }

    fn truncate(&mut self, bytes: i64) -> c_int {
        let Ok(size) = u32::try_from(bytes / PAGE_SIZE as i64) else {
            return ffi::SQLITE_IOERR_TRUNCATE;
        };
        self.size = size;
        self.written.retain(|page, _| *page <= size);
        ffi::SQLITE_OK
    }

    /// SQLite is done with a transaction.
    fn commit(&mut self) -> c_int {
        if !LATER.get() {
            return self.save();
        }
        if self.failure.get().is_some() {
            return ffi::SQLITE_IOERR_FSYNC;
        }
        // For SQLite it is committed, so nothing may end the statement now.
        stop::end();
        self.unsaved = !self.written.is_empty() || self.size != self.stored;
        ffi::SQLITE_OK
    }

    /// SQLite's cache is ahead of storage after it.
    fn discard(&mut self) {
        self.unsaved = false;
        self.written.clear();
        self.fail(Error::Broken, false);
    }

    /// Sends what was written as one save.
    fn save(&mut self) -> c_int {
        self.unsaved = false;
        if self.failure.get().is_some() {
            return ffi::SQLITE_IOERR_FSYNC;
        }
        if self.written.is_empty() && self.size == self.stored {
            return ffi::SQLITE_OK;
        }
        let saved = self.session.save(&Save {
            store: self.session.store(),
            owner: self.session.owner(),
            last: self.last,
            size: self.size,
            pages: self
                .written
                .iter()
                .map(|(no, page)| (*no, &**page))
                .collect(),
        });
        match saved {
            Ok(number) => {
                self.last = number;
                self.stored = self.size;
                self.written.clear();
                ffi::SQLITE_OK
            }
            Err(e) => {
                let unknown =
                    matches!(e, Error::Io(_) | Error::Link(LinkError::Unconfirmed { .. }));
                self.fail(e, unknown);
                ffi::SQLITE_IOERR_FSYNC
            }
        }
    }
}

/// The page number, from 1, and the place in the page of a file offset.
fn locate(offset: i64) -> Option<(u32, usize)> {
    let offset = u64::try_from(offset).ok()?;
    let page = u32::try_from(offset / PAGE_SIZE as u64 + 1).ok()?;
    Some((page, (offset % PAGE_SIZE as u64) as usize))
}

/// Version 1 has no mapped files and no shared memory for a WAL.
static METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 1,
    xClose: Some(close),
    xRead: Some(read),
    xWrite: Some(write),
    xTruncate: Some(truncate),
    xSync: Some(sync),
    xFileSize: Some(file_size),
    xLock: Some(lock),
    xUnlock: Some(lock),
    xCheckReservedLock: Some(check_reserved_lock),
    xFileControl: Some(file_control),
    xSectorSize: Some(sector_size),
    xDeviceCharacteristics: Some(device_characteristics),
    xShmMap: None,
    xShmLock: None,
    xShmBarrier: None,
    xShmUnmap: None,
    xFetch: None,
    xUnfetch: None,
};

unsafe extern "C" fn open(
    _: *mut ffi::sqlite3_vfs,
    _: *const c_char,
    handle: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    let handle = handle.cast::<Handle>();
    // SAFETY: SQLite passes szOsFile writable bytes. Without methods it does
    // not call close.
    unsafe { (*handle).base.pMethods = ptr::null() };
    if flags & ffi::SQLITE_OPEN_MAIN_DB == 0 {
        return ffi::SQLITE_CANTOPEN;
    }
    let Ok(Some(file)) = HANDOVER.try_with(Cell::take) else {
        return ffi::SQLITE_CANTOPEN;
    };
    // SAFETY: as above; out_flags is null or writable.
    unsafe {
        (*handle).file = Box::into_raw(file);
        (*handle).base.pMethods = &METHODS;
        if !out_flags.is_null() {
            *out_flags = flags;
        }
    }
    ffi::SQLITE_OK
}

/// # Safety
/// `handle` comes from a successful [`open`], is not closed, and no other
/// reference to its file is live: SQLite calls one method at a time.
unsafe fn file<'a>(handle: *mut ffi::sqlite3_file) -> &'a mut File {
    // SAFETY: by contract, `file` is the box `open` leaked.
    unsafe { &mut *(*handle.cast::<Handle>()).file }
}

unsafe extern "C" fn close(handle: *mut ffi::sqlite3_file) -> c_int {
    // SAFETY: SQLite closes a file once and does not use it afterwards.
    drop(unsafe { Box::from_raw((*handle.cast::<Handle>()).file) });
    ffi::SQLITE_OK
}

unsafe extern "C" fn read(
    handle: *mut ffi::sqlite3_file,
    out: *mut c_void,
    len: c_int,
    offset: i64,
) -> c_int {
    // SAFETY: SQLite passes an open file and len writable bytes.
    unsafe {
        let out = std::slice::from_raw_parts_mut(out.cast::<u8>(), len as usize);
        file(handle).read(offset, out)
    }
}

unsafe extern "C" fn write(
    handle: *mut ffi::sqlite3_file,
    data: *const c_void,
    len: c_int,
    offset: i64,
) -> c_int {
    // SAFETY: SQLite passes an open file and len readable bytes.
    unsafe {
        let data = std::slice::from_raw_parts(data.cast::<u8>(), len as usize);
        file(handle).write(offset, data)
    }
}

unsafe extern "C" fn truncate(handle: *mut ffi::sqlite3_file, bytes: i64) -> c_int {
    // SAFETY: SQLite passes an open file.
    unsafe { file(handle) }.truncate(bytes)
}

/// Too early for the save, and also called by a rollback: see [`file_control`].
unsafe extern "C" fn sync(_: *mut ffi::sqlite3_file, _: c_int) -> c_int {
    ffi::SQLITE_OK
}

unsafe extern "C" fn file_size(handle: *mut ffi::sqlite3_file, out: *mut i64) -> c_int {
    // SAFETY: SQLite passes an open file and a writable size.
    unsafe { *out = i64::from(file(handle).size) * PAGE_SIZE as i64 };
    ffi::SQLITE_OK
}

/// Locks nobody out: one owner can have two connections. The one that is behind
/// may still answer from SQLite's cache; storage refuses its next read or save.
unsafe extern "C" fn lock(_: *mut ffi::sqlite3_file, _: c_int) -> c_int {
    ffi::SQLITE_OK
}

unsafe extern "C" fn check_reserved_lock(_: *mut ffi::sqlite3_file, out: *mut c_int) -> c_int {
    // SAFETY: SQLite passes a writable int.
    unsafe { *out = 0 };
    ffi::SQLITE_OK
}

/// SQLite sends COMMIT_PHASETWO once per commit, after the last write and
/// truncate, and never for a rollback.
unsafe extern "C" fn file_control(
    handle: *mut ffi::sqlite3_file,
    op: c_int,
    _: *mut c_void,
) -> c_int {
    // SAFETY: SQLite passes an open file.
    let file = unsafe { file(handle) };
    match op {
        ffi::SQLITE_FCNTL_COMMIT_PHASETWO => file.commit(),
        SAVE if file.unsaved => file.save(),
        UNSAVED if file.unsaved => ffi::SQLITE_ROW,
        DISCARD => {
            file.discard();
            ffi::SQLITE_OK
        }
        SAVE | UNSAVED => ffi::SQLITE_OK,
        _ => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn sector_size(_: *mut ffi::sqlite3_file) -> c_int {
    PAGE_SIZE as c_int
}

unsafe extern "C" fn device_characteristics(_: *mut ffi::sqlite3_file) -> c_int {
    0
}

unsafe extern "C" fn delete(_: *mut ffi::sqlite3_vfs, _: *const c_char, _: c_int) -> c_int {
    ffi::SQLITE_OK
}

/// No file exists besides the open database.
unsafe extern "C" fn access(
    _: *mut ffi::sqlite3_vfs,
    _: *const c_char,
    _: c_int,
    out: *mut c_int,
) -> c_int {
    // SAFETY: SQLite passes a writable int.
    unsafe { *out = 0 };
    ffi::SQLITE_OK
}

unsafe extern "C" fn full_pathname(
    _: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    len: c_int,
    out: *mut c_char,
) -> c_int {
    // SAFETY: SQLite passes a C string and len writable bytes.
    unsafe {
        let name = CStr::from_ptr(name).to_bytes_with_nul();
        if name.len() > len as usize {
            return ffi::SQLITE_CANTOPEN;
        }
        ptr::copy_nonoverlapping(name.as_ptr().cast(), out, name.len());
    }
    ffi::SQLITE_OK
}

/// Extensions are never loaded.
unsafe extern "C" fn dl_open(_: *mut ffi::sqlite3_vfs, _: *const c_char) -> *mut c_void {
    ptr::null_mut()
}

unsafe extern "C" fn dl_error(_: *mut ffi::sqlite3_vfs, len: c_int, out: *mut c_char) {
    let text = c"this file layer loads no extensions".to_bytes_with_nul();
    if len as usize >= text.len() {
        // SAFETY: SQLite passes len writable bytes, and the text fits.
        unsafe { ptr::copy_nonoverlapping(text.as_ptr(), out.cast(), text.len()) };
    }
}

unsafe extern "C" fn randomness(_: *mut ffi::sqlite3_vfs, len: c_int, out: *mut c_char) -> c_int {
    // SAFETY: SQLite passes len writable bytes, set to zero.
    let out = unsafe { std::slice::from_raw_parts_mut(out.cast::<u8>(), len as usize) };
    match getrandom::fill(out) {
        Ok(()) => len,
        Err(_) => 0,
    }
}

unsafe extern "C" fn sleep(_: *mut ffi::sqlite3_vfs, micros: c_int) -> c_int {
    std::thread::sleep(Duration::from_micros(u64::try_from(micros).unwrap_or(0)));
    micros
}

unsafe extern "C" fn current_time(_: *mut ffi::sqlite3_vfs, out: *mut i64) -> c_int {
    let since_epoch = NOW.get().unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64)
    });
    // SAFETY: SQLite passes a writable i64.
    unsafe { *out = EPOCH_JULIAN_MS + since_epoch };
    ffi::SQLITE_OK
}
