//! Storage in a second process, with the same face as storage in this one. The
//! hook of a test sees the changes the other process makes on disk.

#![allow(dead_code, reason = "not every test file uses all of it")]

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use iso4_storage::faults::{Answer, Op};
use iso4_storage::{Error, OpenStore, Page, Save, SaveHead, StoreId, WorkerId, PAGE_SIZE};
use iso4_storage_link::message::{self, Attach, Request, VERSION};
use iso4_storage_link::{Control, Deadline, Endpoint, ProcessStart, RemoteSession};

type Hook = Box<dyn FnMut(&Op<'_>) -> Answer + Send>;
type Slot = Arc<Mutex<Option<Hook>>>;

thread_local! {
    /// The hook for every storage program that this thread starts.
    static HOOK: RefCell<Slot> = RefCell::default();
}

pub fn set_hook(hook: Option<Hook>) {
    HOOK.with_borrow(|slot| *slot.lock().unwrap() = hook);
}

static NO_HOOK: AtomicBool = AtomicBool::new(false);

/// This process will never set a hook, so nobody has to ask it about every
/// change, which takes longer than the change.
pub fn no_hook() {
    NO_HOOK.store(true, Ordering::Relaxed);
}

static REAL_SIZES: AtomicBool = AtomicBool::new(false);

/// The storage programs of this process write a save as they would outside tests.
pub fn use_real_sizes() {
    REAL_SIZES.store(true, Ordering::Relaxed);
}

/// With the small sizes, a save of 1 MB is about 60 flushes: on a busy disk that
/// takes more than 30 s.
const LIMIT: Duration = Duration::from_secs(120);

pub fn soon() -> Deadline {
    Deadline::new(Instant::now() + LIMIT)
}

/// A short path: a socket's has to fit into about 100 bytes.
pub fn socket_dir() -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("iso4-st-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    dir
}

#[derive(Debug)]
pub struct Storage(Arc<Program>);

#[derive(Debug)]
struct Program {
    child: Mutex<Child>,
    dir: PathBuf,
    control: Control,
    /// Each worker is used by a process start of its own; all of them are this
    /// process.
    endpoints: Mutex<HashMap<WorkerId, Endpoint>>,
    failed: Arc<AtomicU32>,
}

impl Drop for Program {
    fn drop(&mut self) {
        let child = self.child.get_mut().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const ENV: &str = "ISO4_STORAGE_SERVER_TEST";
const ENV_HOOK: &str = "ISO4_STORAGE_SERVER_TEST_HOOK";
const ENV_REAL_SIZES: &str = "ISO4_STORAGE_SERVER_TEST_REAL_SIZES";

impl Storage {
    pub fn open(root: &Path) -> Result<Self, Error> {
        let dir = socket_dir();
        let control = dir.join("control");
        let (ours, theirs) = UnixStream::pair().unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["side::program", "--exact", "--ignored", "--nocapture"])
            .env(ENV, format!("{}\n{}", root.display(), control.display()))
            .env(
                ENV_HOOK,
                if NO_HOOK.load(Ordering::Relaxed) {
                    "0"
                } else {
                    "1"
                },
            )
            .env(
                ENV_REAL_SIZES,
                if REAL_SIZES.load(Ordering::Relaxed) {
                    "1"
                } else {
                    "0"
                },
            )
            .stdin(OwnedFd::from(theirs))
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let slot = HOOK.with_borrow(Arc::clone);
        let failed = Arc::new(AtomicU32::new(0));
        let (tell, started) = mpsc::channel();
        let counts = Arc::clone(&failed);
        std::thread::spawn(move || answer_ops(ours, &slot, &tell, &counts));
        let program = Program {
            child: Mutex::new(child),
            dir,
            control: Control::new(&control, soon()),
            endpoints: Mutex::default(),
            failed,
        };
        started.recv().unwrap().map(|()| Self(Arc::new(program)))
    }

    fn control(&self) -> &Control {
        self.0.control.deadline.set(Instant::now() + LIMIT);
        &self.0.control
    }

    pub fn create_worker(&self) -> Result<WorkerId, Error> {
        self.control().create_worker()
    }

    pub fn create_store(&self, worker: WorkerId) -> Result<StoreId, Error> {
        self.control().create_store(worker)
    }

    pub fn claim(&self, worker: WorkerId, store: StoreId) -> Result<u64, Error> {
        self.control().claim(worker, store)
    }

    pub fn delete_store(&self, worker: WorkerId, store: StoreId) -> Result<(), Error> {
        self.control().delete_store(worker, store)
    }

    fn attach(&self, name: String, socket: PathBuf, worker: WorkerId) -> Result<(), Error> {
        self.control().attach(Attach {
            name,
            process: ProcessStart::current().unwrap(),
            socket,
            workers: vec![worker],
        })
    }

    pub fn open_store(
        &self,
        worker: WorkerId,
        store: StoreId,
        owner: u64,
    ) -> Result<Session, Error> {
        let mut endpoints = self.0.endpoints.lock().unwrap();
        if !endpoints.contains_key(&worker) {
            let socket = self.0.dir.join(format!("{}", endpoints.len()));
            let endpoint = Endpoint::bind(&socket).unwrap();
            self.attach(worker.to_string(), socket, worker)?;
            endpoints.insert(worker, endpoint);
        }
        let deadline = soon();
        let remote = endpoints[&worker].open_store(worker, store, owner, &deadline)?;
        Ok(Session {
            remote: Some(remote),
            deadline,
            _program: Arc::clone(&self.0),
        })
    }
}

/// Keeps the storage program running, as a session in this process would.
#[derive(Debug)]
pub struct Session {
    /// `None` only while it is dropped.
    remote: Option<RemoteSession>,
    /// Set anew before each request: on a busy disk, all of a test can take longer.
    deadline: Deadline,
    _program: Arc<Program>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // The next step of a test may look at the files. It fails if the
        // connection was lost before.
        self.deadline.set(Instant::now() + LIMIT);
        let _ = self.remote.take().unwrap().close();
    }
}

impl Session {
    fn remote(&self) -> &RemoteSession {
        self.remote.as_ref().unwrap()
    }

    pub fn store(&self) -> StoreId {
        self.remote().store()
    }

    pub fn owner(&self) -> u64 {
        self.remote().owner()
    }

    pub fn last(&self) -> u64 {
        self.remote().last()
    }

    pub fn size(&self) -> u32 {
        self.remote().size()
    }

    pub fn read(&self, page: u32, out: &mut Page) -> Result<(), Error> {
        self.deadline.set(Instant::now() + LIMIT);
        self.remote().read(page, out)
    }

    pub fn save(&mut self, save: &Save<'_>) -> Result<u64, Error> {
        self.deadline.set(Instant::now() + LIMIT);
        self.remote.as_mut().unwrap().save(save)
    }
}

impl OpenStore for Session {
    fn store(&self) -> StoreId {
        self.store()
    }

    fn owner(&self) -> u64 {
        self.owner()
    }

    fn last(&self) -> u64 {
        self.last()
    }

    fn size(&self) -> u32 {
        self.size()
    }

    fn read(&self, page: u32, out: &mut Page) -> Result<(), Error> {
        self.read(page, out)
    }

    fn save(&mut self, save: &Save<'_>) -> Result<u64, Error> {
        self.save(save)
    }
}

/// A save of 20 pages whose sender goes away after 15.
pub fn unfinished_save(
    storage: &Storage,
    worker: WorkerId,
    store: StoreId,
    owner: u64,
) -> Result<(), Error> {
    static N: AtomicU32 = AtomicU32::new(0);
    let last = storage.open_store(worker, store, owner)?.last();
    let failed = storage.0.failed.load(Ordering::SeqCst);
    let name = format!("raw{}", N.fetch_add(1, Ordering::Relaxed));
    let socket = storage.0.dir.join(&name);
    let listener = UnixListener::bind(&socket).unwrap();
    storage.attach(name, socket, worker)?;
    let mut raw = listener.accept().unwrap().0;
    let mut bytes = VERSION.to_vec();
    Request::Open {
        worker,
        store,
        owner,
    }
    .encode(&mut bytes);
    Request::Save(SaveHead {
        store,
        owner,
        last,
        size: 20,
        count: 20,
    })
    .encode(&mut bytes);
    bytes.extend((1..=20u32).flat_map(u32::to_le_bytes));
    bytes.resize(bytes.len() + 15 * PAGE_SIZE, 0x5a);
    // Any of them may fail if the storage program refused to open the store and
    // never read the save. The last one waits until it has let go of it.
    raw.write_all(&bytes)?;
    raw.shutdown(std::net::Shutdown::Write)?;
    raw.read_to_end(&mut Vec::new())?;
    // Nobody waits for the answer, so an error shows only in the count.
    if storage.0.failed.load(Ordering::SeqCst) != failed {
        return Err(std::io::Error::other("injected fault").into());
    }
    Ok(())
}

/// Kills a test process and the storage program it started, both at once.
pub fn kill(child: &mut Child, root: &Path) {
    // SAFETY: a signal to the process group that the child leads.
    let killed = unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    assert_eq!(killed, 0);
    child.wait().unwrap();
    // The storage program is not our child; its lock goes with it.
    let data = std::fs::File::open(root.join("data")).unwrap();
    data.lock().unwrap();
}

// ── The other process ───────────────────────────────────────────────────────

/// Not a test: the storage program, with every change on disk reported to the
/// process that started it.
#[test]
#[ignore = "started by the tests"]
fn program() {
    use std::os::fd::AsFd as _;
    let Ok(args) = std::env::var(ENV) else {
        return;
    };
    if std::env::var(ENV_REAL_SIZES).unwrap() == "0" {
        iso4_storage::faults::use_small_sizes();
    }
    let (root, control) = args.split_once('\n').unwrap();
    let parent = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned().unwrap());
    let mut answers = parent.try_clone().unwrap();
    let (tell, answered) = mpsc::channel();
    std::thread::spawn(move || {
        let mut answer = [0];
        while answers.read_exact(&mut answer).is_ok() {
            tell.send(answer[0]).unwrap();
        }
        // The process that started this one is gone.
        std::process::exit(0);
    });
    let link = Mutex::new((parent.try_clone().unwrap(), answered));
    if std::env::var(ENV_HOOK).unwrap() == "1" {
        iso4_storage::faults::set_process_hook(Box::new(move |op| {
            let mut link = link.lock().unwrap();
            link.0.write_all(&encode_op(op)).unwrap();
            ANSWERS[link.1.recv().unwrap() as usize]
        }));
    }
    let opened = iso4_storage_server::Server::open(
        Path::new(root),
        Path::new(control),
        iso4_storage_server::Limits::default(),
    );
    let mut parent = parent;
    match opened {
        Ok(server) => {
            parent.write_all(&encode(STARTED, &[])).unwrap();
            server.run()
        }
        Err(e) => {
            let mut error = Vec::new();
            message::Answer::Failed(e).encode(&mut error);
            parent.write_all(&encode(REFUSED, &[&error[4..]])).unwrap();
        }
    }
}

