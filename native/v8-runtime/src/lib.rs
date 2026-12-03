//! iso4-v8 library target.
//!
//! The product is the `iso4-v8` binary (`src/main.rs`); this lib target
//! exists so `benches/` (criterion, `cargo bench`) can reach the value codec
//! and the V8 conversion helpers. It is `publish = false` and has no public
//! API stability guarantees — nothing outside this repository links it.

pub mod blob;
pub mod container;
pub mod cpuclock;
pub mod hardening;
pub mod ipc;
pub mod oom;
pub mod permits;
pub mod policy;
pub mod rss;
pub mod session;
pub mod snapshot;
#[cfg(test)]
pub mod testval;
pub mod url;
pub mod v8;
pub mod warm;
pub mod webcodec;
pub mod webtypes;
pub mod wire;

/// The startup snapshot `build.rs` creates (see `snapshot.rs`).
pub static SNAPSHOT_BLOB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/snapshot.bin"));

extern "C" {
    fn iso4_new_frozen_clock_platform(thread_pool_size: std::ffi::c_int) -> *mut ::v8::Platform;
    fn iso4_new_budget_allocator(
        handle: *const std::ffi::c_void,
        vtable: *const ::v8::RustAllocatorVtable<std::ffi::c_void>,
        max: *const usize,
    ) -> *mut ::v8::Allocator;
}

/// The default platform with V8's wall clock routed to the entered isolate's
/// frozen clock (`src/clock_platform.cc`). `build.rs` defines its own stock
/// version of this function.
pub(crate) fn new_platform() -> ::v8::UniqueRef<::v8::Platform> {
    // SAFETY: a fresh heap-allocated platform the caller now owns.
    unsafe { ::v8::UniquePtr::from_raw(iso4_new_frozen_clock_platform(0)) }.unwrap()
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
