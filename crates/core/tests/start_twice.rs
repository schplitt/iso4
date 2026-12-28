//! `Engine::start` runs once per process (its own test binary, so its own process).

#[cfg(target_os = "linux")]
mod common;
#[path = "../../lost_panics.rs"]
mod lost_panics;

use iso4_core::{Engine, EngineOptions, StartError};

#[test]
fn a_second_start_is_refused() {
    assert!(Engine::start(EngineOptions::default()).is_ok());
    // The default start parks the keeper isolate on its own thread.
    #[cfg(target_os = "linux")]
    assert!(common::thread_names().iter().any(|n| n == "iso4-keeper"));
    assert_eq!(
        Engine::start(EngineOptions::default()).err(),
        Some(StartError::AlreadyStarted)
    );
}