const ANSWERS: [Answer; 4] = [Answer::Go, Answer::Fail, Answer::Half, Answer::Skip];
const STARTED: u8 = 100;
const REFUSED: u8 = 101;

fn encode(kind: u8, parts: &[&[u8]]) -> Vec<u8> {
    let mut out = vec![kind, parts.len() as u8];
    for part in parts {
        out.extend((part.len() as u32).to_le_bytes());
        out.extend(*part);
    }
    out
}

fn encode_op(op: &Op<'_>) -> Vec<u8> {
    let text = |path: &Path| path.to_str().unwrap().as_bytes().to_vec();
    match *op {
        Op::CreateDir(path) => encode(0, &[&text(path)]),
        Op::Create(path) => encode(1, &[&text(path)]),
        Op::Write { path, at, data } => encode(2, &[&text(path), &at.to_le_bytes(), data]),
        Op::SetLen { path, len } => encode(3, &[&text(path), &len.to_le_bytes()]),
        Op::Flush(path) => encode(4, &[&text(path)]),
        Op::Rename { from, to } => encode(5, &[&text(from), &text(to)]),
        Op::FlushDir(path) => encode(6, &[&text(path)]),
    }
}

fn answer_ops(
    mut from: UnixStream,
    slot: &Slot,
    started: &mpsc::Sender<Result<(), Error>>,
    failed: &AtomicU32,
) {
    let mut head = [0; 2];
    while from.read_exact(&mut head).is_ok() {
        let mut parts = Vec::new();
        for _ in 0..head[1] {
            let mut len = [0; 4];
            let mut part = Vec::new();
            if from.read_exact(&mut len).is_err() {
                return;
            }
            part.resize(u32::from_le_bytes(len) as usize, 0);
            if from.read_exact(&mut part).is_err() {
                return;
            }
            parts.push(part);
        }
        let path = |i: usize| Path::new(std::str::from_utf8(&parts[i]).unwrap());
        let number = |i: usize| u64::from_le_bytes(parts[i][..].try_into().unwrap());
        let op = match head[0] {
            0 => Op::CreateDir(path(0)),
            1 => Op::Create(path(0)),
            2 => Op::Write {
                path: path(0),
                at: number(1),
                data: &parts[2],
            },
            3 => Op::SetLen {
                path: path(0),
                len: number(1),
            },
            4 => Op::Flush(path(0)),
            5 => Op::Rename {
                from: path(0),
                to: path(1),
            },
            6 => Op::FlushDir(path(0)),
            STARTED => {
                started.send(Ok(())).unwrap();
                continue;
            }
            _ => {
                let Some(message::Answer::Failed(e)) = message::Answer::decode(&parts[0]) else {
                    panic!("no error");
                };
                started.send(Err(e)).unwrap();
                return;
            }
        };
        let answer = slot
            .lock()
            .unwrap()
            .as_mut()
            .map_or(Answer::Go, |hook| hook(&op));
        if matches!(answer, Answer::Fail | Answer::Half) {
            failed.fetch_add(1, Ordering::SeqCst);
        }
        let answer = ANSWERS.iter().position(|a| *a == answer).unwrap() as u8;
        if from.write_all(&[answer]).is_err() {
            return;
        }
    }
}
