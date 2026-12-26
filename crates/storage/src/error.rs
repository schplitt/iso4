use std::fmt;
use std::io;
use std::path::PathBuf;

use crate::StoreId;

/// Why a request is turned down. Nothing is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    WrongStore {
        session: StoreId,
        save: StoreId,
    },
    Deleted,
    /// The store has no owner yet.
    NeverClaimed,
    OldOwner {
        given: u64,
        current: u64,
    },
    WrongLast {
        given: u64,
        current: u64,
    },
    PageOutOfRange {
        page: u32,
        size: u32,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongStore { session, save } => {
                write!(
                    f,
                    "wrong store: the session is for {session}, the save for {save}"
                )
            }
            Self::Deleted => f.write_str("the store is deleted"),
            Self::NeverClaimed => f.write_str("the store was never claimed"),
            Self::OldOwner { given, current } => {
                write!(
                    f,
                    "wrong owner number: {given}, the current one is {current}"
                )
            }
            Self::WrongLast { given, current } => {
                write!(f, "wrong last save: {given}, the store is at {current}")
            }
            Self::PageOutOfRange { page, size } => {
                write!(f, "page {page} is outside a database of {size} pages")
            }
        }
    }
}

#[derive(Debug)]
pub enum Error {
    Refused(Refusal),
    NoSuchWorker,
    NoSuchStore,
    /// Another [`Storage`](crate::Storage) holds the data directory.
    InUse,
    /// The file has a format version this build does not know.
    UnknownFormat {
        file: PathBuf,
        version: u32,
    },
    Damaged {
        file: PathBuf,
        what: &'static str,
    },
    /// A write or flush failed earlier; the store has to be opened again.
    Broken,
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(r) => r.fmt(f),
            Self::NoSuchWorker => f.write_str("no such worker"),
            Self::NoSuchStore => f.write_str("no such store"),
            Self::InUse => f.write_str("the data directory is in use"),
            Self::UnknownFormat { file, version } => {
                write!(f, "{}: unknown format version {version}", file.display())
            }
            Self::Damaged { file, what } => write!(f, "{}: damaged: {what}", file.display()),
            Self::Broken => f.write_str("a write failed earlier, the store must be opened again"),
            Self::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<Refusal> for Error {
    fn from(r: Refusal) -> Self {
        Self::Refused(r)
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
