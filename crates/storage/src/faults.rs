//! For tests: a hook that sees every change on disk before it is made and can
//! make it fail.

use std::cell::RefCell;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

#[derive(Debug)]
pub enum Op<'a> {
    CreateDir(&'a Path),
    /// Creates a file that is not there yet.
    Create(&'a Path),
    /// Removes a file, if it is there, or an empty directory.
    Remove(&'a Path),
    Write {
        path: &'a Path,
        at: u64,
        data: &'a [u8],
    },
    SetLen {
        path: &'a Path,
        len: u64,
    },
    Flush(&'a Path),
    Rename {
        from: &'a Path,
        to: &'a Path,
    },
    FlushDir(&'a Path),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Go,
    /// The change is not made and reports an error.
    Fail,
    /// The change is not made and reports that the disk is full.
    Full,
    /// The first half of a write is made, then it reports an error. Any other
    /// change fails.
    Half,
    /// A flush is not made but reports success. Any other change is made.
    Skip,
}

static SMALL: AtomicBool = AtomicBool::new(false);

/// From now on, in the whole process and for good, the log starts over much earlier,
/// so that few pages reach every kind of change. A test with the full size needs a
/// process of its own.
pub fn use_small_sizes() {
    SMALL.store(true, Ordering::Relaxed);
}

pub(crate) fn small_sizes() -> bool {
    SMALL.load(Ordering::Relaxed)
}

type Hook = Box<dyn FnMut(&Op<'_>) -> Answer>;

thread_local! {
    static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

/// Sets the hook for changes made on this thread.
pub fn set_hook(hook: Option<Hook>) {
    HOOK.set(hook);
}

type ProcessHook = Box<dyn Fn(&Op<'_>) -> Answer + Send + Sync>;

static PROCESS_HOOK: OnceLock<ProcessHook> = OnceLock::new();

/// Sets the hook for changes made on any thread that has none of its own. The
/// first one stays.
pub fn set_process_hook(hook: ProcessHook) {
    let _ = PROCESS_HOOK.set(hook);
}

pub(crate) fn ask(op: &Op<'_>) -> io::Result<Answer> {
    let answer = HOOK.with_borrow_mut(|hook| match (hook, PROCESS_HOOK.get()) {
        (Some(hook), _) => hook(op),
        (None, Some(hook)) => hook(op),
        (None, None) => Answer::Go,
    });
    match (answer, op) {
        (Answer::Go | Answer::Skip, _) | (Answer::Half, Op::Write { .. }) => Ok(answer),
        (Answer::Full, _) => Err(io::ErrorKind::StorageFull.into()),
        _ => Err(injected()),
    }
}

pub(crate) fn injected() -> io::Error {
    io::Error::other("injected fault")
}
