//! `Engine::preload` starts no thread; `Preloaded::start` runs once per process
//! (its own test binary, so its own process).

#[cfg(target_os = "linux")]
mod common;
#[path = "../../lost_panics.rs"]
mod lost_panics;

use iso4_core::{Engine, EngineOptions, StartError};

#[test]
fn preload_starts_no_thread_and_a_second_start_is_refused() {
    #[cfg(target_os = "linux")]
    let before = common::thread_names();
    let first = Engine::preload(EngineOptions::default()).expect("preload");
    let second = Engine::preload(EngineOptions::default()).expect("a second preload");
    #[cfg(target_os = "linux")]
    assert_eq!(common::thread_names(), before);
    assert!(first.start().is_ok());
    assert_eq!(second.start().err(), Some(StartError::AlreadyStarted));
}
