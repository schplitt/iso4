//! Test and bench side door (feature `test-support`): picked internals for
//! other crates' tests and `benches/`. Never on in a build.
#![expect(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test and bench side door; never in a build"
)]

pub use crate::blob::{deserialize_value, serialize_value};
pub use crate::link::channel_link;
pub use crate::policy::{pick_victim, watermark_action, PassOutcome, PressureFacts, VictimFact};
pub use crate::snapshot::{boot_context, create_params};
#[path = "testval.rs"]
pub mod testval;
/// Set by this side door's engines: V8 then starts unprotected, since test
/// threads made before V8 lack its memory protection key (x86_64 PKU).
pub(crate) static UNPROTECTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The default lazy V8 start, unprotected; `Engine::start` refuses after it.
pub fn init_platform() {
    unprotect();
    crate::v8::init_platform();
}

fn unprotect() {
    UNPROTECTED.store(true, std::sync::atomic::Ordering::Relaxed);
}

use crate::engine::Engine;

/// An engine without `Engine::start`: V8 starts lazily via [`init_platform`].
pub fn engine(warm_budget_bytes: u64, admission_line_bytes: u64) -> Engine {
    unprotect();
    Engine::new(warm_budget_bytes, admission_line_bytes)
}

/// [`engine`] whose one-offs take turns on their own `threads` loop
/// threads, refused once `max_waiting` wait for a first turn.
pub fn engine_on_cores(
    warm_budget_bytes: u64,
    admission_line_bytes: u64,
    threads: usize,
    max_waiting: usize,
) -> Engine {
    init_platform();
    Engine::with_loops(
        warm_budget_bytes,
        admission_line_bytes,
        crate::v8::Loops::start(threads, max_waiting).expect("start core loops"),
    )
}

/// Start a separate set of core loops from this thread; `Err` as `Loops::start` refuses.
pub fn start_loops(threads: usize, max_waiting: usize) -> Result<(), String> {
    crate::v8::Loops::start(threads, max_waiting).map(drop)
}

/// This thread's protection key rights (PKRU); `None` without PKU.
pub fn thread_pkru() -> Option<u32> {
    crate::v8::pkru()
}
