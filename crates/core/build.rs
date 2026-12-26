//! Builds the V8 startup snapshot (`src/snapshot.rs`) into `OUT_DIR`, where
//! `src/native.rs` embeds it, and compiles the frozen-clock platform
//! (`src/clock_platform.cc`), the OOM handler bindings
//! (`src/oom_handler.cc`) and the code-install shim (`src/code_install.cc`),
//! after checking the V8 source that shim relies on. The engine modules the
//! snapshot reaches are compiled into this script so its native callbacks are
//! the crate's own.
// The engine modules are compiled in whole but the snapshot reaches only part
// of them; the library build checks the rest, including its `expect`s.
#![allow(
    dead_code,
    unused_imports,
    unfulfilled_lint_expectations,
    reason = "engine modules compiled in whole; the library build checks them"
)]

#[path = "src/blob.rs"]
mod blob;
#[path = "src/cpuclock.rs"]
mod cpuclock;
#[path = "src/database.rs"]
mod database;
#[path = "src/errors.rs"]
mod errors;
#[path = "src/link.rs"]
mod link;
#[path = "src/log.rs"]
mod log;
#[path = "src/prefix.rs"]
mod prefix;
#[path = "src/snapshot.rs"]
mod snapshot;
#[path = "src/types.rs"]
mod types;
#[path = "src/url.rs"]
mod url;
#[path = "src/v8/mod.rs"]
mod v8;
#[path = "src/webcodec.rs"]
mod webcodec;
#[path = "src/webtypes.rs"]
mod webtypes;

mod native {
    // Read only when an isolate boots, which never happens in this script.
    pub(crate) static SNAPSHOT_BLOB: &[u8] = &[];

    // The stock platform: this script runs no guest code, and a build script
    // cannot link the C++ it compiles.
    pub(crate) fn new_platform() -> ::v8::UniqueRef<::v8::Platform> {
        ::v8::new_default_platform(0, false)
    }
    pub(crate) fn unprotected() -> bool {
        false
    }

    // No OOM handlers either, for the same two reasons.
    pub(crate) unsafe fn set_oom_error_handler(_: &mut ::v8::Isolate, _: &crate::v8::OomRecord) {}
    pub(crate) fn set_fatal_callbacks() {}
    pub(crate) fn request_code_install(_: &mut ::v8::Isolate) {}

    // The snapshot boots no guest code: rusty_v8's allocator, uncapped.
    pub(crate) unsafe fn new_budget_allocator<T: Send + Sync + 'static>(
        handle: *const T,
        vtable: &'static ::v8::RustAllocatorVtable<T>,
        _max: *const usize,
    ) -> ::v8::UniqueRef<::v8::Allocator> {
        // SAFETY: the caller's contract: `handle` is valid and matches `vtable`.
        unsafe { ::v8::new_rust_allocator(handle, vtable) }
    }
}

#[expect(
    clippy::unwrap_used,
    reason = "a build script fails the build by panicking"
)]
fn main() {
    println!("cargo:rerun-if-changed=src");
    check_code_install();
    let out = std::path::Path::new(&std::env::var_os("OUT_DIR").unwrap()).join("snapshot.bin");
    std::fs::write(out, snapshot::create()).unwrap();
    compile_cpp();
}

// `src/code_install.cc` hardcodes these V8 internals; a V8 bump that moves one
// must re-verify that file against stack-guard.h and isolate.cc.
fn check_code_install() {
    let v8 = std::path::Path::new("../vendor/v8/v8");
    let expect = [
        ("src/execution/stack-guard.h", "enum InterruptFlag : uint32_t {"),
        ("src/execution/stack-guard.h", "V(INSTALL_CODE, InstallCode, 2,"),
        ("src/execution/stack-guard.h", "V(INSTALL_MAGLEV_CODE, InstallMaglevCode, 9,"),
        ("src/execution/stack-guard.h", "void RequestInterrupt(InterruptFlag flag);"),
        ("src/execution/isolate-data.h", "StackGuard stack_guard_;"),
        ("src/execution/isolate.cc", "static_assert(OFFSET_OF(Isolate, isolate_data_) == 0);"),
        (
            "src/execution/isolate.cc",
            "static_cast<int>(OFFSET_OF(Isolate, isolate_data_.stack_guard_)) ==\n      Internals::kIsolateStackGuardOffset);",
        ),
        ("include/v8-internal.h", "static const int kIsolateStackGuardOffset ="),
        ("src/flags/flag-definitions.h", "DEFINE_BOOL(concurrent_recompilation, true,"),
    ];
    for (file, text) in expect {
        let path = v8.join(file);
        println!("cargo:rerun-if-changed={}", path.display());
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e} (run `pnpm prepare:v8`)", path.display()));
        if !source.contains(text) {
            panic!(
                "V8 changed: {file} no longer contains `{text}`. Re-verify src/code_install.cc \
                 against src/execution/stack-guard.h and src/execution/isolate.cc, then update this check."
            );
        }
    }
}

// Built against the vendored V8 headers and Chromium's libc++ so the object
// matches the prebuilt librusty_v8.a (release profile). Those headers need a
// recent clang++ (not g++), taken from PATH unless CXX is set.
fn compile_cpp() {
    let vendor = std::path::Path::new("../vendor/v8");
    let mut build = cc::Build::new();
    if std::env::var_os("CXX").is_none() {
        build.compiler("clang++");
    }
    build
        .cpp(true)
        .std("c++20")
        .file("src/clock_platform.cc")
        .file("src/oom_handler.cc")
        .file("src/code_install.cc")
        .file("src/budget_allocator.cc")
        .flag("-nostdinc++")
        .include(vendor.join("buildtools/third_party/libc++"))
        .include(vendor.join("third_party/libc++/src/include"))
        .include(vendor.join("third_party/libc++abi/src/include"))
        .include(vendor)
        .include(vendor.join("v8"))
        .include(vendor.join("v8/include"))
        .include(vendor.join("third_party/abseil-cpp"))
        .define("NDEBUG", None)
        .define("_LIBCPP_HARDENING_MODE", "_LIBCPP_HARDENING_MODE_EXTENSIVE")
        .flag("-fno-exceptions")
        .flag("-fno-rtti")
        .flag("-fvisibility=hidden")
        .warnings(false)
        .cpp_link_stdlib(None)
        .compile("iso4_cpp");
}
