//! For tests: a hook that sees every change on disk before it is made and can
//! make it fail.

use std::cell::RefCell;
use std::io;
use std::path::Path;

#[derive(Debug)]
pub enum Op<'a> {
    CreateDir(&'a Path),
    /// Creates a file or empties it.
    Create(&'a Path),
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
    /// The first half of a write is made, then it reports an error. Any other
    /// change fails.
    Half,
    /// A flush is not made but reports success. Any other change is made.
    Skip,
}

type Hook = Box<dyn FnMut(&Op<'_>) -> Answer>;

thread_local! {
    static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

/// Sets the hook for changes made on this thread.
pub fn set_hook(hook: Option<Hook>) {
    HOOK.set(hook);
}

pub(crate) fn ask(op: &Op<'_>) -> io::Result<Answer> {
    let answer = HOOK.with_borrow_mut(|hook| hook.as_mut().map_or(Answer::Go, |h| h(op)));
    match (answer, op) {
        (Answer::Go | Answer::Skip, _) | (Answer::Half, Op::Write { .. }) => Ok(answer),
        _ => Err(injected()),
    }
}

pub(crate) fn injected() -> io::Error {
    io::Error::other("injected fault")
}
