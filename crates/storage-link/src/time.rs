//! Connecting, reading and writing a socket up to a point in time.

use std::io::{self, ErrorKind, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use iso4_storage::{Error, LinkError};

/// Until when the caller waits for storage. Clones share it: keep one, and set
/// it anew before each call that may use the database.
#[derive(Clone, Debug)]
pub struct Deadline(Arc<Mutex<Instant>>);

impl Deadline {
    pub fn new(at: Instant) -> Self {
        Self(Arc::new(Mutex::new(at)))
    }

    pub fn set(&self, at: Instant) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = at;
    }

    /// The time that is left, never zero.
    pub(crate) fn left(&self) -> Result<Duration, LinkError> {
        let at = *self.0.lock().unwrap_or_else(PoisonError::into_inner);
        at.checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or(LinkError::TimedOut)
    }
}

/// Connects to the socket at `path`. A listener that takes no connections lets
/// others wait once enough of them do. The stream keeps a write timeout.
pub fn connect(path: &Path, deadline: &Deadline) -> Result<UnixStream, Error> {
    let address = address(path)?;
    loop {
        let stream = new_socket()?;
        // It holds for the connect as well.
        stream.set_write_timeout(Some(deadline.left()?))?;
        // SAFETY: a valid socket, and a pointer to a local of the stated size.
        let connected = unsafe {
            libc::connect(
                stream.as_raw_fd(),
                (&raw const address).cast(),
                size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if connected == 0 {
            return Ok(stream);
        }
        let e = io::Error::last_os_error();
        match e.kind() {
            ErrorKind::Interrupted => {}
            ErrorKind::WouldBlock | ErrorKind::TimedOut => return Err(LinkError::TimedOut.into()),
            _ => return Err(e.into()),
        }
    }
}

fn address(path: &Path) -> io::Result<libc::sockaddr_un> {
    // SAFETY: plain numbers, for which zeros are valid.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let path = path.as_os_str().as_bytes();
    // A zero has to follow the path.
    if path.is_empty() || path.contains(&0) || path.len() >= address.sun_path.len() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "no path for a socket",
        ));
    }
    for (to, from) in address.sun_path.iter_mut().zip(path) {
        *to = *from as libc::c_char;
    }
    Ok(address)
}

/// Closed on exec.
fn new_socket() -> io::Result<UnixStream> {
    #[cfg(target_os = "linux")]
    let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let kind = libc::SOCK_STREAM;
    // SAFETY: takes no pointers.
    let fd = unsafe { libc::socket(libc::AF_UNIX, kind, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new descriptor that nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    #[cfg(not(target_os = "linux"))]
    // SAFETY: a valid descriptor, and no pointers.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd.into())
}

fn failed(e: &io::Error) -> Result<(), LinkError> {
    match e.kind() {
        ErrorKind::Interrupted => Ok(()),
        ErrorKind::WouldBlock | ErrorKind::TimedOut => Err(LinkError::TimedOut),
        _ => Err(LinkError::Lost),
    }
}

pub(crate) fn send(
    mut stream: &UnixStream,
    mut bytes: &[u8],
    deadline: &Deadline,
) -> Result<(), LinkError> {
    while !bytes.is_empty() {
        let left = deadline.left()?;
        let sent = stream
            .set_write_timeout(Some(left))
            .and_then(|()| stream.write(bytes));
        match sent {
            Ok(len) => bytes = &bytes[len..],
            Err(e) => failed(&e)?,
        }
    }
    Ok(())
}

pub(crate) fn receive(
    mut stream: &UnixStream,
    mut out: &mut [u8],
    deadline: &Deadline,
) -> Result<(), LinkError> {
    while !out.is_empty() {
        let left = deadline.left()?;
        let read = stream
            .set_read_timeout(Some(left))
            .and_then(|()| stream.read(out));
        match read {
            Ok(0) => return Err(LinkError::Lost),
            Ok(len) => out = &mut out[len..],
            Err(e) => failed(&e)?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_that_fits_no_address_is_an_error() {
        let deadline = Deadline::new(Instant::now() + Duration::from_secs(5));
        let long = "x".repeat(200);
        for path in ["", "a\0b", &long] {
            assert!(matches!(
                connect(Path::new(path), &deadline),
                Err(Error::Io(e)) if e.kind() == ErrorKind::InvalidInput
            ));
        }
    }
}
