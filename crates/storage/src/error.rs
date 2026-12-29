use std::fmt;
use std::io;
use std::path::PathBuf;

use crate::StoreId;

/// Why a request is turned down. No file is changed.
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
    /// The data directory or the one above it is locked, as by another
    /// [`Storage`](crate::Storage) or a session of an earlier one, or its path led
    /// elsewhere while it was being locked.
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
    /// The disk or a quota is full. That alone loses no confirmed save, but files may
    /// have changed: make room and open the store again.
    DiskFull,
    /// An earlier error ended this session for good. Drop it and open a new one: that
    /// does not bring this one back.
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
            Self::DiskFull => f.write_str(
                "the disk is full; no confirmed save is lost: make room and open the store again",
            ),
            Self::Broken => {
                f.write_str("an earlier error closed the store, it must be opened again")
            }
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
        match e.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Self::DiskFull,
            _ => Self::Io(e),
        }
    }
}
