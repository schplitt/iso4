//! The messages (DESIGN.md §18.5): a length of 4 bytes, a type of 1 byte that
//! counts into the length, the content. Numbers are little-endian. The side
//! that asks sends [`VERSION`] first on every connection.
//!
//! The content of a save follows its message without a frame of its own: the
//! number of every page, 4 bytes each, then every page.

use std::io;
use std::path::PathBuf;

use iso4_storage::{Error, LinkError, Page, Refusal, SaveHead, StoreId, WorkerId, PAGE_SIZE};

use crate::ProcessStart;

pub const VERSION: [u8; 4] = *b"i4s1";

/// The longest message of a sandbox process.
pub const MAX_REQUEST: usize = 64;
/// The longest message on the control socket: an attach with many workers.
pub const MAX_CONTROL: usize = 1024 * 1024;
/// The longest answer: a page, or an error with a path in it.
pub const MAX_ANSWER: usize = 16 * 1024;
const MAX_TEXT: usize = 4096;

/// What a sandbox process can ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// Comes first and only once.
    Open {
        worker: WorkerId,
        store: StoreId,
        owner: u64,
    },
    Read {
        page: u32,
    },
    Save(SaveHead),
}

/// What only the control socket takes, one per connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlRequest {
    CreateWorker,
    CreateStore(WorkerId),
    Claim(WorkerId, StoreId),
    DeleteStore(WorkerId, StoreId),
    Attach(Attach),
}

/// A started sandbox process and what it may use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attach {
    /// Unique for each start of a process.
    pub name: String,
    pub process: ProcessStart,
    /// Where the process bound its endpoint.
    pub socket: PathBuf,
    pub workers: Vec<WorkerId>,
}

#[derive(Debug)]
pub enum Answer {
    Opened { last: u64, size: u32 },
    Page(Box<Page>),
    Saved(u64),
    Worker(WorkerId),
    Store(StoreId),
    Owner(u64),
    Done,
    Failed(Error),
}

/// Appends one message.
fn frame(out: &mut Vec<u8>, kind: u8, content: &[&[u8]]) {
    let len = 1 + content.iter().map(|part| part.len()).sum::<usize>();
    out.extend((len as u32).to_le_bytes());
    out.push(kind);
    for part in content {
        out.extend(*part);
    }
}

impl Request {
    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Self::Open {
                worker,
                store,
                owner,
            } => frame(
                out,
                0x01,
                &[worker.bytes(), store.bytes(), &owner.to_le_bytes()],
            ),
            Self::Read { page } => frame(out, 0x02, &[&page.to_le_bytes()]),
            Self::Save(head) => frame(
                out,
                0x03,
                &[
                    head.store.bytes(),
                    &head.owner.to_le_bytes(),
                    &head.last.to_le_bytes(),
                    &head.size.to_le_bytes(),
                    &head.count.to_le_bytes(),
                ],
            ),
        }
    }

    /// `message` is what the length counts.
    pub fn decode(message: &[u8]) -> Option<Self> {
        let mut from = Fields(message);
        let request = match from.u8()? {
            0x01 => Self::Open {
                worker: from.worker()?,
                store: from.store()?,
                owner: from.u64()?,
            },
            0x02 => Self::Read { page: from.u32()? },
            0x03 => Self::Save(SaveHead {
                store: from.store()?,
                owner: from.u64()?,
                last: from.u64()?,
                size: from.u32()?,
                count: from.u32()?,
            }),
            _ => return None,
        };
        from.end(request)
    }
}

/// How many bytes follow a [`Request::Save`].
pub fn content_len(head: &SaveHead) -> u64 {
    u64::from(head.count) * (4 + PAGE_SIZE as u64)
}

