//! `keep_read_only_heap: false` starts without the keeper isolate (its own
//! test binary, so its own process).

#[cfg(target_os = "linux")]
mod common;
#[path = "../../lost_panics.rs"]
mod lost_panics;

use iso4_core::{Engine, EngineOptions};

#[test]
fn start_without_the_keeper() {
    assert!(Engine::start(EngineOptions {
        keep_read_only_heap: false,
        ..EngineOptions::default()
    })
    .is_ok());
    #[cfg(target_os = "linux")]
    assert!(!common::thread_names().iter().any(|n| n == "iso4-keeper"));
}
