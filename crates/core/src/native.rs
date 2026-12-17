//! The crate's native edge: the embedded snapshot and the C++ bindings.

/// The startup snapshot `build.rs` creates (see `snapshot.rs`).
pub(crate) static SNAPSHOT_BLOB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/snapshot.bin"));

extern "C" {
    fn iso4_new_frozen_clock_platform(
        thread_pool_size: std::ffi::c_int,
        unprotected: bool,
    ) -> *mut ::v8::Platform;
    fn iso4_set_oom_error_handler(
        isolate: ::v8::UnsafeRawIsolatePtr,
        callback: unsafe extern "C" fn(
            *const std::ffi::c_char,
            &::v8::OomDetails,
            *mut std::ffi::c_void,
        ),
        data: *mut std::ffi::c_void,
    );
    fn iso4_set_fatal_memory_error_callback(callback: ::v8::OomErrorCallback);
    fn iso4_request_code_install(isolate: ::v8::UnsafeRawIsolatePtr);
    fn iso4_new_budget_allocator(
        handle: *const std::ffi::c_void,
        vtable: *const ::v8::RustAllocatorVtable<std::ffi::c_void>,
        max: *const usize,
    ) -> *mut ::v8::Allocator;
}

/// rusty_v8's `new_rust_allocator` plus `MaxAllocationSize() = *max`
/// (`src/budget_allocator.cc`). `build.rs` defines its own uncapped version.
///
/// # Safety
/// `handle` must be valid for what `vtable` expects until `vtable.drop`, and
/// `max` (read atomically) as long.
pub(crate) unsafe fn new_budget_allocator<T: Send + Sync + 'static>(
    handle: *const T,
    vtable: &'static ::v8::RustAllocatorVtable<T>,
    max: *const usize,
) -> ::v8::UniqueRef<::v8::Allocator> {
    let vtable = (vtable as *const ::v8::RustAllocatorVtable<T>).cast();
    // SAFETY: a fresh heap-allocated allocator the caller now owns.
    unsafe { ::v8::UniquePtr::from_raw(iso4_new_budget_allocator(handle.cast(), vtable, max)) }
        .unwrap()
}

/// The default platform with V8's wall clock routed to the entered isolate's
/// frozen clock (`src/clock_platform.cc`). `build.rs` defines its own stock
/// version of this function.
pub(crate) fn new_platform() -> ::v8::UniqueRef<::v8::Platform> {
    // `cores: Some(n)` sizes the pool n - 1, at least 1, at most 16; unset
    // passes 0, V8's own count.
    let pool = match crate::v8::cores_option() {
        None => 0,
        Some(n) => (n.get() - 1).clamp(1, 16) as std::ffi::c_int,
    };
    // SAFETY: a fresh heap-allocated platform the caller now owns.
    unsafe { ::v8::UniquePtr::from_raw(iso4_new_frozen_clock_platform(pool, unprotected())) }
        .unwrap()
}

/// V8 starts without its memory protection key (x86_64 PKU): in tests, whose
/// threads are made before V8 starts, as in Deno's test builds.
pub(crate) fn unprotected() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    return cfg!(test) || crate::testing::UNPROTECTED.load(std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(any(test, feature = "test-support")))]
    false
}

/// Registers the fatal OOM handler with `record` as its data
/// (`src/oom_handler.cc`), if a fatal hook is set. `build.rs` defines its own
/// no-op version.
///
/// # Safety
/// `record` must outlive the isolate: V8 reads it until the process aborts.
pub(crate) unsafe fn set_oom_error_handler(
    isolate: &mut ::v8::Isolate,
    record: &crate::v8::OomRecord,
) {
    if crate::v8::fatal_hook().is_none() {
        return;
    }
    // SAFETY: the isolate pointer is live for the call, and `record` outlives
    // the isolate, as this function's contract requires.
    unsafe {
        iso4_set_oom_error_handler(
            isolate.as_raw_isolate_ptr(),
            crate::v8::oom_error_cb,
            std::ptr::from_ref(record).cast_mut().cast(),
        );
    }
}

/// Registers V8's process-wide OOM and fatal error callbacks, if a fatal hook
/// is set. `build.rs` defines its own no-op version.
pub(crate) fn set_fatal_callbacks() {
    if crate::v8::fatal_hook().is_none() {
        return;
    }
    // SAFETY: stores a function pointer in a V8 global.
    unsafe { iso4_set_fatal_memory_error_callback(crate::v8::fatal_memory_error_cb) }
    ::v8::V8::set_fatal_error_handler(crate::v8::v8_fatal_error_cb);
}

/// After a top-level lock: re-requests V8's background code installs, which the
/// lock clears (`code_install.cc`). `build.rs` defines a no-op.
pub(crate) fn request_code_install(isolate: &mut ::v8::Isolate) {
    // SAFETY: a live isolate, locked by the caller.
    unsafe { iso4_request_code_install(isolate.as_raw_isolate_ptr()) }
}
