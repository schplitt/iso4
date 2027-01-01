//! Lets each change of one store's life on disk fail once, then opens the store again
//! without further errors.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

include!("cases/storage_faults_cases.rs");
