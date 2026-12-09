//! Test and bench side door (feature `test-support`): picked internals for
//! other crates' tests and `benches/`. Never on in a build.

pub use crate::blob::{deserialize_value, serialize_value};
pub use crate::link::channel_link;
pub use crate::policy::{pick_victim, watermark_action, PassOutcome, PressureFacts, VictimFact};
pub use crate::snapshot::{boot_context, create_params};
#[path = "testval.rs"]
pub mod testval;
/// The default lazy V8 start; `Engine::start` refuses after it.
pub use crate::v8::init_platform;

use crate::engine::Engine;

/// An engine without `Engine::start`: V8 starts lazily via [`init_platform`].
pub fn engine(warm_budget_bytes: u64, admission_line_bytes: u64) -> Engine {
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
