//! SQLite's file layer (VFS) over a storage session. The only file it opens is
//! the database handed over by [`with_file`]; there are no journal, temporary
//! or attached files. Writes stay here until SQLite commits, then leave as one
//! save.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use iso4_storage::{Error, OpenStore, Page, Save, PAGE_SIZE};
use rusqlite::ffi;

use crate::setup::{check, SetupError};

pub const NAME: &CStr = c"iso4";

/// The Unix epoch as SQLite counts time: milliseconds of the Julian day.
const EPOCH_JULIAN_MS: i64 = 210_866_760_000_000;

/// Where page 1 names the page size, big-endian, and the versions for writing
/// and reading, which say whether it is in WAL mode. Only one value may be written.
const SETTINGS: std::ops::Range<usize> = 16..20;

thread_local! {
    /// The file the next open on this thread gets. SQLite opens the main
    /// database inside `sqlite3_open_v2`, so any later open finds nothing.
    static HANDOVER: Cell<Option<Box<File>>> = const { Cell::new(None) };
}

/// Runs `open`, whose first database is `file`.
pub fn with_file<T>(file: File, open: impl FnOnce() -> rusqlite::Result<T>) -> rusqlite::Result<T> {
    HANDOVER.set(Some(Box::new(file)));
    let opened = open();
    HANDOVER.set(None);
    opened
}

/// Makes this file layer the only one in the process, so that no SQL, such as
/// `ATTACH 'file:x?vfs=unix'`, reaches one that opens real files.
///
/// # Safety
///
/// SQLite is started, and no other thread uses it. Runs once.
pub unsafe fn register_alone() -> Result<(), SetupError> {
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
    loop {
        // SAFETY: SQLite runs, so null only means that no layer is left.
        let other = unsafe { ffi::sqlite3_vfs_find(ptr::null()) };
        if other.is_null() {
            break;
        }
        // SAFETY: a registered layer, which nobody else uses or removes now.
        let code = unsafe { ffi::sqlite3_vfs_unregister(other) };
        check("removal of a file layer", code)?;
    }
    // SAFETY: ours is leaked and fully set.
    let code = unsafe { ffi::sqlite3_vfs_register(vfs, 1) };
    check("our file layer", code)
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
    /// The size the last save left, in pages.
    stored: u32,
    size: u32,
    written: BTreeMap<u32, Box<Page>>,
    /// The first storage failure. Every later read and save here fails.
    failure: Arc<OnceLock<Error>>,
}

/// A connection may move to another thread, and its file with it.
const _: () = {
    const fn moves_between_threads<T: Send>() {}
    moves_between_threads::<File>();
};

impl File {
    pub fn new(session: Box<dyn OpenStore>, failure: Arc<OnceLock<Error>>) -> Self {
        Self {
            stored: session.size(),
            size: session.size(),
            session,
            written: BTreeMap::new(),
            failure,
        }
    }

    fn fail(&self, e: Error) {
        // A second failure changes nothing: the first one is the reason.
        let _ = self.failure.set(e);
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
                self.fail(e);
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
        self.grow(page);
        self.written.insert(page, Box::new(data));
        ffi::SQLITE_OK
    }

    /// Pages that were cut off and come back are zeros, not what is stored.
    fn grow(&mut self, size: u32) {
        for page in self.size.saturating_add(1)..=size.min(self.stored) {
            self.written.insert(page, Box::new([0; PAGE_SIZE]));
        }
        self.size = self.size.max(size);
    }

    /// Forgets the transaction's writes: without a journal, SQLite would leave
    /// them for the next save.
    fn refuse_write(&mut self) -> c_int {
        self.written.clear();
        self.size = self.stored;
        ffi::SQLITE_IOERR_WRITE
    }

    fn truncate(&mut self, bytes: i64) -> c_int {
        if bytes % PAGE_SIZE as i64 != 0 {
            return ffi::SQLITE_IOERR_TRUNCATE;
        }
        let Ok(size) = u32::try_from(bytes / PAGE_SIZE as i64) else {
            return ffi::SQLITE_IOERR_TRUNCATE;
        };
        self.grow(size);
        self.size = size;
        self.written.retain(|page, _| *page <= size);
        ffi::SQLITE_OK
    }

