//! One connection of a sandbox process: one open store, one request at a time.

use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use iso4_storage::{Error, LinkError, SaveHead, Session, Storage, StoreId, WorkerId, PAGE_SIZE};
use iso4_storage_link::message::{content_len, Answer, Request, MAX_REQUEST, VERSION};

use crate::process::Process;

/// How much of a refused save is thrown away at once.
const DISCARD: usize = 16 * 1024;

/// After an error of the connection itself, which includes a message that is
/// none, nothing more is read: the connection ends.
#[derive(Debug)]
pub struct Connection {
    from: BufReader<UnixStream>,
    stall: Duration,
}

impl Connection {
    pub fn new(stream: UnixStream, stall: Duration) -> Self {
        Self {
            from: BufReader::with_capacity(4096, stream),
            stall,
        }
    }

    /// `None` if the other side is of another version.
    pub fn first_request(&mut self) -> io::Result<Option<Request>> {
        self.from.get_ref().set_write_timeout(Some(self.stall))?;
        let until = self.begin()?;
        let mut version = [0; VERSION.len()];
        self.read_exact(&mut version, until)?;
        if version != VERSION {
            return Ok(None);
        }
        self.message(until).map(Some)
    }

    pub fn answer(&mut self, answer: &Answer) -> io::Result<()> {
        let mut out = Vec::new();
        answer.encode(&mut out);
        self.from.get_mut().write_all(&out)
    }

    /// Opens the store and answers until the other side closes.
    pub fn serve(
        mut self,
        process: &Process,
        storage: &Storage,
        worker: WorkerId,
        store: StoreId,
        owner: u64,
    ) {
        let opened = if process.may_use(worker) {
            let _working = process.work();
            storage.open_store(worker, store, owner)
        } else {
            Err(LinkError::NotAllowed.into())
        };
        let mut session = match opened {
            Ok(session) => session,
            Err(e) => {
                let _ = self.answer(&Answer::Failed(e));
                return;
            }
        };
        let opened = Answer::Opened {
            last: session.last(),
            size: session.size(),
        };
        // The end of the connection is the end of the session, whatever it was.
        let _ = self
            .answer(&opened)
            .and_then(|()| self.requests(process, &mut session));
        // Lets go of the store before the other side sees the end.
        drop(session);
    }

    fn requests(&mut self, process: &Process, session: &mut Session) -> io::Result<()> {
        loop {
            let until = self.begin()?;
            let answer = match self.message(until)? {
                Request::Open { .. } => return Err(io::ErrorKind::InvalidData.into()),
                Request::Read { page } => {
                    let mut out = Box::new([0; PAGE_SIZE]);
                    let _working = process.work();
                    session.read(page, &mut out).map(|()| Answer::Page(out))
                }
                Request::Save(head) => self.save(process, session, head)?.map(Answer::Saved),
            };
            self.answer(&answer.unwrap_or_else(Answer::Failed))?;
        }
    }

    /// Takes in a whole save, also one that is refused, so that what follows is
    /// the next request.
    fn save(
        &mut self,
        process: &Process,
        session: &mut Session,
        head: SaveHead,
    ) -> io::Result<Result<u64, Error>> {
        let mut left = content_len(&head);
        let saved = self.take_save(process, session, head, &mut left)?;
        if saved.is_err() {
            let mut out = [0; DISCARD];
            let mut until = Instant::now() + self.stall;
            while left > 0 {
                let part = out.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                self.read_exact(&mut out[..part], until)?;
                left -= part as u64;
                until = Instant::now() + self.stall;
            }
        }
        Ok(saved)
    }

    fn take_save(
        &mut self,
        process: &Process,
        session: &mut Session,
        head: SaveHead,
        left: &mut u64,
    ) -> io::Result<Result<u64, Error>> {
        /// Tells an error of the store, which is the answer, from one of the
        /// connection.
        macro_rules! stored {
            ($result:expr) => {
                match $result {
                    Ok(value) => value,
                    Err(e) => return Ok(Err(e)),
                }
            };
        }
        let mut incoming = stored!(session.begin_save(head));
        let mut until = Instant::now() + self.stall;
        loop {
            let space = incoming.space();
            if space.is_empty() {
                break;
            }
            let len = self.read(space, until)?;
            *left -= len as u64;
            if stored!(incoming.filled(len)) {
                // Another save of this process may be ahead, and slow.
                stored!(incoming.wait_turn());
                let _working = process.work();
                stored!(incoming.write());
                until = Instant::now() + self.stall;
            }
        }
        let _working = process.work();
        Ok(incoming.finish())
    }

