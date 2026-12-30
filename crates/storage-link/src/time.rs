//! Connecting, reading and writing a socket up to a point in time.

use std::io::{self, ErrorKind, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use iso4_storage::{Error, LinkError};

/// How often a wait looks whether its deadline has changed.
const LOOK: Duration = Duration::from_millis(100);

/// Until when the caller waits for storage. Clones share it: keep one, and set
/// it anew before each call that may use the database. A time that has passed
/// ends a wait that has begun, within 0.1 s.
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

    /// How long to wait before asking again; never zero.
    pub(crate) fn look_again(&self) -> Result<Duration, LinkError> {
        self.left().map(|left| left.min(LOOK))
    }
}

/// Connects to the socket at `path`. A listener that takes no connections lets
/// others wait once enough of them do. The stream keeps a write timeout.
pub fn connect(path: &Path, deadline: &Deadline) -> Result<UnixStream, Error> {
    let address = address(path)?;
    connect_with(deadline, |stream| {
        // SAFETY: a valid socket, and a pointer to a local of the stated size.
        let connected = unsafe {
            libc::connect(
                stream.as_raw_fd(),
                (&raw const address).cast(),
                size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if connected == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    })
}

fn connect_with(
    deadline: &Deadline,
    mut attempt: impl FnMut(&UnixStream) -> io::Result<()>,
) -> Result<UnixStream, Error> {
    loop {
        let stream = new_socket()?;
        // It holds for the connect as well.
        stream.set_write_timeout(Some(deadline.look_again()?))?;
        let Err(e) = attempt(&stream) else {
            return Ok(stream);
        };
        match e.kind() {
            ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut => {}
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
        // The deadline tells whether to go on.
        ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut => Ok(()),
        _ => Err(LinkError::Lost),
    }
}

pub(crate) fn send(
    mut stream: &UnixStream,
    mut bytes: &[u8],
    deadline: &Deadline,
) -> Result<(), LinkError> {
    while !bytes.is_empty() {
        let left = deadline.look_again()?;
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
        let left = deadline.look_again()?;
        let limited = match stream.set_read_timeout(Some(left)) {
            // macOS refuses it once the other side has closed. What was sent
            // before can still be read, and no read waits any more.
            Err(e) if e.kind() == ErrorKind::InvalidInput => Ok(()),
            limited => limited,
        };
        let read = limited.and_then(|()| stream.read(out));
        match read {
            Ok(0) => return Err(LinkError::Lost),
            Ok(len) => out = &mut out[len..],
            Err(e) => failed(&e)?,
        }
    }
    Ok(())
}

/// Whether the other side has closed it, without waiting. A late answer before
/// the end is dropped.
pub(crate) fn has_ended(stream: &UnixStream) -> bool {
    let mut dropped = [0u8; 64];
    // An answer to a save is short. Whoever sends without end holds nobody here.
    for _ in 0..4 {
        // SAFETY: a valid socket, and a local buffer of the stated size.
        let read = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                dropped.as_mut_ptr().cast(),
                dropped.len(),
                libc::MSG_DONTWAIT,
            )
        };
        match read {
            0 => return true,
            1.. => {}
            _ => match failed(&io::Error::last_os_error()) {
                Ok(()) => return false,
                Err(_) => return true,
            },
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Leaves its error for whoever asks the system for the last one.
    fn fails_with(kind: ErrorKind, failing: impl FnOnce() -> io::Result<()>) {
        assert_eq!(failing().unwrap_err().kind(), kind);
        assert_eq!(io::Error::last_os_error().kind(), kind);
    }

    #[test]
    fn an_interrupted_connect_is_retried() {
        let deadline = Deadline::new(Instant::now() + Duration::from_secs(5));
        let mut attempts = 0;
        connect_with(&deadline, |_| {
            attempts += 1;
            if attempts == 1 {
                Err(ErrorKind::Interrupted.into())
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(attempts, 2);
    }

    /// The error of an earlier call says nothing about this one.
    #[test]
    fn only_the_end_counts_as_ended() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        assert!(!has_ended(&ours));
        (&theirs).write_all(&[1; 100]).unwrap();
        fails_with(ErrorKind::NotFound, || {
            std::fs::File::open("/nothing/here").map(|_| ())
        });
        assert!(!has_ended(&ours));
        drop(theirs);
        let (waits, _other) = UnixStream::pair().unwrap();
        waits.set_nonblocking(true).unwrap();
        fails_with(ErrorKind::WouldBlock, || {
            (&waits).read(&mut [0]).map(|_| ())
        });
        assert!(has_ended(&ours));
    }

    #[test]
    fn what_was_sent_before_the_end_is_received() {
        let deadline = Deadline::new(Instant::now() + Duration::from_secs(5));
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        theirs.write_all(b"abc").unwrap();
        drop(theirs);
        let mut out = [0; 3];
        receive(&ours, &mut out, &deadline).unwrap();
        assert_eq!(&out, b"abc");
        assert_eq!(receive(&ours, &mut [0], &deadline), Err(LinkError::Lost));
    }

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
