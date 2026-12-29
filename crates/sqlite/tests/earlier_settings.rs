//! Other code changed SQLite's settings and shut it down before the setup. One test in a
//! process of its own: settings count for the whole process and outlive a shutdown.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

use common::{claim_and_open, count, TempDir};
use iso4_storage::Storage;
use rusqlite::ffi;

type Log = unsafe extern "C" fn(*mut c_void, c_int, *const c_char);
type Create = unsafe extern "C" fn(c_int, c_int, c_int) -> *mut ffi::sqlite3_pcache;

static LOGGED: AtomicU32 = AtomicU32::new(0);
unsafe extern "C" fn log(_: *mut c_void, _: c_int, _: *const c_char) {
    LOGGED.fetch_add(1, Ordering::Relaxed);
}

static CREATE: OnceLock<Create> = OnceLock::new();
static CACHES: AtomicU32 = AtomicU32::new(0);
unsafe extern "C" fn create(
    page: c_int,
    extra: c_int,
    purgeable: c_int,
) -> *mut ffi::sqlite3_pcache {
    CACHES.fetch_add(1, Ordering::Relaxed);
    // SAFETY: what SQLite passes goes to its own function.
    unsafe { CREATE.get().unwrap()(page, extra, purgeable) }
}

/// Larger than a page with SQLite's own data for it.
const SLOT: usize = 5000;
const SLOTS: usize = 100;

#[test]
fn the_setup_undoes_these_settings_of_an_earlier_user() {
    let memory = Box::leak(vec![0_u64; SLOT * SLOTS / 8].into_boxed_slice());
    // SAFETY: nothing else uses SQLite in this process. Each option gets what it takes;
    // SQLite copies the functions, and the memory lives as long as the process.
    unsafe {
        let mut caches: ffi::sqlite3_pcache_methods2 = std::mem::zeroed();
        let ok = |code| assert_eq!(code, ffi::SQLITE_OK);
        ok(ffi::sqlite3_config(
            ffi::SQLITE_CONFIG_GETPCACHE2,
            &raw mut caches,
        ));
        CREATE.set(caches.xCreate.unwrap()).unwrap();
        caches.xCreate = Some(create);
        ok(ffi::sqlite3_config(
            ffi::SQLITE_CONFIG_PCACHE2,
            &raw mut caches,
        ));
        ok(ffi::sqlite3_config(
            ffi::SQLITE_CONFIG_PAGECACHE,
            memory.as_mut_ptr().cast::<c_void>(),
            SLOT as c_int,
            SLOTS as c_int,
        ));
        ok(ffi::sqlite3_config(ffi::SQLITE_CONFIG_SINGLETHREAD));
        ok(ffi::sqlite3_config(ffi::SQLITE_CONFIG_URI, 1 as c_int));
        ok(ffi::sqlite3_config(
            ffi::SQLITE_CONFIG_MEMSTATUS,
            0 as c_int,
        ));
        ok(ffi::sqlite3_config(
            ffi::SQLITE_CONFIG_LOG,
            Some(log as Log),
            std::ptr::null_mut::<c_void>(),
        ));
        ok(ffi::sqlite3_enable_shared_cache(1));
        ok(ffi::sqlite3_initialize());
        assert!(!locks_lock(), "single thread mode");
        ffi::sqlite3_log(1, c"seen".as_ptr());
        assert_eq!(LOGGED.swap(0, Ordering::Relaxed), 1);
        ok(ffi::sqlite3_shutdown());
    }

    let dir = TempDir::new("earlier");
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    // The first one also sets SQLite up.
    let dbs = [1, 2].map(|n| {
        let store = storage.create_store(worker).unwrap();
        let db = claim_and_open(&storage, worker, store).unwrap();
        db.connection()
            .execute_batch(&format!("CREATE TABLE t (x); INSERT INTO t VALUES ({n})"))
            .unwrap();
        db
    });
    assert!(locks_lock());
    for (db, n) in dbs.iter().zip(1..) {
        assert_eq!(count(db, "SELECT sum(x) FROM t"), n, "a shared cache");
    }
    let attach = "ATTACH 'file:x?mode=memory&cache=shared' AS o";
    let error = dbs[0].connection().execute_batch(attach).unwrap_err();
    assert!(error.to_string().contains("unable to open database"));
    // SQLite logs a failed statement.
    assert_eq!(LOGGED.load(Ordering::Relaxed), 0);
    assert_eq!(CACHES.load(Ordering::Relaxed), 0);
    let (mut used, mut most) = (0, 0);
    // SAFETY: SQLite runs, and both numbers outlive the call.
    unsafe {
        assert!(ffi::sqlite3_memory_used() > 0, "memory is not counted");
        let op = ffi::SQLITE_STATUS_PAGECACHE_USED;
        let code = ffi::sqlite3_status(op, &raw mut used, &raw mut most, 0);
        assert_eq!(code, ffi::SQLITE_OK);
    }
    assert_eq!(most, 0, "pages lie in the earlier user's memory");
}

/// Without locks, SQLite hands out the same made-up address each time.
fn locks_lock() -> bool {
    // SAFETY: SQLite runs; both locks are freed once.
    unsafe {
        let locks = [0; 2].map(|_| ffi::sqlite3_mutex_alloc(ffi::SQLITE_MUTEX_FAST));
        for lock in locks {
            ffi::sqlite3_mutex_free(lock);
        }
        locks[0] != locks[1]
    }
}