impl ControlRequest {
    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Self::CreateWorker => frame(out, 0x10, &[]),
            Self::CreateStore(worker) => frame(out, 0x11, &[worker.bytes()]),
            Self::Claim(worker, store) => frame(out, 0x12, &[worker.bytes(), store.bytes()]),
            Self::DeleteStore(worker, store) => frame(out, 0x13, &[worker.bytes(), store.bytes()]),
            Self::Attach(attach) => {
                use std::os::unix::ffi::OsStrExt as _;
                let socket = attach.socket.as_os_str().as_bytes();
                let workers: Vec<u8> = attach.workers.iter().flat_map(|w| *w.bytes()).collect();
                frame(
                    out,
                    0x14,
                    &[
                        &attach.process.pid.to_le_bytes(),
                        &attach.process.started.to_le_bytes(),
                        &(attach.name.len() as u32).to_le_bytes(),
                        attach.name.as_bytes(),
                        &(socket.len() as u32).to_le_bytes(),
                        socket,
                        &workers,
                    ],
                );
            }
        }
    }

    pub fn decode(message: &[u8]) -> Option<Self> {
        let mut from = Fields(message);
        let request = match from.u8()? {
            0x10 => Self::CreateWorker,
            0x11 => Self::CreateStore(from.worker()?),
            0x12 => Self::Claim(from.worker()?, from.store()?),
            0x13 => Self::DeleteStore(from.worker()?, from.store()?),
            0x14 => {
                let process = ProcessStart {
                    pid: from.u32()?,
                    started: from.u64()?,
                };
                let name = String::from_utf8(from.text()?.into()).ok()?;
                let socket = from.path()?;
                let mut workers = Vec::new();
                while !from.0.is_empty() {
                    workers.push(from.worker()?);
                }
                Self::Attach(Attach {
                    name,
                    process,
                    socket,
                    workers,
                })
            }
            _ => return None,
        };
        from.end(request)
    }
}

impl Answer {
    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Self::Opened { last, size } => {
                frame(out, 0x81, &[&last.to_le_bytes(), &size.to_le_bytes()]);
            }
            Self::Page(page) => frame(out, 0x82, &[&**page]),
            Self::Saved(number) => frame(out, 0x83, &[&number.to_le_bytes()]),
            Self::Worker(worker) => frame(out, 0x90, &[worker.bytes()]),
            Self::Store(store) => frame(out, 0x91, &[store.bytes()]),
            Self::Owner(owner) => frame(out, 0x92, &[&owner.to_le_bytes()]),
            Self::Done => frame(out, 0x93, &[]),
            Self::Failed(e) => frame(out, 0xff, &[&encode_error(e)]),
        }
    }

    pub fn decode(message: &[u8]) -> Option<Self> {
        let mut from = Fields(message);
        let answer = match from.u8()? {
            0x81 => Self::Opened {
                last: from.u64()?,
                size: from.u32()?,
            },
            0x82 => Self::Page(Box::new(from.array()?)),
            0x83 => Self::Saved(from.u64()?),
            0x90 => Self::Worker(from.worker()?),
            0x91 => Self::Store(from.store()?),
            0x92 => Self::Owner(from.u64()?),
            0x93 => Self::Done,
            0xff => Self::Failed(decode_error(&mut from)?),
            _ => return None,
        };
        from.end(answer)
    }
}

fn encode_error(e: &Error) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut out = Vec::new();
    let mut put = |kind: u8, content: &[&[u8]]| {
        out.push(kind);
        for part in content {
            out.extend(*part);
        }
    };
    let text = |text: &[u8]| {
        let text = &text[..text.len().min(MAX_TEXT)];
        [&(text.len() as u32).to_le_bytes(), text].concat()
    };
    match e {
        Error::Refused(Refusal::WrongStore { session, save }) => {
            put(1, &[session.bytes(), save.bytes()]);
        }
        Error::Refused(Refusal::Deleted) => put(2, &[]),
        Error::Refused(Refusal::NeverClaimed) => put(3, &[]),
        Error::Refused(Refusal::OldOwner { given, current }) => {
            put(4, &[&given.to_le_bytes(), &current.to_le_bytes()]);
        }
        Error::Refused(Refusal::WrongLast { given, current }) => {
            put(5, &[&given.to_le_bytes(), &current.to_le_bytes()]);
        }
        Error::Refused(Refusal::PageOutOfRange { page, size }) => {
            put(6, &[&page.to_le_bytes(), &size.to_le_bytes()]);
        }
        Error::NoSuchWorker => put(7, &[]),
        Error::NoSuchStore => put(8, &[]),
        Error::InUse => put(9, &[]),
        Error::UnknownFormat { file, version } => put(
            10,
            &[&version.to_le_bytes(), &text(file.as_os_str().as_bytes())],
        ),
        Error::Damaged { file, what } => put(
            11,
            &[&text(what.as_bytes()), &text(file.as_os_str().as_bytes())],
        ),
        Error::DiskFull => put(14, &[]),
        Error::Broken => put(12, &[]),
        Error::Io(e) => put(
            13,
            &[
                &e.raw_os_error().unwrap_or(0).to_le_bytes(),
                &text(e.to_string().as_bytes()),
            ],
        ),
        Error::Link(e) => match e {
            LinkError::NotAllowed => put(20, &[]),
            LinkError::TooManyOpen => put(21, &[]),
            LinkError::OtherVersion => put(22, &[]),
            LinkError::WrongProcess => put(23, &[]),
            LinkError::AlreadyAttached => put(24, &[]),
            LinkError::Lost => put(25, &[]),
            LinkError::TimedOut => put(26, &[]),
            LinkError::Unconfirmed { save } => put(27, &[&save.to_le_bytes()]),
        },
    }
    out
}

