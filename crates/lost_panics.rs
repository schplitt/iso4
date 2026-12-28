//! Ends a test program with 101 when a thread panicked and no test took the
//! panic. Every test program includes this file; its tests are in
//! `pool/tests/lost_panics.rs`.

use std::any::Any;
use std::backtrace::Backtrace;
use std::fs::File;
use std::io::Write;
use std::mem::ManuallyDrop;
use std::os::fd::FromRawFd;
use std::panic::PanicHookInfo;
use std::sync::{Mutex, MutexGuard};
use std::thread::{JoinHandle, ThreadId};

struct Record {
    thread: ThreadId,
    name: Option<String>,
    /// The place and the message.
    text: String,
    /// `None` once the tests are over: a later panic is always lost.
    trace: Option<Backtrace>,
}

/// A frame of the test harness: on the stack of a test's own thread, and of no
/// thread a test starts. Without symbols (`cargo test --release`) expected panics are red too.
const TEST_FRAME: &str = "test::__rust_begin_short_backtrace";

static RECORDS: Mutex<Vec<Record>> = Mutex::new(Vec::new());

// Runs before `main`, which belongs to the test harness.
#[used]
#[cfg_attr(target_os = "macos", link_section = "__DATA,__mod_init_func")]
#[cfg_attr(not(target_os = "macos"), link_section = ".init_array")]
static INSTALL: extern "C" fn() = install;

extern "C" {
    fn atexit(callback: extern "C" fn()) -> i32;
    fn _exit(code: i32) -> !;
}

fn records() -> MutexGuard<'static, Vec<Record>> {
    RECORDS.lock().unwrap_or_else(|p| p.into_inner())
}

extern "C" fn install() {
    let print = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        record(info, Some(Backtrace::force_capture()));
        print(info);
    }));
    // SAFETY: `report` is a plain function that lives as long as the process.
    if unsafe { atexit(report) } != 0 {
        fail("lost panic check: atexit failed\n");
    }
}

fn record(info: &PanicHookInfo, trace: Option<Backtrace>) {
    let thread = std::thread::current();
    let record = Record {
        thread: thread.id(),
        name: thread.name().map(str::to_string),
        text: info.to_string(),
        trace,
    };
    records().push(record);
}

/// Not seen: a panic after the harness removed the hook and before this, or
/// while the process is already ending.
extern "C" fn report() {
    // `set_hook` waits for hooks that still run, so their records are complete.
    std::panic::set_hook(Box::new(late));
    fail_if_lost();
    // Waits again: a `late` that began meanwhile ends the process.
    std::panic::set_hook(Box::new(late));
}

/// The hook once the tests are over.
fn late(info: &PanicHookInfo) {
    record(info, None);
    fail_if_lost();
}

fn fail_if_lost() {
    // Held to the end, so that `late` cannot end the process before all is printed.
    let mut records = records();
    // The harness reports the panic of a test's own thread itself.
    records.retain(|r| !r.trace.as_ref().is_some_and(in_a_test));
    if records.is_empty() {
        return;
    }
    let mut text = String::new();
    for lost in records.iter() {
        let name = lost.name.as_deref().unwrap_or("<unnamed>");
        text += &format!("lost panic: thread '{name}' {}\n", lost.text);
    }
    text += "No test took these panics: fix them, or take an expected one with `lost_panics::panic_of`.\n";
    fail(&text)
}

fn in_a_test(trace: &Backtrace) -> bool {
    // A symbol stands behind `<number>: `, or only spaces if it was inlined; a path behind `at `.
    let number = |c: char| c.is_ascii_digit() || c == ':' || c == ' ';
    let trace = trace.to_string();
    trace
        .lines()
        .any(|line| line.trim_start_matches(number).starts_with(TEST_FRAME))
}

fn fail(text: &str) -> ! {
    // Not through `std::io::stderr`: a thread that is still there may hold its lock.
    // SAFETY: descriptor 2 is open for the whole process and never closed here.
    let mut stderr = ManuallyDrop::new(unsafe { File::from_raw_fd(2) });
    let _ = stderr.write_all(text.as_bytes());
    // SAFETY: ends the process; nothing after this runs.
    unsafe { _exit(101) }
}

/// Joins a thread that a test expects to panic and returns the payload. Only
/// the thread's last panic is taken: an earlier, caught one still counts.
#[allow(dead_code, reason = "most test programs expect no thread to panic")]
#[track_caller]
pub fn panic_of<T>(handle: JoinHandle<T>) -> Box<dyn Any + Send> {
    let thread = handle.thread().id();
    let Err(payload) = handle.join() else {
        panic!("the thread did not panic");
    };
    let mut records = records();
    if let Some(last) = records.iter().rposition(|r| r.thread == thread) {
        records.remove(last);
    }
    payload
}
