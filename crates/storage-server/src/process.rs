//! One attached sandbox process.

use std::io;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use iso4_storage::{Error, LinkError, Storage, WorkerId};
use iso4_storage_link::message::{Answer, Attach, Request};
use iso4_storage_link::{Deadline, ProcessStart};

use crate::connection::Connection;
use crate::Limits;

/// A pause before a process that dropped its unused connection gets another.
const PAUSE: Duration = Duration::from_millis(50);

/// How long an open waits for the end of a connection that was just closed.
const CLOSING: Duration = Duration::from_millis(100);

#[derive(Debug)]
pub struct Process {
    attach: Attach,
    limits: Limits,
    open: Places,
    at_work: Places,
}

impl Process {
    pub fn new(attach: Attach, limits: Limits) -> Self {
        Self {
            attach,
            limits,
            open: Places::new(limits.open),
            at_work: Places::new(limits.at_work),
        }
    }

    pub fn name(&self) -> &str {
        &self.attach.name
    }

    pub fn may_use(&self, worker: WorkerId) -> bool {
        self.attach.workers.contains(&worker)
    }

    /// A place among the requests that are worked on. Never wait for the
    /// process while holding one.
    pub fn work(&self) -> Place<'_> {
        self.at_work.take()
    }

    /// Connects to the socket of the process and makes sure it is its own. The
    /// path alone proves nothing: something else may lie there by now.
    pub fn connect(&self) -> Result<UnixStream, Error> {
        let limit = Deadline::new(Instant::now() + self.limits.stall);
        let stream = iso4_storage_link::connect(&self.attach.socket, &limit)?;
        if !belongs_to(&stream, self.attach.process)? {
            return Err(LinkError::WrongProcess.into());
        }
        Ok(stream)
    }

    /// Keeps one unused connection at the process and serves each one it takes,
    /// until the process is gone.
    pub fn serve(self: &Arc<Self>, storage: &Storage, first: UnixStream)
    where
        Storage: Sync,
    {
        let mut next = Some(first);
        std::thread::scope(|connections| loop {
            let stream = match next.take().map_or_else(|| self.connect(), Ok) {
                Ok(stream) => stream,
                Err(e) if is_gone(&e) => break,
                Err(e) => {
                    crate::log(format_args!("process {}: {e}", self.name()));
                    std::thread::sleep(PAUSE);
                    continue;
                }
            };
            let mut connection = Connection::new(stream, self.limits.stall);
            let request = match connection.first_request() {
                Ok(Some(request)) => request,
                Ok(None) => {
                    let _ = connection.answer(&Answer::Failed(LinkError::OtherVersion.into()));
                    std::thread::sleep(PAUSE);
                    continue;
                }
                Err(_) => {
                    std::thread::sleep(PAUSE);
                    continue;
                }
            };
            let Request::Open {
                worker,
                store,
                owner,
            } = request
            else {
                std::thread::sleep(PAUSE);
                continue;
            };
            let Some(place) = self.open.take_within(CLOSING) else {
                let _ = connection.answer(&Answer::Failed(LinkError::TooManyOpen.into()));
                continue;
            };
            let spawned = std::thread::Builder::new()
                .name("connection".into())
                .spawn_scoped(connections, move || {
                    let _place = place;
                    connection.serve(self, storage, worker, store, owner);
                });
            if let Err(e) = spawned {
                crate::log(format_args!("process {}: {e}", self.name()));
                std::thread::sleep(PAUSE);
            }
        });
    }
}

/// Nobody listens there any more, or somebody else does.
fn is_gone(e: &Error) -> bool {
    match e {
        Error::Io(e) => matches!(
            e.kind(),
            io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
        ),
        e => matches!(e, Error::Link(LinkError::WrongProcess)),
    }
}

/// Whether the process that listens at the other end is this one.
#[cfg(target_os = "linux")]
fn belongs_to(stream: &UnixStream, process: ProcessStart) -> io::Result<bool> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: zeroed credentials, filled by the kernel.
    let mut peer: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: a valid socket, and pointers to locals of the stated size.
    let got = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut peer).cast(),
            &mut len,
        )
    };
    if got != 0 {
        return Err(io::Error::last_os_error());
    }
    if peer.pid as u32 != process.pid {
        return Ok(false);
    }
    // The number alone could belong to a later process by now.
    match ProcessStart::of(process.pid) {
        Ok(now) => Ok(now == process),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Only Linux has the sandbox lock and this check.
#[cfg(not(target_os = "linux"))]
fn belongs_to(_: &UnixStream, _: ProcessStart) -> io::Result<bool> {
    Ok(true)
}

/// A number of places, each taken by one at a time.
#[derive(Debug)]
struct Places {
    free: Mutex<usize>,
    freed: Condvar,
}

impl Places {
    fn new(count: usize) -> Self {
        Self {
            free: Mutex::new(count),
            freed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, usize> {
        self.free.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take(&self) -> Place<'_> {
        let mut free = self
            .freed
            .wait_while(self.lock(), |free| *free == 0)
            .unwrap_or_else(PoisonError::into_inner);
        *free -= 1;
        Place(self)
    }

    fn take_within(&self, limit: Duration) -> Option<Place<'_>> {
        let (mut free, _) = self
            .freed
            .wait_timeout_while(self.lock(), limit, |free| *free == 0)
            .unwrap_or_else(PoisonError::into_inner);
        *free = free.checked_sub(1)?;
        Some(Place(self))
    }
}

/// Free again when dropped.
#[derive(Debug)]
pub struct Place<'a>(&'a Places);

impl Drop for Place<'_> {
    fn drop(&mut self) {
        *self.0.lock() += 1;
        self.0.freed.notify_one();
    }
}
