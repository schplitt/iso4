//! While this SQL runs, SQLite's own file layers do not make the call they open files
//! with. On Linux `trace` also shows the paths that this thread opens, and the test
//! compares the files that are open before and after. One test in a process of its own:
//! it swaps that call, and the swap stays after SQLite is shut down. The setup allows
//! it here: the call belongs only to the layers that it takes out.
//!
//! That process gets no environment variables of whoever runs the tests. So this does not
//! show what they can add: with `TZ` or `TZDIR` the C library looks for time zone files in
//! the place they name, and `LD_PRELOAD` brings code that may open anything.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

#[path = "../../sqlite/tests/common/mod.rs"]
mod common;
#[cfg(target_os = "linux")]
#[path = "../../sqlite/tests/trace/mod.rs"]
mod trace;

mod side;
const REMOTE: bool = true;
const FULL_SIZE: bool = false;
include!("../../sqlite/tests/cases/files.rs");