    /// Sends the written pages and the size as one save, if either changed.
    fn save(&mut self) -> c_int {
        if self.failure.get().is_some() {
            return ffi::SQLITE_IOERR_FSYNC;
        }
        if self.written.is_empty() && self.size == self.stored {
            return ffi::SQLITE_OK;
        }
        let saved = self.session.save(&Save {
            store: self.session.store(),
            owner: self.session.owner(),
            last: self.session.last(),
            size: self.size,
            pages: self
                .written
                .iter()
                .map(|(no, page)| (*no, &**page))
                .collect(),
        });
        match saved {
            Ok(_) => {
                self.stored = self.size;
                self.written.clear();
                ffi::SQLITE_OK
            }
            Err(e) => {
                self.fail(e);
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
    // SAFETY: SQLite passes an open file and len writable bytes. It may never have
    // written them, so they are filled before a slice of them exists.
    unsafe {
        out.cast::<u8>().write_bytes(0, len as usize);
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

/// COMMIT_PHASETWO is where a commit is saved (DESIGN.md §18.4). PRAGMA comes before a
/// pragma on this file runs.
unsafe extern "C" fn file_control(
    handle: *mut ffi::sqlite3_file,
    op: c_int,
    arg: *mut c_void,
) -> c_int {
    match op {
        // SAFETY: SQLite passes an open file.
        ffi::SQLITE_FCNTL_COMMIT_PHASETWO => unsafe { file(handle) }.save(),
        // SAFETY: with this operation SQLite passes the array `pragma` needs.
        ffi::SQLITE_FCNTL_PRAGMA => unsafe { pragma(arg.cast()) },
        _ => ffi::SQLITE_NOTFOUND,
    }
}

/// Refuses two settings at once: WAL mode, and another page size, which a later VACUUM
/// would try to apply.
///
/// # Safety
///
/// `args` points to an error message to set, the name and the value or null.
unsafe fn pragma(args: *mut *mut c_char) -> c_int {
    // SAFETY: the caller passes the three entries.
    let (name, value) = unsafe { (*args.add(1), *args.add(2)) };
    if value.is_null() {
        return ffi::SQLITE_NOTFOUND;
    }
    // SAFETY: neither is null, and both are strings that end with a zero.
    let (name, value) = unsafe { (CStr::from_ptr(name), CStr::from_ptr(value)) };
    let value = value.to_bytes().to_ascii_lowercase();
    let refusal = match &*name.to_bytes().to_ascii_lowercase() {
        b"page_size" if !is_page_size(&value) => c"the page size is always 4096",
        // SQLite takes the start of a mode for the mode.
        b"journal_mode" if value.starts_with(b"w") => c"there is no WAL mode",
        _ => return ffi::SQLITE_NOTFOUND,
    };
    // SAFETY: the text has no placeholders; SQLite frees the copy.
    unsafe { *args = ffi::sqlite3_mprintf(refusal.as_ptr()) };
    ffi::SQLITE_ERROR
}

/// Whether SQLite reads this as 4096. Like SQLite, it takes hexadecimal numbers
/// and ignores what follows the digits. `value` is in lower case.
fn is_page_size(value: &[u8]) -> bool {
    let hex = value.strip_prefix(b"0x");
    let mut digits = hex.or(value.strip_prefix(b"+")).unwrap_or(value);
    while let Some(rest) = digits.strip_prefix(b"0") {
        digits = rest;
    }
    let (same, digit): (&[u8], fn(&u8) -> bool) = match hex {
        Some(_) => (b"1000", u8::is_ascii_hexdigit),
        None => (b"4096", u8::is_ascii_digit),
    };
    digits
        .strip_prefix(same)
        .is_some_and(|rest| !rest.first().is_some_and(digit))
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

/// Says of every name that there is no such file.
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

/// Extensions are never loaded from files.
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
    let out = out.cast::<u8>();
    // SAFETY: SQLite passes len writable bytes, which it may not have set.
    let out = unsafe {
        out.write_bytes(0, len as usize);
        std::slice::from_raw_parts_mut(out, len as usize)
    };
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
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    // SAFETY: SQLite passes a writable i64.
    unsafe { *out = EPOCH_JULIAN_MS + since_epoch };
    ffi::SQLITE_OK
}

#[cfg(test)]
mod tests {
    use super::*;
    use iso4_storage::Storage;
    use std::hash::{BuildHasher as _, Hasher as _};

    /// A new folder. Random: containers that share it can have the same process ids.
    fn folder(name: &str) -> std::path::PathBuf {
        let n = std::hash::RandomState::new().build_hasher().finish();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../target/tmp/{name}-{n:x}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Without SQLite: no SQL is known that cuts pages off and writes behind them in one
    /// transaction.
    #[test]
    fn pages_cut_off_come_back_as_zeros() {
        let root = folder("cut");
        let storage = Storage::open(&root).unwrap();
        let worker = storage.create_worker().unwrap();
        let store = storage.create_store(worker).unwrap();
        let owner = storage.claim(worker, store).unwrap();
        let session = storage.open_store(worker, store, owner).unwrap();
        let mut file = File::new(Box::new(session), Arc::default());
        let page = PAGE_SIZE as i64;
        for by_write in [true, false] {
            for no in 1..=5 {
                assert_eq!(file.write(no * page, &[7; PAGE_SIZE]), ffi::SQLITE_OK);
            }
            assert_eq!(file.save(), ffi::SQLITE_OK);
            assert_eq!(file.truncate(2 * page), ffi::SQLITE_OK);
            let grown = if by_write {
                file.write(4 * page, &[8; PAGE_SIZE])
            } else {
                file.truncate(5 * page)
            };
            assert_eq!(grown, ffi::SQLITE_OK);
            let last = if by_write { 8 } else { 0 };
            let pages = |file: &File| {
                [1, 2, 3, 4].map(|no| {
                    let mut out = [1; PAGE_SIZE];
                    assert_eq!(file.read(no * page, &mut out), ffi::SQLITE_OK);
                    assert_eq!(out, [out[0]; PAGE_SIZE], "page {no}");
                    out[0]
                })
            };
            assert_eq!(pages(&file), [7, 0, 0, last], "before the save");
            assert_eq!(file.save(), ffi::SQLITE_OK);
            assert_eq!(pages(&file), [7, 0, 0, last], "after the save");
            drop(file);
            let session = storage.open_store(worker, store, owner).unwrap();
            file = File::new(Box::new(session), Arc::default());
            assert_eq!(pages(&file), [7, 0, 0, last], "opened again");
            assert_eq!(file.size, 5);
        }
        drop(file);
        drop(storage);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Without SQLite: no SQL is known that saves only a new size or reads on after a
    /// failure.
    #[test]
    fn a_new_size_alone_is_a_save_and_a_failure_ends_all_reading() {
        let root = folder("file");
        let storage = Storage::open(&root).unwrap();
        let worker = storage.create_worker().unwrap();
        let store = storage.create_store(worker).unwrap();
        let owner = storage.claim(worker, store).unwrap();
        let session = storage.open_store(worker, store, owner).unwrap();
        let mut file = File::new(Box::new(session), Arc::default());

        assert_eq!(file.save(), ffi::SQLITE_OK);
        assert_eq!(file.session.last(), 0, "nothing changed");
        let page = PAGE_SIZE as i64;
        // Another page size: SQL is stopped earlier, at the pragma.
        let mut first = [0; PAGE_SIZE];
        first[SETTINGS].copy_from_slice(&[0x20, 0, 1, 1]);
        for (at, data) in [(0, &first[..]), (page, &[7; 1024]), (1024, &[7; PAGE_SIZE])] {
            assert_eq!(file.write(at, data), ffi::SQLITE_IOERR_WRITE);
        }
        for at in [page, 2 * page] {
            assert_eq!(file.write(at, &[7; PAGE_SIZE]), ffi::SQLITE_OK);
        }
        assert_eq!(file.save(), ffi::SQLITE_OK);
        assert_eq!(file.truncate(2 * page), ffi::SQLITE_OK);
        assert_eq!(file.save(), ffi::SQLITE_OK);
        assert_eq!((file.session.last(), file.session.size()), (2, 2));
        for bytes in [-page, -1, 1, page + 1] {
            assert_eq!(file.truncate(bytes), ffi::SQLITE_IOERR_TRUNCATE);
        }

        // A refused write takes back what was written before it.
        assert_eq!(file.write(page, &[9; PAGE_SIZE]), ffi::SQLITE_OK);
        assert_eq!(file.write(2 * page, &[9; PAGE_SIZE]), ffi::SQLITE_OK);
        assert_eq!(file.write(0, &first), ffi::SQLITE_IOERR_WRITE);
        assert_eq!(file.save(), ffi::SQLITE_OK);
        assert_eq!((file.session.last(), file.session.size()), (2, 2));
        let mut kept = [0; PAGE_SIZE];
        assert_eq!(file.read(page, &mut kept), ffi::SQLITE_OK);
        assert_eq!(kept, [7; PAGE_SIZE]);

        assert_eq!(file.write(page, &[8; PAGE_SIZE]), ffi::SQLITE_OK);
        storage.claim(worker, store).unwrap();
        assert_eq!(file.save(), ffi::SQLITE_IOERR_FSYNC);
        assert_eq!(file.read(page, &mut [0; 16]), ffi::SQLITE_IOERR_READ);
        drop(file);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
