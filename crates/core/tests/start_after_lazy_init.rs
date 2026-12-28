//! A lazy V8 start already ran without the options, so `start` refuses
//! rather than skipping them (its own test binary, so its own process).

#[path = "../../lost_panics.rs"]
mod lost_panics;

use iso4_core::{Engine, EngineOptions, StartError};

#[test]
fn start_after_a_lazy_v8_start_is_refused() {
    iso4_core::testing::init_platform();
    assert_eq!(
        Engine::start(EngineOptions::default()).err(),
        Some(StartError::AlreadyStarted)
    );
}