fn decode_error(from: &mut Fields<'_>) -> Option<Error> {
    Some(match from.u8()? {
        1 => Refusal::WrongStore {
            session: from.store()?,
            save: from.store()?,
        }
        .into(),
        2 => Refusal::Deleted.into(),
        3 => Refusal::NeverClaimed.into(),
        4 => Refusal::OldOwner {
            given: from.u64()?,
            current: from.u64()?,
        }
        .into(),
        5 => Refusal::WrongLast {
            given: from.u64()?,
            current: from.u64()?,
        }
        .into(),
        6 => Refusal::PageOutOfRange {
            page: from.u32()?,
            size: from.u32()?,
        }
        .into(),
        7 => Error::NoSuchWorker,
        8 => Error::NoSuchStore,
        9 => Error::InUse,
        10 => Error::UnknownFormat {
            version: from.u32()?,
            file: from.path()?,
        },
        11 => Error::Damaged {
            what: String::from_utf8_lossy(from.text()?).into_owned().into(),
            file: from.path()?,
        },
        12 => Error::Broken,
        14 => Error::DiskFull,
        13 => {
            let code = i32::from_le_bytes(from.array()?);
            let text = String::from_utf8_lossy(from.text()?).into_owned();
            Error::Io(if code == 0 {
                io::Error::other(text)
            } else {
                io::Error::from_raw_os_error(code)
            })
        }
        20 => LinkError::NotAllowed.into(),
        21 => LinkError::TooManyOpen.into(),
        22 => LinkError::OtherVersion.into(),
        23 => LinkError::WrongProcess.into(),
        24 => LinkError::AlreadyAttached.into(),
        25 => LinkError::Lost.into(),
        26 => LinkError::TimedOut.into(),
        27 => LinkError::Unconfirmed { save: from.u64()? }.into(),
        _ => return None,
    })
}