    /// Waits for the next message as long as it takes, and returns until when
    /// all of it must be there.
    fn begin(&mut self) -> io::Result<Instant> {
        if self.from.buffer().is_empty() {
            self.from.get_ref().set_read_timeout(None)?;
            while let Err(e) = self.from.fill_buf() {
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
        Ok(Instant::now() + self.stall)
    }

    fn message(&mut self, until: Instant) -> io::Result<Request> {
        let mut len = [0; 4];
        self.read_exact(&mut len, until)?;
        let len = u32::from_le_bytes(len) as usize;
        let mut message = [0; MAX_REQUEST];
        let message = message.get_mut(..len).ok_or(io::ErrorKind::InvalidData)?;
        self.read_exact(message, until)?;
        Request::decode(message).ok_or_else(|| io::ErrorKind::InvalidData.into())
    }

    fn read_exact(&mut self, mut out: &mut [u8], until: Instant) -> io::Result<()> {
        while !out.is_empty() {
            let len = self.read(out, until)?;
            out = &mut out[len..];
        }
        Ok(())
    }

    /// At least one byte.
    fn read(&mut self, out: &mut [u8], until: Instant) -> io::Result<usize> {
        loop {
            if self.from.buffer().is_empty() {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                self.from.get_ref().set_read_timeout(Some(left))?;
            }
            match self.from.read(out) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                read => return read,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixListener;
    use std::os::unix::thread::JoinHandleExt as _;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;

    use super::*;

    const LONG: Duration = Duration::from_secs(20);

    /// What `of` returns, which must come soon.
    fn soon<T: Send + 'static>(of: impl FnOnce() -> T + Send + 'static) -> T {
        let (done, is_done) = mpsc::channel();
        std::thread::spawn(move || done.send(of()));
        is_done.recv_timeout(LONG / 2).unwrap()
    }

    /// Reading from a socket that listens fails every time.
    #[test]
    fn a_lasting_error_ends_a_connection_at_once() {
        for begins in [true, false] {
            let kind = soon(move || {
                let path = std::env::temp_dir()
                    .join(format!("iso4-lasting-{begins}-{}", std::process::id()));
                let _ = std::fs::remove_file(&path);
                let listener = UnixListener::bind(&path).unwrap();
                std::fs::remove_file(&path).unwrap();
                let stream = UnixStream::from(OwnedFd::from(listener));
                let mut connection = Connection::new(stream, LONG);
                if begins {
                    connection.begin().unwrap_err().kind()
                } else {
                    let until = Instant::now() + LONG;
                    connection.read(&mut [0], until).unwrap_err().kind()
                }
            });
            assert_ne!(kind, io::ErrorKind::TimedOut);
        }
    }

    #[test]
    fn a_message_that_has_begun_has_time_to_come() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        theirs.write_all(&[1]).unwrap();
        let before = Instant::now();
        let until = Connection::new(ours, LONG).begin().unwrap();
        assert!(until >= before + LONG);
    }

    #[test]
    fn a_signal_does_not_end_a_read() {
        static CAME: AtomicU32 = AtomicU32::new(0);
        extern "C" fn counts(_: libc::c_int) {
            CAME.fetch_add(1, Ordering::Relaxed);
        }
        let handler: extern "C" fn(libc::c_int) = counts;
        // SAFETY: zeros are a valid `sigaction`: no flags, so a read is not
        // started again by the system. The handler only counts.
        let set = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handler as libc::sighandler_t;
            libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut())
        };
        assert_eq!(set, 0);
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let (ready, begun) = mpsc::sync_channel(0);
        let reads = std::thread::spawn(move || {
            let mut connection = Connection::new(ours, LONG);
            ready.send(()).unwrap();
            connection
                .read_exact(&mut [0], Instant::now() + LONG)
                .unwrap();
            let until = Instant::now() + Duration::from_millis(300);
            loop {
                // A wait that ran out may be reported before its end.
                match connection.read(&mut [0], until).unwrap_err().kind() {
                    io::ErrorKind::WouldBlock => {}
                    kind => return kind,
                }
            }
        });
        begun.recv_timeout(LONG).unwrap();
        let until = Instant::now() + LONG;
        let mut sent = false;
        while !reads.is_finished() {
            assert!(Instant::now() < until);
            // SAFETY: a thread that was not joined yet.
            unsafe { libc::pthread_kill(reads.as_pthread_t(), libc::SIGUSR1) };
            // Only now can the first read finish and the short timeout start.
            if !sent && CAME.load(Ordering::Relaxed) >= 2 {
                theirs.write_all(&[1]).unwrap();
                sent = true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(reads.join().unwrap(), io::ErrorKind::TimedOut);
        assert!(CAME.load(Ordering::Relaxed) > 1);
    }
}
