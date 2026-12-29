//! The side of the sandbox process.

use std::collections::HashMap;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use iso4_storage::{Error, LinkError, OpenStore, Page, Save, StoreId, WorkerId};

use crate::message::{Answer, Request, MAX_ANSWER, VERSION};
use crate::{time, Deadline};

/// How much of a save is copied for one write to the socket.
const SEND: usize = 64 * 1024;

/// Where the storage program connects to this process. It keeps one unused
/// connection here at all times. Bind it before the filter for system calls,
/// which allows no new socket, and after the file rules, which hold only for
/// threads that start later.
#[derive(Debug)]
pub struct Endpoint {
    shared: Arc<Shared>,
    listener: Option<UnixStream>,
    accepts: Option<JoinHandle<()>>,
}

#[derive(Debug, Default)]
struct Shared {
    /// The newest connection nobody took yet. An older one is of a storage
    /// program that is gone.
    unused: Mutex<Option<UnixStream>>,
    came: Condvar,
    closed: AtomicBool,
    /// Connections with a save that nobody answered in time. It can still happen
    /// until the storage program closes them.
    unconfirmed: Mutex<HashMap<StoreId, Vec<Arc<UnixStream>>>>,
}

impl Shared {
    fn unconfirmed(&self) -> MutexGuard<'_, HashMap<StoreId, Vec<Arc<UnixStream>>>> {
        self.unconfirmed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Closes the connections whose save has ended by now, so that a store nobody
    /// opens again does not keep one for good.
    fn close_ended(&self) {
        self.unconfirmed().retain(|_, streams| {
            streams.retain(|stream| !time::has_ended(stream));
            !streams.is_empty()
        });
    }

    /// Returns once no earlier save of this process can change the store any
    /// more: whoever opens it then sees how the last one ended.
    fn settle(&self, store: StoreId, deadline: &Deadline) -> Result<(), LinkError> {
        loop {
            let first = self
                .unconfirmed()
                .get(&store)
                .and_then(|streams| streams.first().cloned());
            let Some(stream) = first else {
                return Ok(());
            };
            loop {
                match time::receive(&stream, &mut [0], deadline) {
                    // Of the answer, which nobody waits for any more.
                    Ok(()) => {}
                    Err(LinkError::TimedOut) => return Err(LinkError::TimedOut),
                    Err(_) => break,
                }
            }
            let mut unconfirmed = self.unconfirmed();
            if let Some(streams) = unconfirmed.get_mut(&store) {
                streams.retain(|other| !Arc::ptr_eq(other, &stream));
                if streams.is_empty() {
                    unconfirmed.remove(&store);
                }
            }
        }
    }
}

impl Endpoint {
    /// Creates the socket at `path`, which must not exist, in a directory no
    /// other user can enter.
    pub fn bind(path: &Path) -> io::Result<Self> {
        let listener = UnixListener::bind(path)?;
        let shared = Arc::new(Shared::default());
        let to = Arc::clone(&shared);
        let same = UnixStream::from(OwnedFd::from(listener.try_clone()?));
        let accepts = std::thread::Builder::new()
            .name("storage-accept".into())
            .spawn(move || accept(&listener, &to))?;
        Ok(Self {
            shared,
            listener: Some(same),
            accepts: Some(accepts),
        })
    }

    /// Opens a store for `owner`, the number its last claim returned. Waits for
    /// the storage program, also while it starts again, and for the end of a save
    /// that was not answered. `deadline` holds for this and for all that the
    /// session does later.
    pub fn open_store(
        &self,
        worker: WorkerId,
        store: StoreId,
        owner: u64,
        deadline: &Deadline,
    ) -> Result<RemoteSession, Error> {
        let mut request = VERSION.to_vec();
        Request::Open {
            worker,
            store,
            owner,
        }
        .encode(&mut request);
        self.shared.close_ended();
        self.shared.settle(store, deadline)?;
        loop {
            let stream = self.connection(deadline)?;
            let mut buffer = Vec::new();
            let answer = time::send(&stream, &request, deadline)
                .map_err(Error::from)
                .and_then(|()| answer(&stream, &mut buffer, deadline));
            return match answer {
                Ok(Answer::Opened { last, size }) => Ok(RemoteSession {
                    stream: Arc::new(stream),
                    shared: Arc::clone(&self.shared),
                    unconfirmed: false,
                    buffer: Mutex::new(buffer),
                    deadline: deadline.clone(),
                    store,
                    owner,
                    last,
                    size,
                }),
                // Of a storage program that ended since; the next one follows.
                Err(Error::Link(LinkError::Lost)) => continue,
                Ok(_) => Err(LinkError::Lost.into()),
                Err(e) => Err(e),
            };
        }
    }