/// What is left of a message. `None` once it is too short.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (field, rest) = self.0.split_first_chunk()?;
        self.0 = rest;
        Some(*field)
    }

    fn u8(&mut self) -> Option<u8> {
        self.array().map(|[byte]| byte)
    }

    fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_le_bytes)
    }

    fn worker(&mut self) -> Option<WorkerId> {
        self.array().map(WorkerId::from_bytes)
    }

    fn store(&mut self) -> Option<StoreId> {
        self.array().map(StoreId::from_bytes)
    }

    fn text(&mut self) -> Option<&'a [u8]> {
        let len = self.u32()? as usize;
        let (text, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(text)
    }

    fn path(&mut self) -> Option<PathBuf> {
        use std::os::unix::ffi::OsStrExt as _;
        Some(std::ffi::OsStr::from_bytes(self.text()?).into())
    }

    /// The result, if nothing is left over.
    fn end<T>(&self, result: T) -> Option<T> {
        self.0.is_empty().then_some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker(n: u8) -> WorkerId {
        WorkerId::from_bytes([n; 16])
    }

    fn store(n: u8) -> StoreId {
        StoreId::from_bytes([n; 16])
    }

    fn errors() -> Vec<Error> {
        vec![
            Refusal::WrongStore {
                session: store(1),
                save: store(2),
            }
            .into(),
            Refusal::Deleted.into(),
            Refusal::NeverClaimed.into(),
            Refusal::OldOwner {
                given: 1,
                current: u64::MAX,
            }
            .into(),
            Refusal::WrongLast {
                given: 3,
                current: 4,
            }
            .into(),
            Refusal::PageOutOfRange { page: 5, size: 6 }.into(),
            Error::NoSuchWorker,
            Error::NoSuchStore,
            Error::InUse,
            Error::UnknownFormat {
                file: "/a/b".into(),
                version: 7,
            },
            Error::Damaged {
                file: "/a/c".into(),
                what: "it is too short".into(),
            },
            Error::Broken,
            Error::DiskFull,
            Error::Io(io::Error::from_raw_os_error(28)),
            Error::Io(io::Error::other("something else")),
            LinkError::NotAllowed.into(),
            LinkError::TooManyOpen.into(),
            LinkError::OtherVersion.into(),
            LinkError::WrongProcess.into(),
            LinkError::AlreadyAttached.into(),
            LinkError::Lost.into(),
            LinkError::TimedOut.into(),
            LinkError::Unconfirmed { save: 8 }.into(),
        ]
    }

    fn requests() -> Vec<Request> {
        vec![
            Request::Open {
                worker: worker(1),
                store: store(2),
                owner: 3,
            },
            Request::Read { page: 4 },
            Request::Save(SaveHead {
                store: store(5),
                owner: 6,
                last: 7,
                size: 8,
                count: 9,
            }),
        ]
    }

    fn control_requests() -> Vec<ControlRequest> {
        let attach = |workers| {
            ControlRequest::Attach(Attach {
                name: "1.2".into(),
                process: ProcessStart { pid: 3, started: 4 },
                socket: "/run/x/storage".into(),
                workers,
            })
        };
        vec![
            ControlRequest::CreateWorker,
            ControlRequest::CreateStore(worker(1)),
            ControlRequest::Claim(worker(1), store(2)),
            ControlRequest::DeleteStore(worker(1), store(2)),
            attach(vec![]),
            attach(vec![worker(1), worker(2)]),
        ]
    }

    /// The message without its length, which must be right.
    fn message(encode: impl Fn(&mut Vec<u8>)) -> Vec<u8> {
        let mut out = Vec::new();
        encode(&mut out);
        let message = out.split_off(4);
        assert_eq!(out, (message.len() as u32).to_le_bytes());
        message
    }

    #[test]
    fn every_message_reads_back() {
        for request in requests() {
            let message = message(|out| request.encode(out));
            assert!(message.len() <= MAX_REQUEST);
            assert_eq!(Request::decode(&message), Some(request));
        }
        for request in control_requests() {
            let message = message(|out| request.encode(out));
            assert_eq!(ControlRequest::decode(&message), Some(request));
        }
        let answers = [
            Answer::Opened { last: 1, size: 2 },
            Answer::Page(Box::new([3; PAGE_SIZE])),
            Answer::Saved(4),
            Answer::Worker(worker(5)),
            Answer::Store(store(6)),
            Answer::Owner(7),
            Answer::Done,
        ];
        for answer in answers
            .into_iter()
            .chain(errors().into_iter().map(Answer::Failed))
        {
            let message = message(|out| answer.encode(out));
            assert!(message.len() <= MAX_ANSWER);
            let back = Answer::decode(&message).unwrap();
            assert_eq!(format!("{back:?}"), format!("{answer:?}"));
        }
    }

    #[test]
    fn a_message_of_another_length_is_no_message() {
        let mut messages: Vec<Vec<u8>> = Vec::new();
        messages.extend(requests().iter().map(|r| message(|out| r.encode(out))));
        // Without workers: with some, a shorter one is another attach.
        messages.extend(
            control_requests()[..5]
                .iter()
                .map(|r| message(|out| r.encode(out))),
        );
        for message in messages {
            let known =
                |m: &[u8]| Request::decode(m).is_some() || ControlRequest::decode(m).is_some();
            assert!(known(&message));
            for len in 0..message.len() {
                assert!(!known(&message[..len]), "{len} of {message:?}");
            }
            assert!(!known(&[&message[..], &[0]].concat()));
        }
    }

    #[test]
    fn random_bytes_are_never_read_past_their_end() {
        // SplitMix64.
        let mut n = 0u64;
        let mut next = || {
            n = n.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let z = (n ^ (n >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z ^ (z >> 27)
        };
        for _ in 0..200_000 {
            let len = next() % 80;
            let mut bytes: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            if let Some(first) = bytes.first_mut() {
                *first =
                    [1, 2, 3, 0x10, 0x11, 0x12, 0x13, 0x14, 0x81, 0xff][(next() % 10) as usize];
            }
            let _ = Request::decode(&bytes);
            let _ = ControlRequest::decode(&bytes);
            let _ = Answer::decode(&bytes);
        }
    }
}
