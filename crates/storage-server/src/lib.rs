//! The storage program: the only process that opens the files of databases.
//! Several sandbox processes, which do not trust each other, use it at once.
//!
//! It listens on a control socket for whoever starts sandbox processes. An
//! attach names a process start, the socket that process has bound, and the
//! workers it may use. The program then connects to that socket itself, so it
//! knows for each connection whose it is, and nothing in a request can change
//! that.
//!
//! # What one process can cost the others
//!
//! A sandbox process may send anything. Each connection has a thread of its
//! own, and no thread waits for bytes while it holds something another one
//! needs. For each process there is a limit of open databases and of requests
//! worked on at once ([`Limits`]), however many names it is attached under. A message is checked against its longest
//! length before it is read. Saves arrive in bounded pieces, so a small save
//! can fit in memory all at once.
//!
//! The disk is shared: a process that saves much makes saves of others slower.

mod connection;
mod process;

use std::collections::HashMap;
use std::io::{self, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{mpsc, Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use iso4_storage::{Error, LinkError, Storage};
use iso4_storage_link::message::{Answer, Attach, ControlRequest, MAX_CONTROL, VERSION};

use process::Process;

/// What one sandbox process gets, all its names together.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Open databases. One more is refused.
    pub open: usize,
    /// Requests worked on at once; the others wait. A save counts while its
    /// bytes are written, not while they are on their way.
    pub at_work: usize,
    /// How long the next piece of a message that has begun may take, and a
    /// connect to the process.
    pub stall: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            open: 64,
            at_work: 4,
            stall: Duration::from_secs(10),
        }
    }
}

// A full stderr pipe can hold only the writer. New lines may be lost.
type Line = (String, Option<mpsc::Sender<()>>);
static LINES: LazyLock<mpsc::SyncSender<Line>> = LazyLock::new(|| {
    let (send, lines) = mpsc::sync_channel::<Line>(8);
    let _ = std::thread::Builder::new()
        .name("stderr".into())
        .spawn(move || {
            for (line, written) in lines {
                let _ = writeln!(io::stderr(), "[iso4-storage] {line}");
                if let Some(done) = written {
                    let _ = done.send(());
                }
            }
        });
    send
});

/// Give startup and exit messages time to reach stderr before proceeding.
pub fn log(line: std::fmt::Arguments<'_>) {
    let (done, written) = mpsc::channel();
    if LINES.try_send((line.to_string(), Some(done))).is_ok() {
        let _ = written.recv_timeout(Duration::from_millis(100));
    }
}

fn diagnostic(line: std::fmt::Arguments<'_>) {
    let _ = LINES.try_send((line.to_string(), None));
}

#[derive(Debug)]
pub struct Server {
    shared: Arc<Shared>,
    control: UnixListener,
}

#[derive(Debug)]
struct Shared {
    storage: Storage,
    limits: Limits,
    /// The attached processes by name.
    processes: Mutex<HashMap<String, Arc<Process>>>,
}

impl Server {
    /// Takes the data directory and creates the control socket at `control`,
    /// which must not exist. Whoever can enter its directory controls every
    /// store, so it must be closed to other users and to sandbox processes.
    pub fn open(root: &Path, control: &Path, limits: Limits) -> Result<Self, Error> {
        Ok(Self {
            shared: Arc::new(Shared {
                storage: Storage::open(root)?,
                limits,
                processes: Mutex::default(),
            }),
            control: UnixListener::bind(control)?,
        })
    }

    /// Answers until the process ends.
    pub fn run(self) -> ! {
        loop {
            let started = self.control.accept().and_then(|(stream, _)| {
                let shared = Arc::clone(&self.shared);
                std::thread::Builder::new()
                    .name("control".into())
                    .spawn(move || answer_control(&shared, stream))
            });
            if let Err(e) = started {
                diagnostic(format_args!("control socket: {e}"));
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn answer_control(shared: &Arc<Shared>, mut stream: UnixStream) {
    let answer = match read_control(&mut stream, shared.limits.stall) {
        Ok(Some(request)) => control(shared, request).unwrap_or_else(Answer::Failed),
        Ok(None) => Answer::Failed(LinkError::OtherVersion.into()),
        // Not a message, or it did not come. The other side sees the end.
        Err(_) => return,
    };
    let mut out = Vec::new();
    answer.encode(&mut out);
    // Whoever asked may be gone.
    let _ = stream.write_all(&out);
}

/// `None` if the other side is of another version.
fn read_control(stream: &mut UnixStream, limit: Duration) -> io::Result<Option<ControlRequest>> {
    stream.set_read_timeout(Some(limit))?;
    stream.set_write_timeout(Some(limit))?;
    let mut version = [0; VERSION.len()];
    stream.read_exact(&mut version)?;
    if version != VERSION {
        return Ok(None);
    }
    let mut len = [0; 4];
    stream.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_CONTROL {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut message = vec![0; len];
    stream.read_exact(&mut message)?;
    ControlRequest::decode(&message)
        .map(Some)
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

fn control(shared: &Arc<Shared>, request: ControlRequest) -> Result<Answer, Error> {
    let storage = &shared.storage;
    Ok(match request {
        ControlRequest::CreateWorker => Answer::Worker(storage.create_worker()?),
        ControlRequest::CreateStore(worker) => Answer::Store(storage.create_store(worker)?),
        ControlRequest::Claim(worker, store) => Answer::Owner(storage.claim(worker, store)?),
        ControlRequest::DeleteStore(worker, store) => {
            storage.delete_store(worker, store)?;
            Answer::Done
        }
        ControlRequest::Attach(attach) => {
            shared.attach(attach)?;
            Answer::Done
        }
    })
}

impl Shared {
    fn attach(self: &Arc<Self>, attach: Attach) -> Result<(), Error> {
        let name = attach.name.clone();
        let process = {
            let mut processes = self.lock();
            if processes.contains_key(&name) {
                return Err(LinkError::AlreadyAttached.into());
            }
            let process = Arc::new(Process::new(attach, self.limits, processes.values()));
            processes.insert(name.clone(), Arc::clone(&process));
            process
        };
        // Not under the lock: another process must not wait for this one.
        let shared = Arc::clone(self);
        let started = process.connect().and_then(|first| {
            std::thread::Builder::new()
                .name("process".into())
                .spawn(move || {
                    process.serve(&shared.storage, first);
                    shared.lock().remove(process.name());
                })
                .map_err(Error::Io)
        });
        if let Err(e) = started {
            self.lock().remove(&name);
            return Err(e);
        }
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Process>>> {
        self.processes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}