    fn connection(&self, deadline: &Deadline) -> Result<UnixStream, LinkError> {
        let mut unused = self
            .shared
            .unused
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(stream) = unused.take() {
                return Ok(stream);
            }
            unused = self
                .shared
                .came
                .wait_timeout(unused, deadline.look_again()?)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

fn accept(listener: &UnixListener, shared: &Shared) {
    loop {
        let accepted = listener.accept();
        if shared.closed.load(Ordering::Relaxed) {
            return;
        }
        match accepted {
            Ok((stream, _)) => {
                let mut unused = shared.unused.lock().unwrap_or_else(PoisonError::into_inner);
                *unused = Some(stream);
                shared.came.notify_one();
            }
            // Out of file descriptors, for example.
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Relaxed);
        // Ends the wait for a connection. Where the system does not do that for
        // a listening socket, the thread stays.
        let woken = self
            .listener
            .take()
            .is_some_and(|l| l.shutdown(std::net::Shutdown::Both).is_ok());
        if let Some(accepts) = self.accepts.take().filter(|_| woken) {
            // It panicked, or it is done.
            let _ = accepts.join();
        }
    }
}

/// Waits for one answer. An error the storage program reports is an `Err`.
pub(crate) fn answer(
    stream: &UnixStream,
    buffer: &mut Vec<u8>,
    deadline: &Deadline,
) -> Result<Answer, Error> {
    let mut len = [0; 4];
    time::receive(stream, &mut len, deadline)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_ANSWER {
        return Err(LinkError::Lost.into());
    }
    buffer.clear();
    buffer.resize(len, 0);
    time::receive(stream, buffer, deadline)?;
    match Answer::decode(buffer) {
        Some(Answer::Failed(e)) => Err(e),
        Some(answer) => Ok(answer),
        None => Err(LinkError::Lost.into()),
    }
}

/// A store opened by one owner, in the storage program. After a lost
/// connection or a missed deadline it answers nothing any more: open the store
/// again.
#[derive(Debug)]
pub struct RemoteSession {
    stream: Arc<UnixStream>,
    shared: Arc<Shared>,
    /// A save was sent and not answered. The stream now belongs to
    /// [`Shared::settle`].
    unconfirmed: bool,
    buffer: Mutex<Vec<u8>>,
    deadline: Deadline,
    store: StoreId,
    owner: u64,
    last: u64,
    size: u32,
}

impl RemoteSession {
    /// Waits until the storage program has let go of the store. Dropping the
    /// session closes it as well, without waiting.
    pub fn close(self) -> Result<(), Error> {
        self.stream.shutdown(std::net::Shutdown::Write)?;
        match time::receive(&self.stream, &mut [0], &self.deadline) {
            Err(LinkError::Lost) => Ok(()),
            Err(e) => Err(e.into()),
            Ok(()) => Err(LinkError::Lost.into()),
        }
    }

    /// An answer to an earlier request must never be taken for a later one's.
    fn end_if_lost(&self, e: Error) -> Error {
        if matches!(e, Error::Link(_)) {
            // It is closed already, or it is now.
            let _ = self.stream.shutdown(std::net::Shutdown::Both);
        }
        e
    }

    fn send_save(&self, save: &Save<'_>, buffer: &mut Vec<u8>) -> Result<(), Error> {
        buffer.clear();
        Request::Save(save.head()?).encode(buffer);
        let mut at = 0;
        loop {
            let start = buffer.len();
            buffer.resize(SEND, 0);
            let len = save.copy(at, &mut buffer[start..]);
            time::send(&self.stream, &buffer[..start + len], &self.deadline)?;
            at += len as u64;
            if start + len < SEND {
                return Ok(());
            }
            buffer.clear();
        }
    }
}

impl OpenStore for RemoteSession {
    fn store(&self) -> StoreId {
        self.store
    }

    fn owner(&self) -> u64 {
        self.owner
    }

    fn last(&self) -> u64 {
        self.last
    }

    fn size(&self) -> u32 {
        self.size
    }

    fn read(&self, page: u32, out: &mut Page) -> Result<(), Error> {
        if self.unconfirmed {
            return Err(LinkError::Lost.into());
        }
        let mut buffer = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
        buffer.clear();
        Request::Read { page }.encode(&mut buffer);
        let answered = time::send(&self.stream, &buffer, &self.deadline)
            .map_err(Error::from)
            .and_then(|()| answer(&self.stream, &mut buffer, &self.deadline));
        match answered {
            Ok(Answer::Page(page)) => {
                *out = *page;
                Ok(())
            }
            Ok(_) => Err(self.end_if_lost(LinkError::Lost.into())),
            Err(e) => Err(self.end_if_lost(e)),
        }
    }

    fn save(&mut self, save: &Save<'_>) -> Result<u64, Error> {
        if self.unconfirmed {
            return Err(LinkError::Lost.into());
        }
        let mut buffer = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
        // Not all of it was sent, so it cannot have been saved.
        self.send_save(save, &mut buffer)
            .map_err(|e| self.end_if_lost(e))?;
        let number = match answer(&self.stream, &mut buffer, &self.deadline) {
            Ok(Answer::Saved(number)) => number,
            Ok(_) | Err(Error::Link(_)) => {
                self.unconfirmed = true;
                // Nothing more comes from here, so the storage program closes
                // it once it is done with the save.
                let _ = self.stream.shutdown(std::net::Shutdown::Write);
                let stream = Arc::clone(&self.stream);
                let mut unconfirmed = self.shared.unconfirmed();
                unconfirmed.entry(self.store).or_default().push(stream);
                let save = save.last.wrapping_add(1);
                return Err(LinkError::Unconfirmed { save }.into());
            }
            Err(e) => return Err(e),
        };
        drop(buffer);
        self.last = number;
        self.size = save.size;
        Ok(number)
    }
}
