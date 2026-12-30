//! What the border between two processes adds: who may use what, lost
//! connections, time limits, and senders of anything. The storage program is
//! the real binary.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

#[path = "../../sqlite/tests/common/mod.rs"]
mod common;
mod side;
const FULL_SIZE: bool = false;

use std::fs;
use std::io::{BufRead as _, BufReader, ErrorKind, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use common::{count, Rng, Rows, TempDir};
use iso4_sqlite::Database;
use iso4_storage::faults::Op;
use iso4_storage::{
    Error, LinkError, OpenStore as _, Page, Refusal, Save, SaveHead, StoreId, WorkerId, PAGE_SIZE,
};
use iso4_storage_link::message::{Answer, Attach, Request, VERSION};
use iso4_storage_link::{Control, Deadline, Endpoint, ProcessStart, RemoteSession};
use side::soon;

fn exec(db: &Database, sql: &str) -> rusqlite::Result<()> {
    db.run(|c| c.execute_batch(sql))
}

#[cfg(target_os = "linux")]
fn within(limit: Duration) -> Deadline {
    Deadline::new(Instant::now() + limit)
}

fn wait_for_socket(child: &mut Child, socket: &Path) {
    let until = Instant::now() + Duration::from_secs(30);
    let deadline = Deadline::new(until);
    while let Err(error) = iso4_storage_link::connect(socket, &deadline) {
        if let Some(status) = child.try_wait().unwrap() {
            panic!(
                "child exited before listening on {} ({status})",
                socket.display()
            );
        }
        if Instant::now() >= until {
            let _ = child.kill();
            child.wait().unwrap();
            panic!(
                "child did not listen on {} in time ({error})",
                socket.display()
            );
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The storage program and where it listens.
struct Program {
    child: Child,
    socket: PathBuf,
    control: Control,
}

impl Program {
    fn start(data: &Path, sockets: &Path) -> Self {
        Self::with_stderr(data, sockets, Stdio::null())
    }

    fn with_stderr(data: &Path, sockets: &Path, stderr: Stdio) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let socket = sockets.join(format!("control{n}"));
        let mut child = Command::new(env!("CARGO_BIN_EXE_iso4-storage-server"))
            .arg("--data")
            .arg(data)
            .arg("--control")
            .arg(&socket)
            .stderr(stderr)
            .spawn()
            .unwrap();
        wait_for_socket(&mut child, &socket);
        Self {
            child,
            control: Control::new(&socket, soon()),
            socket,
        }
    }

    fn control(&self) -> &Control {
        self.control
            .deadline
            .set(Instant::now() + Duration::from_secs(30));
        &self.control
    }

    fn attach(
        &self,
        name: &str,
        process: ProcessStart,
        socket: &Path,
        workers: &[WorkerId],
    ) -> Result<(), Error> {
        self.control().attach(Attach {
            name: name.into(),
            process,
            socket: socket.into(),
            workers: workers.into(),
        })
    }

    fn signal(&self, signal: i32) {
        // SAFETY: a signal to our own child, which was not waited for.
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, signal) }, 0);
    }

    /// Returns once every thread has stopped; the signal alone does not wait.
    fn stop(&self) {
        self.signal(libc::SIGSTOP);
        let pid = self.child.id() as i32;
        let mut status = 0;
        // SAFETY: our own child, and a pointer to a local.
        let stopped = unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED) };
        assert!(stopped == pid && libc::WIFSTOPPED(status), "{status}");
    }

    /// The most memory it ever had, in bytes.
    #[cfg(target_os = "linux")]
    fn peak_memory(&self) -> u64 {
        let status = fs::read_to_string(format!("/proc/{}/status", self.child.id())).unwrap();
        let line = status.lines().find(|l| l.starts_with("VmHWM")).unwrap();
        let kb: u64 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
        kb * 1024
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        // It may have ended before; a second panic would hide the first.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Two directories: one on a real disk, and one with a short path.
struct Dirs {
    data: TempDir,
    sockets: PathBuf,
}

impl Dirs {
    fn new(name: &str) -> Self {
        Self {
            data: TempDir::new(name),
            sockets: side::socket_dir(),
        }
    }

    fn start(&self) -> Program {
        Program::start(&self.data.0, &self.sockets)
    }

    fn file(&self, worker: WorkerId, store: StoreId, name: &str) -> PathBuf {
        self.data.0.join(format!("data/{worker}/{store}/{name}"))
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.sockets);
    }
}

fn me() -> ProcessStart {
    ProcessStart::current().unwrap()
}

/// A worker with one store that was claimed once.
fn claimed_store(program: &Program) -> (WorkerId, StoreId) {
    let worker = program.control().create_worker().unwrap();
    let store = program.control().create_store(worker).unwrap();
    assert_eq!(program.control().claim(worker, store).unwrap(), 1);
    (worker, store)
}

fn save_page(session: &mut RemoteSession, fill: u8) -> Result<u64, Error> {
    session.save(&Save {
        store: session.store(),
        owner: session.owner(),
        last: session.last(),
        size: 1,
        pages: vec![(1, &[fill; PAGE_SIZE])],
    })
}

fn page(session: &RemoteSession) -> Result<u8, Error> {
    let mut page: Page = [0; PAGE_SIZE];
    session.read(1, &mut page)?;
    Ok(page[0])
}

fn link_error<T: std::fmt::Debug>(result: Result<T, Error>) -> LinkError {
    match result {
        Err(Error::Link(e)) => e,
        other => panic!("no link error: {other:?}"),
    }
}

/// A sandbox process that says whatever a test wants.
struct Raw {
    listener: UnixListener,
}

impl Raw {
    fn bind(program: &Program, sockets: &Path, name: &str, workers: &[WorkerId]) -> Self {
        let socket = sockets.join(name);
        let listener = UnixListener::bind(&socket).unwrap();
        program.attach(name, me(), &socket, workers).unwrap();
        Self { listener }
    }

    fn accept(&self) -> UnixStream {
        let limit = Duration::from_secs(20);
        let stream = side::accept(&self.listener, limit);
        stream.set_read_timeout(Some(limit)).unwrap();
        stream.set_write_timeout(Some(limit)).unwrap();
        stream
    }

    /// The next connection, after `bytes` were sent on it.
    fn send(&self, bytes: &[u8]) -> UnixStream {
        let mut stream = self.accept();
        let _ = stream.write_all(bytes);
        stream
    }

    fn open(&self, worker: WorkerId, store: StoreId, owner: u64) -> (UnixStream, Answer) {
        let mut stream = self.send(&opening(worker, store, owner));
        let answer = answer(&mut stream).unwrap();
        (stream, answer)
    }
}

fn opening(worker: WorkerId, store: StoreId, owner: u64) -> Vec<u8> {
    let mut bytes = VERSION.to_vec();
    Request::Open {
        worker,
        store,
        owner,
    }
    .encode(&mut bytes);
    bytes
}

fn request(request: Request) -> Vec<u8> {
    let mut bytes = Vec::new();
    request.encode(&mut bytes);
    bytes
}

/// `None` once the other side has closed. An answer that is cut off is none of
/// both.
fn answer(stream: &mut UnixStream) -> Option<Answer> {
    let mut len = [0; 4];
    match stream.read(&mut len[..1]) {
        Ok(0) => return None,
        Err(e) if e.kind() == ErrorKind::ConnectionReset => return None,
        Err(e) if e.kind() == ErrorKind::WouldBlock => panic!("no answer and no end"),
        read => assert_eq!(read.unwrap(), 1),
    }
    stream.read_exact(&mut len[1..]).unwrap();
    let mut message = vec![0; u32::from_le_bytes(len) as usize];
    stream.read_exact(&mut message).unwrap();
    Some(Answer::decode(&message).unwrap())
}

// ── Who may use what ────────────────────────────────────────────────────────

/// Two processes, each with a worker and a store of its own.
#[test]
fn a_process_reaches_only_its_own_workers() {
    let dirs = Dirs::new("workers");
    let program = dirs.start();
    let mine = claimed_store(&program);
    let theirs = claimed_store(&program);
    let socket = dirs.sockets.join("theirs");
    let mut other = Sandbox::start(&socket);
    assert_ne!(other.start, me());
    program
        .attach("theirs", other.start, &socket, &[theirs.0])
        .unwrap();
    other.begin(theirs, "page");
    assert_eq!(other.ask("save"), 1);
    assert_eq!(other.ask("read"), 7);
    let files = || {
        ["owner", "pages", "log"].map(|name| fs::read(dirs.file(theirs.0, theirs.1, name)).unwrap())
    };
    let before = files();

    let raw = Raw::bind(&program, &dirs.sockets, "mine", &[mine.0]);
    // Every owner number, the right one too.
    for owner in 0..4 {
        let (mut stream, opened) = raw.open(theirs.0, theirs.1, owner);
        assert!(matches!(
            opened,
            Answer::Failed(Error::Link(LinkError::NotAllowed))
        ));
        // Reading or saving all the same gets nothing.
        let _ = stream.write_all(&request(Request::Read { page: 1 }));
        assert!(answer(&mut stream).is_none());
        // Their store under my worker does not exist.
        let (_, opened) = raw.open(mine.0, theirs.1, owner);
        assert!(matches!(opened, Answer::Failed(Error::NoSuchStore)));
    }
    // Reading: only the page of the store that was opened.
    let (mut stream, opened) = raw.open(mine.0, mine.1, 1);
    assert!(matches!(opened, Answer::Opened { last: 0, size: 0 }));
    stream
        .write_all(&request(Request::Read { page: 1 }))
        .unwrap();
    assert!(matches!(
        answer(&mut stream),
        Some(Answer::Failed(Error::Refused(Refusal::PageOutOfRange {
            page: 1,
            size: 0
        })))
    ));
    // Saving: naming their store on my connection.
    let mut save = request(Request::Save(SaveHead {
        store: theirs.1,
        owner: 1,
        last: 1,
        size: 1,
        count: 1,
    }));
    save.extend(1u32.to_le_bytes());
    save.extend([9; PAGE_SIZE]);
    stream.write_all(&save).unwrap();
    assert!(matches!(
        answer(&mut stream),
        Some(Answer::Failed(Error::Refused(Refusal::WrongStore { session, save })))
            if session == mine.1 && save == theirs.1
    ));
    // Opening a second store on the same connection ends it.
    stream
        .write_all(&opening(theirs.0, theirs.1, 1)[VERSION.len()..])
        .unwrap();
    assert!(answer(&mut stream).is_none());

    assert_eq!(files(), before);
    assert_eq!(other.ask("read"), 7);
}

/// A process that was replaced can guess the new owner number and go on. That
/// stays among the workers it was attached for.
#[test]
fn a_replaced_process_with_a_guessed_owner_number_stays_with_its_workers() {
    let dirs = Dirs::new("replaced");
    let program = dirs.start();
    let (worker, store) = claimed_store(&program);
    let theirs = claimed_store(&program);
    let old = Raw::bind(&program, &dirs.sockets, "old", &[worker]);
    assert!(matches!(
        old.open(worker, store, 1).1,
        Answer::Opened { .. }
    ));
    assert_eq!(program.control().claim(worker, store).unwrap(), 2);
    assert_eq!(program.control().claim(theirs.0, theirs.1).unwrap(), 2);
    assert!(matches!(
        old.open(worker, store, 1).1,
        Answer::Failed(Error::Refused(Refusal::OldOwner {
            given: 1,
            current: 2
        }))
    ));
    assert!(matches!(
        old.open(worker, store, 2).1,
        Answer::Opened { .. }
    ));
    assert!(matches!(
        old.open(theirs.0, theirs.1, 2).1,
        Answer::Failed(Error::Link(LinkError::NotAllowed))
    ));
}

/// Elsewhere nothing tells whose socket it is.
#[cfg(target_os = "linux")]
#[test]
fn a_socket_of_another_process_is_refused() {
    let dirs = Dirs::new("peer");
    let program = dirs.start();
    let (worker, store) = claimed_store(&program);
    let other = Sandbox::start(&dirs.sockets.join("other"));
    let link = dirs.sockets.join("link");
    std::os::unix::fs::symlink(dirs.sockets.join("other"), &link).unwrap();

    let attach =
        |name: &str, process, socket: &Path| program.attach(name, process, socket, &[worker]);
    // The path is mine, what lies there is not.
    assert_eq!(
        link_error(attach("link", me(), &link)),
        LinkError::WrongProcess
    );
    // The right number, but another start of it.
    let earlier = ProcessStart {
        started: other.start.started - 1,
        ..other.start
    };
    assert_eq!(
        link_error(attach("other", earlier, &link)),
        LinkError::WrongProcess
    );
    // Through the link too, once the process is the right one. The name is
    // free again after a refusal.
    attach("other", other.start, &link).unwrap();
    assert_eq!(
        link_error(attach("other", other.start, &link)),
        LinkError::AlreadyAttached
    );
    assert!(matches!(
        attach("nothing", me(), &dirs.sockets.join("nothing")),
        Err(Error::Io(e)) if e.kind() == ErrorKind::NotFound
    ));

    // The check is made for every connection, not only for the first.
    let mine = dirs.sockets.join("mine");
    let endpoint = Endpoint::bind(&mine).unwrap();
    attach("mine", me(), &mine).unwrap();
    fs::remove_file(&mine).unwrap();
    std::os::unix::fs::symlink(dirs.sockets.join("other"), &mine).unwrap();
    // The connection that was there already works, the next one never comes.
    let _session = endpoint.open_store(worker, store, 1, &soon()).unwrap();
    let limit = within(Duration::from_millis(300));
    assert_eq!(
        link_error(endpoint.open_store(worker, store, 1, &limit)),
        LinkError::TimedOut
    );
}

#[test]
fn another_version_is_refused() {
    let dirs = Dirs::new("version");
    let program = dirs.start();
    let (worker, store) = claimed_store(&program);
    let raw = Raw::bind(&program, &dirs.sockets, "raw", &[worker]);
    let mut other = opening(worker, store, 1);
    other[3] = b'0';
    let mut stream = raw.send(&other);
    assert!(matches!(
        answer(&mut stream),
        Some(Answer::Failed(Error::Link(LinkError::OtherVersion)))
    ));
    assert!(answer(&mut stream).is_none());
    assert!(matches!(
        raw.open(worker, store, 1).1,
        Answer::Opened { .. }
    ));
}

/// So that no process it might ever start inherits one.
#[cfg(target_os = "linux")]
#[test]
fn the_storage_program_closes_every_file_on_exec() {
    let dirs = Dirs::new("cloexec");
    let program = dirs.start();
    let (worker, store) = claimed_store(&program);
    let raw = Raw::bind(&program, &dirs.sockets, "raw", &[worker]);
    let (_open, opened) = raw.open(worker, store, 1);
    assert!(matches!(opened, Answer::Opened { .. }));
    let _spare = raw.accept();
    // Keep descriptor numbers stable between readlink and fdinfo.
    program.stop();
    let closes = |process: u32, number: u32| {
        let info = fs::read_to_string(format!("/proc/{process}/fdinfo/{number}")).ok()?;
        let flags = info.lines().find_map(|l| l.strip_prefix("flags:")).unwrap();
        Some(i32::from_str_radix(flags.trim(), 8).unwrap() & libc::O_CLOEXEC != 0)
    };
    let mut sockets = 0;
    let mut files = 0;
    for fd in fs::read_dir(format!("/proc/{}/fd", program.child.id())).unwrap() {
        let fd = fd.unwrap();
        let number: u32 = fd.file_name().to_str().unwrap().parse().unwrap();
        let what = fs::read_link(fd.path()).unwrap();
        let what = what.to_str().unwrap();
        // What this process was started with, it passes on.
        let mine = || fs::read_link(format!("/proc/self/fd/{number}"));
        if number < 3
            || (closes(std::process::id(), number) == Some(false)
                && mine().is_ok_and(|mine| mine == Path::new(what)))
        {
            continue;
        }
        sockets += u32::from(what.starts_with("socket:"));
        files += u32::from(what.starts_with(dirs.data.0.to_str().unwrap()));
        assert_eq!(
            closes(program.child.id(), number),
            Some(true),
            "{number}: {what}"
        );
    }
    // Control, active and spare sockets, both locked directories, `pages` and `log`.
    assert!(sockets >= 3 && files >= 4, "{sockets} and {files}");
}

// ── Restarts ────────────────────────────────────────────────────────────────

/// The storage program is killed again and again while this process saves.
#[test]
fn a_killed_storage_program_loses_no_confirmed_row() {
    const PARTS: usize = 4;
    const KILLS: u32 = 30;
    let seed = Rng::new().0;
    let unanswered = AtomicU32::new(0);
    common::in_four_parts(|part| {
        assert!(part < PARTS);
        let rows = Rows { big: 300_000 };
        let mut rng = Rng(seed + part as u64);
        let dirs = Dirs::new("server-kill");
        let mut program = dirs.start();
        let (worker, store) = claimed_store(&program);
        let socket = dirs.sockets.join("sandbox");
        let endpoint = Endpoint::bind(&socket).unwrap();
        program.attach("sandbox", me(), &socket, &[worker]).unwrap();
        let deadline = soon();
        let open = || {
            deadline.set(Instant::now() + Duration::from_secs(30));
            let session = endpoint.open_store(worker, store, 1, &deadline)?;
            let last = session.last();
            common::open(session)
                .map(|db| (db, last))
                .map_err(|e| match e {
                    iso4_sqlite::Error::Storage(e) => e,
                    e => panic!("{e}"),
                })
        };
        let (db, _) = open().unwrap();
        rows.create(&db).unwrap();
        // One large row and two small ones: how long that takes differs a lot
        // between machines.
        let start = Instant::now();
        for n in 1..=3 {
            rows.insert(&db, n).unwrap();
        }
        // A pause just now must not make every wait long.
        let three_rows = start.elapsed().min(Duration::from_millis(500));
        drop(db);

        let mut confirmed = 3;
        let (mut unknown, mut counted, mut not_sent, mut other) = (0, 0, 0, 0);
        for _ in 0..KILLS {
            let stop = AtomicBool::new(false);
            let started = AtomicBool::new(false);
            let before = confirmed;
            let (failure, last_saved) = std::thread::scope(|scope| {
                // The sandbox side: goes on until its database fails.
                let saver = scope.spawn(|| {
                    let (db, _) = open().unwrap();
                    let mut n = before;
                    let mut inserted = Ok(());
                    while inserted.is_ok() && !stop.load(Ordering::Relaxed) {
                        started.store(true, Ordering::Relaxed);
                        inserted = rows.insert(&db, n + 1);
                        n += i64::from(inserted.is_ok());
                    }
                    let link = match (inserted, db.failure()) {
                        (Err(_), Some(Error::Link(e))) => Some(*e),
                        (Ok(()), None) => None,
                        other => panic!("{other:?}"),
                    };
                    (link, n)
                });
                while !started.load(Ordering::Relaxed) && !saver.is_finished() {
                    std::hint::spin_loop();
                }
                let wait = Duration::from_nanos(rng.below(three_rows.as_nanos() as u64 * 3 / 2));
                let start = Instant::now();
                while start.elapsed() < wait {
                    std::hint::spin_loop();
                }
                program.child.kill().unwrap();
                program.child.wait().unwrap();
                stop.store(true, Ordering::Relaxed);
                saver.join().unwrap()
            });
            confirmed = last_saved;

            program = dirs.start();
            program.attach("sandbox", me(), &socket, &[worker]).unwrap();
            let (db, last) = open().unwrap();
            let row = rows.check(&db).unwrap();
            // The table is save 1, row n is save n + 1.
            assert_eq!(last, row as u64 + 1);
            match failure {
                Some(LinkError::Unconfirmed { save }) => {
                    assert_eq!(save, confirmed as u64 + 2);
                    assert!(row == confirmed || row == confirmed + 1);
                    unknown += 1;
                    counted += u32::from(last == save);
                }
                Some(LinkError::Lost) => {
                    // Not all of it was sent, so it does not exist.
                    assert_eq!(row, confirmed);
                    not_sent += 1;
                }
                None => {
                    assert_eq!(row, confirmed);
                    other += 1;
                }
                Some(e) => panic!("{e}"),
            }
            confirmed = row;
        }
        println!(
            "{KILLS} kills, {confirmed} rows: {unknown} left a save unanswered, {counted} of \
             these exist; {not_sent} cut a save or a read off, {other} hit nothing"
        );
        assert!(confirmed > 3);
        unanswered.fetch_add(unknown, Ordering::Relaxed);
    });
    assert!(unanswered.into_inner() > 0);
}

const SANDBOX: &str = "ISO4_STORAGE_SANDBOX_TEST";

struct Output(mpsc::Receiver<std::io::Result<String>>);

impl Output {
    fn new(stdout: ChildStdout) -> Self {
        let (send, said) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Self(said)
    }

    fn next(&self, until: Instant) -> Option<String> {
        let left = until
            .checked_duration_since(Instant::now())
            .unwrap_or_else(|| panic!("child output timed out"));
        match self.0.recv_timeout(left) {
            Ok(line) => Some(line.unwrap()),
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
            Err(e) => panic!("child output: {e}"),
        }
    }

    fn wait_for(&self, what: &str) -> String {
        let until = Instant::now() + Duration::from_secs(30);
        while let Some(line) = self.next(until) {
            if let Some(value) = line.strip_prefix(what) {
                return value.to_owned();
            }
        }
        panic!("child exited before {what}");
    }
}

/// Another process with an endpoint. On request it opens a database and saves
/// rows until it is killed.
struct Sandbox {
    child: ChildGuard,
    said: Output,
    start: ProcessStart,
}

impl Sandbox {
    fn start(socket: &Path) -> Self {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["sandbox", "--exact", "--ignored", "--nocapture"])
            .env(SANDBOX, socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = ChildGuard(child);
        let said = Output::new(child.0.stdout.take().unwrap());
        let start = ProcessStart::of(child.0.id()).unwrap();
        wait_for_socket(&mut child.0, socket);
        Self { child, said, start }
    }

    fn begin(&mut self, (worker, store): (WorkerId, StoreId), mode: &str) {
        writeln!(
            self.child.0.stdin.as_mut().unwrap(),
            "{worker} {store} 1 {mode}"
        )
        .unwrap();
    }

    fn ask(&mut self, request: &str) -> u64 {
        writeln!(self.child.0.stdin.as_mut().unwrap(), "{request}").unwrap();
        self.said.wait_for("answer ").trim().parse().unwrap()
    }

    fn save_rows(&mut self, worker: WorkerId, store: StoreId, owner: u64) {
        let to = self.child.0.stdin.as_mut().unwrap();
        writeln!(to, "{worker} {store} {owner}").unwrap();
    }

    /// Kills it a while after its first new row and returns the last one it knew
    /// of.
    fn kill_while_saving(mut self) -> i64 {
        // The first line names what was there already.
        let _: i64 = self.said.wait_for("saved ").parse().unwrap();
        let mut last = self.said.wait_for("saved ").parse().unwrap();
        std::thread::sleep(Duration::from_millis(150));
        self.child.0.kill().unwrap();
        let until = Instant::now() + Duration::from_secs(30);
        while let Some(line) = self.said.next(until) {
            if let Some(row) = line.strip_prefix("saved ").and_then(|n| n.parse().ok()) {
                last = row;
            }
        }
        last
    }
}

const SMALL_ROWS: Rows = Rows { big: 100_000 };

/// Not a test: a sandbox process.
#[test]
#[ignore = "started by the tests"]
fn sandbox() {
    let Ok(socket) = std::env::var(SANDBOX) else {
        return;
    };
    let endpoint = Endpoint::bind(Path::new(&socket)).unwrap();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    let mut words = line.split_whitespace();
    let mut next = || words.next().unwrap();
    let (worker, store) = (next().parse().unwrap(), next().parse().unwrap());
    let deadline = soon();
    let mut session = endpoint
        .open_store(worker, store, next().parse().unwrap(), &deadline)
        .unwrap();
    let mode = words.next();
    if mode == Some("page") {
        for request in std::io::stdin().lines() {
            let answer = match request.unwrap().as_str() {
                "save" => save_page(&mut session, 7).unwrap(),
                "read" => u64::from(page(&session).unwrap()),
                _ => panic!(),
            };
            println!("\nanswer {answer}");
        }
        return;
    }
    let last = session.last();
    let db = common::open(session).unwrap();
    if last == 0 {
        SMALL_ROWS.create(&db).unwrap();
    }
    if mode == Some("rows") {
        let mut n = 0;
        for request in std::io::stdin().lines() {
            deadline.set(Instant::now() + Duration::from_secs(5));
            match request.unwrap().as_str() {
                "insert" => {
                    n += 1;
                    if let Err(e) = SMALL_ROWS.insert(&db, n) {
                        panic!("row {n}: {e}, {:?}", db.failure());
                    }
                }
                "check" => assert_eq!(SMALL_ROWS.check(&db), Some(n)),
                _ => panic!(),
            }
            println!("\nanswer {n}");
        }
        return;
    }
    let mut last = count(&db, "SELECT ifnull(max(n), 0) FROM t");
    println!("\nsaved {last}");
    loop {
        last += 1;
        SMALL_ROWS.insert(&db, last).unwrap();
        println!("saved {last}");
    }
}

/// The other side restarts: a new process start is attached, connects, and
/// learns the last save.
#[test]
fn a_new_sandbox_process_goes_on_after_the_last_save() {
    let dirs = Dirs::new("sandbox-kill");
    let program = dirs.start();
    let worker = program.control().create_worker().unwrap();
    let store = program.control().create_store(worker).unwrap();
    for round in 1..=5 {
        let socket = dirs.sockets.join(format!("sandbox{round}"));
        let mut sandbox = Sandbox::start(&socket);
        program
            .attach(&format!("{round}"), sandbox.start, &socket, &[worker])
            .unwrap();
        let owner = program.control().claim(worker, store).unwrap();
        sandbox.save_rows(worker, store, owner);
        let confirmed = sandbox.kill_while_saving();

        // This process takes over and looks.
        let socket = dirs.sockets.join(format!("next{round}"));
        let endpoint = Endpoint::bind(&socket).unwrap();
        program
            .attach(&format!("next{round}"), me(), &socket, &[worker])
            .unwrap();
        let owner = program.control().claim(worker, store).unwrap();
        let session = endpoint.open_store(worker, store, owner, &soon()).unwrap();
        let last = session.last();
        let db = common::open(session).unwrap();
        let row = SMALL_ROWS.check(&db).unwrap();
        assert_eq!(last, row as u64 + 1);
        assert!(row == confirmed || row == confirmed + 1);
    }
}

/// A killed storage program in the middle of a save that never got further.
#[test]
fn a_save_cut_off_by_a_crash_never_happened_and_gives_its_room_back() {
    let dirs = Dirs::new("cut");
    let program = dirs.start();
    let (worker, store) = claimed_store(&program);
    let raw = Raw::bind(&program, &dirs.sockets, "raw", &[worker]);
    let (mut stream, _) = raw.open(worker, store, 1);
    stream.write_all(&save_start(store, 0, 4000)).unwrap();
    let part = 8 << 20;
    stream.write_all(&vec![0x5a; part]).unwrap();
    let log = dirs.file(worker, store, "log");
    let until = Instant::now() + Duration::from_secs(20);
    while fs::metadata(&log).unwrap().len() < part as u64 / 2 {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(program);

    let program = dirs.start();
    let socket = dirs.sockets.join("next");
    let endpoint = Endpoint::bind(&socket).unwrap();
    program.attach("next", me(), &socket, &[worker]).unwrap();
    let mut session = endpoint.open_store(worker, store, 1, &soon()).unwrap();
    assert_eq!((session.last(), session.size()), (0, 0));
    assert!(fs::metadata(&log).unwrap().len() <= (4 + 1024) * PAGE_SIZE as u64);
    save_page(&mut session, 7).unwrap();
    drop(session);
    let session = endpoint.open_store(worker, store, 1, &soon()).unwrap();
    assert_eq!((session.last(), page(&session).unwrap()), (1, 7));
}

/// A save of `count` pages up to its page numbers.
fn save_start(store: StoreId, last: u64, count: u32) -> Vec<u8> {
    let mut bytes = request(Request::Save(SaveHead {
        store,
        owner: 1,
        last,
        size: count,
        count,
    }));
    bytes.extend((1..=count).flat_map(u32::to_le_bytes));
    bytes
}

#[cfg(target_os = "linux")]
const ENDED: &str = "ISO4_STORAGE_ENDED_TEST";

/// Not a test: a process that leaves its socket to another one and ends.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "started by the test below"]
#[expect(
    clippy::zombie_processes,
    reason = "the holder outlives this process until the parent closes its pipe"
)]
fn leaves_its_socket() {
    let Ok(socket) = std::env::var(ENDED) else {
        return;
    };
    let listener = UnixListener::bind(socket).unwrap();
    // No bytes go through the pipe. EOF releases the inherited socket.
    Command::new("cat")
        .stdin(Stdio::inherit())
        .stdout(std::os::fd::OwnedFd::from(listener))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    println!("\nleft {}", me().started);
}

#[cfg(target_os = "linux")]
#[test]
fn a_socket_of_a_process_that_ended_is_refused() {
    let dirs = Dirs::new("ended");
    let program = dirs.start();
    let socket = dirs.sockets.join("left");
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["leaves_its_socket", "--exact", "--ignored", "--nocapture"])
        .env(ENDED, &socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut guard = ChildGuard(child);
    let child = &mut guard.0;
    let pid = child.id();
    let holder = child.stdin.take().unwrap();
    let output = Output::new(child.stdout.take().unwrap());
    let started = output.wait_for("left ").parse().unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "{status}");
            break;
        }
        assert!(Instant::now() < until, "socket launcher timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    let refused = program.attach("left", ProcessStart { pid, started }, &socket, &[]);
    // Somebody listens there, so it was not for that.
    iso4_storage_link::connect(&socket, &soon()).unwrap();
    drop(holder);
    assert_eq!(link_error(refused), LinkError::WrongProcess);
}

#[cfg(target_os = "linux")]
#[test]
fn it_says_where_it_listens_and_may_open_as_many_files_as_allowed() {
    let dirs = Dirs::new("many-files");
    let socket = dirs.sockets.join("control");
    let child = Command::new("sh")
        .args(["-c", "ulimit -Sn 64 && exec \"$0\" \"$@\""])
        .arg(env!("CARGO_BIN_EXE_iso4-storage-server"))
        .arg("--data")
        .arg(&dirs.data.0)
        .arg("--control")
        .arg(&socket)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut guard = ChildGuard(child);
    let child = &mut guard.0;
    wait_for_socket(child, &socket);
    Control::new(&socket, soon()).create_worker().unwrap();
    let limits = fs::read_to_string(format!("/proc/{}/limits", child.id())).unwrap();
    let stderr = child.stderr.take().unwrap();
    let (send, received) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut lines = BufReader::new(stderr);
        let mut line = String::new();
        lines.read_line(&mut line).unwrap();
        send.send(line).unwrap();
        let mut rest = String::new();
        lines.read_to_string(&mut rest).unwrap();
        rest
    });
    let line = received.recv_timeout(Duration::from_secs(20));
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(reader.join().unwrap(), "");
    assert_eq!(
        line.unwrap(),
        format!("[iso4-storage] listening on {}\n", socket.display())
    );
    let files = limits.lines().find(|l| l.starts_with("Max open files"));
    let mut words = files.unwrap().split_whitespace().skip(3);
    let (soft, hard) = (words.next().unwrap(), words.next().unwrap());
    assert_eq!(soft, hard);
    assert_ne!(soft, "64");
}

#[test]
fn a_control_message_has_a_longest_length() {
    let dirs = Dirs::new("longest");
    let control = dirs.sockets.join("control");
    start_here(&dirs, Duration::from_secs(20));
    for (len, waits) in [(1_048_576u32, true), (1_048_577, false)] {
        let mut stream = UnixStream::connect(&control).unwrap();
        stream.write_all(&VERSION).unwrap();
        stream.write_all(&len.to_le_bytes()).unwrap();
        let limit = Duration::from_millis(if waits { 300 } else { 10_000 });
        stream.set_read_timeout(Some(limit)).unwrap();
        match stream.read(&mut [0]) {
            Err(e) => assert!(waits && e.kind() == ErrorKind::WouldBlock, "{len}: {e}"),
            Ok(n) => assert!(!waits && n == 0, "{len}"),
        }
    }
}

/// A save of another store than the one that is open.
fn refused_save(count: u32) -> Vec<u8> {
    save_start(StoreId::from_bytes([1; 16]), 0, count)
}

#[test]
fn after_a_large_refused_save_the_next_request_is_answered() {
    let dirs = Dirs::new("refused");
    let program = dirs.start();
    let (worker, store) = claimed_store(&program);
    let raw = Raw::bind(&program, &dirs.sockets, "raw", &[worker]);
    let (mut stream, _) = raw.open(worker, store, 1);
    let mut bytes = refused_save(20);
    bytes.resize(bytes.len() + 20 * PAGE_SIZE, 9);
    bytes.extend(request(Request::Read { page: 1 }));
    stream.write_all(&bytes).unwrap();
    assert!(matches!(
        answer(&mut stream),
        Some(Answer::Failed(Error::Refused(Refusal::WrongStore { session, save })))
            if session == store && save == StoreId::from_bytes([1; 16])
    ));
    assert!(matches!(
        answer(&mut stream),
        Some(Answer::Failed(Error::Refused(Refusal::PageOutOfRange {
            page: 1,
            size: 0
        })))
    ));
}

// ── Time limits ─────────────────────────────────────────────────────────────

/// Runs `wait`, which must end with the limit and not much later.
#[track_caller]
fn ends_in_time<T>(deadline: &Deadline, wait: impl FnOnce() -> T) -> T {
    const LIMIT: Duration = Duration::from_millis(300);
    let start = Instant::now();
    deadline.set(start + LIMIT);
    let result = wait();
    let took = start.elapsed();
    println!("limit {LIMIT:?}, took {took:?}");
    assert!(
        took >= LIMIT && took < LIMIT + Duration::from_millis(200),
        "{took:?}"
    );
    result
}

#[test]
fn a_storage_program_that_hangs_holds_nobody_longer_than_the_limit() {
    let dirs = Dirs::new("hang");
    let program = dirs.start();
    let (worker, store) = claimed_store(&program);
    let (other, other_store) = claimed_store(&program);
    let socket = dirs.sockets.join("sandbox");
    let endpoint = Endpoint::bind(&socket).unwrap();
    program
        .attach("sandbox", me(), &socket, &[worker, other])
        .unwrap();
    let deadline = soon();
    let open = |worker, store| endpoint.open_store(worker, store, 1, &deadline);
    let mut reads = open(worker, store).unwrap();
    save_page(&mut reads, 7).unwrap();
    let mut saves = open(worker, store).unwrap();
    let mut large = open(other, other_store).unwrap();
    let db = {
        let (worker, store) = claimed_store(&program);
        let socket = dirs.sockets.join("database");
        let endpoint = Endpoint::bind(&socket).unwrap();
        program
            .attach("database", me(), &socket, &[worker])
            .unwrap();
        let session = endpoint.open_store(worker, store, 1, &deadline).unwrap();
        common::open(session).unwrap()
    };
    exec(&db, "CREATE TABLE t (x)").unwrap();

    // Attach returns only after connecting the first spare. Nothing has used it.
    let socket = dirs.sockets.join("spare");
    let spare = Endpoint::bind(&socket).unwrap();
    program.attach("spare", me(), &socket, &[other]).unwrap();
    program.stop();
    assert_eq!(
        link_error(ends_in_time(&deadline, || page(&reads))),
        LinkError::TimedOut
    );
    let unknown = ends_in_time(&deadline, || save_page(&mut saves, 8));
    assert_eq!(link_error(unknown), LinkError::Unconfirmed { save: 2 });
    // Too large for the socket, so it is never sent to its end.
    let pages = vec![[9; PAGE_SIZE]; 2000];
    let cut = ends_in_time(&deadline, || {
        large.save(&Save {
            store: other_store,
            owner: 1,
            last: 0,
            size: 2000,
            pages: (1..).zip(&pages).collect(),
        })
    });
    assert_eq!(link_error(cut), LinkError::TimedOut);
    ends_in_time(&deadline, || exec(&db, "INSERT INTO t VALUES (1)")).unwrap_err();
    assert!(matches!(
        db.failure(),
        Some(Error::Link(LinkError::Unconfirmed { save: 2 }))
    ));
    // This open waits for the unconfirmed save before looking for a connection.
    assert_eq!(
        link_error(ends_in_time(&deadline, || open(worker, store))),
        LinkError::TimedOut
    );
    // Once for the unused connection that is still there, once for none.
    for _ in 0..2 {
        assert_eq!(
            link_error(ends_in_time(&deadline, || {
                spare.open_store(other, other_store, 1, &deadline)
            })),
            LinkError::TimedOut
        );
    }

    program.signal(libc::SIGCONT);
    deadline.set(Instant::now() + Duration::from_secs(30));
    // No late answer is ever taken for a new one.
    assert_eq!(link_error(page(&reads)), LinkError::Lost);
    assert_eq!(link_error(save_page(&mut saves, 9)), LinkError::Lost);
    exec(&db, "INSERT INTO t VALUES (2)").unwrap_err();
    // The save was whole, so it was made after all, and opening tells.
    let session = open(worker, store).unwrap();
    assert_eq!((session.last(), page(&session).unwrap()), (2, 8));
    let large = open(other, other_store).unwrap();
    assert_eq!((large.last(), large.size()), (0, 0));
}

/// Returns once the thread waits for something.
#[cfg(target_os = "linux")]
fn until_it_waits(thread: &AtomicU32) {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        assert!(Instant::now() < until);
        let id = thread.load(Ordering::Relaxed);
        let stat = fs::read_to_string(format!("/proc/self/task/{id}/stat")).unwrap_or_default();
        // The state follows the name, which is in brackets.
        if stat.rsplit(") ").next().unwrap().starts_with('S') {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Everything of the save was sent, and the storage program reads it only while
/// the store is opened again. Whoever opens it still sees the save.
#[test]
fn a_save_that_was_under_way_is_there_once_the_store_is_open_again() {
    let dirs = Dirs::new("under-way");
    let program = dirs.start();
    let (worker, store) = claimed_store(&program);
    let socket = dirs.sockets.join("sandbox");
    let endpoint = Endpoint::bind(&socket).unwrap();
    program.attach("sandbox", me(), &socket, &[worker]).unwrap();
    let mut missed = Vec::new();
    // Long enough to send a save; there is no answer before the program goes on.
    let mut to_send = Duration::from_millis(200);
    // Elsewhere a socket takes less. A save of only a size always fits.
    let mut pages = 20;
    let mut round = 1;
    while round <= 10 {
        let deadline = soon();
        let mut session = endpoint.open_store(worker, store, 1, &deadline).unwrap();
        // The connection for the next open is there already.
        std::thread::sleep(Duration::from_millis(60));
        program.stop();
        deadline.set(Instant::now() + to_send);
        let save = session.last() + 1;
        let sent = link_error(session.save(&Save {
            store,
            owner: 1,
            last: session.last(),
            size: 20,
            pages: (1..=pages).map(|n| (n, &[7; PAGE_SIZE])).collect(),
        }));
        drop(session);
        if sent == LinkError::TimedOut && to_send < Duration::from_secs(10) {
            // A smaller socket may need a size-only save.
            program.signal(libc::SIGCONT);
            to_send *= 3;
            pages = 0;
            continue;
        }
        assert_eq!(sent, LinkError::Unconfirmed { save });
        // Someone already opens it when the program reads on.
        #[cfg(target_os = "linux")]
        let thread = &AtomicU32::new(0);
        let again = std::thread::scope(|scope| {
            let opened = scope.spawn(|| {
                #[cfg(target_os = "linux")]
                // SAFETY: no arguments, and it cannot fail.
                thread.store(unsafe { libc::gettid() } as u32, Ordering::Relaxed);
                endpoint.open_store(worker, store, 1, &soon())
            });
            #[cfg(target_os = "linux")]
            until_it_waits(thread);
            #[cfg(not(target_os = "linux"))]
            std::thread::sleep(Duration::from_millis(50));
            assert!(!opened.is_finished());
            program.signal(libc::SIGCONT);
            opened.join().unwrap().unwrap()
        });
        if again.last() != save {
            missed.push(round);
        } else {
            assert_eq!(again.size(), 20);
            if pages != 0 {
                let mut last = [0; PAGE_SIZE];
                again.read(pages, &mut last).unwrap();
                assert_eq!(last, [7; PAGE_SIZE]);
            }
        }
        round += 1;
    }
    assert!(missed.is_empty(), "{missed:?}");
}

/// Without a storage program, or before the new one knows this process.
#[test]
fn opening_waits_for_the_storage_program_as_long_as_the_caller_does() {
    let dirs = Dirs::new("wait");
    let program = dirs.start();
    let (worker, store) = claimed_store(&program);
    let socket = dirs.sockets.join("sandbox");
    let endpoint = Endpoint::bind(&socket).unwrap();
    let deadline = soon();
    let open = || endpoint.open_store(worker, store, 1, &deadline);
    assert_eq!(
        link_error(ends_in_time(&deadline, open)),
        LinkError::TimedOut
    );
    drop(program);
    let program = dirs.start();
    assert_eq!(
        link_error(ends_in_time(&deadline, open)),
        LinkError::TimedOut
    );
    std::thread::scope(|scope| {
        deadline.set(Instant::now() + Duration::from_secs(30));
        let opened = scope.spawn(open);
        std::thread::sleep(Duration::from_millis(100));
        assert!(!opened.is_finished());
        program.attach("sandbox", me(), &socket, &[worker]).unwrap();
        assert_eq!(opened.join().unwrap().unwrap().last(), 0);
    });
}

// ── One process against the others ──────────────────────────────────────────

#[test]
fn more_open_databases_than_allowed_are_refused() {
    let dirs = Dirs::new("many");
    let program = dirs.start();
    let (worker, store) = claimed_store(&program);
    let socket = dirs.sockets.join("sandbox");
    let endpoint = Endpoint::bind(&socket).unwrap();
    program.attach("sandbox", me(), &socket, &[worker]).unwrap();
    let open = || endpoint.open_store(worker, store, 1, &soon());
    let mut sessions: Vec<_> = (0..64).map(|_| open().unwrap()).collect();
    for _ in 0..3 {
        let start = Instant::now();
        assert_eq!(link_error(open()), LinkError::TooManyOpen);
        assert!(start.elapsed() < Duration::from_secs(2));
    }
    // One goes, one comes, right away.
    for _ in 0..20 {
        drop(sessions.pop());
        sessions.push(open().unwrap());
    }
    assert_eq!(link_error(open()), LinkError::TooManyOpen);
    save_page(sessions.last_mut().unwrap(), 7).unwrap();
}

/// Opens the store as often as it goes, by turns through each of `names`.
fn open_all(names: &[Raw], worker: WorkerId, store: StoreId) -> Vec<UnixStream> {
    let mut open = Vec::new();
    let mut full = 0;
    for raw in names.iter().cycle() {
        match raw.open(worker, store, 1) {
            (stream, Answer::Opened { .. }) => {
                open.push(stream);
                full = 0;
            }
            (_, Answer::Failed(Error::Link(LinkError::TooManyOpen))) => full += 1,
            (_, other) => panic!("{other:?}"),
        }
        if full == names.len() {
            break;
        }
    }
    open
}

#[test]
fn two_names_of_one_process_share_its_open_databases() {
    let dirs = Dirs::new("two-names");
    let program = dirs.start();
    let (worker, store) = claimed_store(&program);
    let mut names = vec![Raw::bind(&program, &dirs.sockets, "first", &[worker])];
    let mut open = open_all(&names, worker, store);
    assert_eq!(open.len(), 64);
    // A name that comes later finds none left.
    names.push(Raw::bind(&program, &dirs.sockets, "second", &[worker]));
    assert_eq!(open_all(&names, worker, store).len(), 0);
    // What one name gives back, the other can have, once the storage program has
    // noticed.
    open.truncate(54);
    let until = Instant::now() + Duration::from_secs(20);
    while open.len() < 64 {
        assert!(Instant::now() < until, "{}", open.len());
        open.extend(open_all(&names[1..], worker, store));
    }
    assert_eq!(open.len(), 64);
}

#[test]
fn names_attached_at_the_same_moment_share_the_limits() {
    let dirs = Dirs::new("same-moment");
    for round in 0..10 {
        let program = dirs.start();
        let (worker, store) = claimed_store(&program);
        let start = std::sync::Barrier::new(8);
        let names: Vec<Raw> = std::thread::scope(|scope| {
            let attaching: Vec<_> = (0..8)
                .map(|n| {
                    let control = Control::new(&program.socket, soon());
                    let (dirs, start) = (&dirs, &start);
                    scope.spawn(move || {
                        start.wait();
                        attach_here(&control, dirs, &format!("{round}-{n}"), &[worker])
                    })
                })
                .collect();
            attaching.into_iter().map(|a| a.join().unwrap()).collect()
        });
        assert_eq!(open_all(&names, worker, store).len(), 64);
    }
}

/// Not a test: a process that opens a store as often as it can, under two names.
#[test]
#[ignore = "started by the tests"]
fn greedy() {
    let Ok(args) = std::env::var(GREEDY) else {
        return;
    };
    let args: Vec<&str> = args.split('\n').collect();
    let names: Vec<Raw> = args[..2]
        .iter()
        .map(|socket| Raw {
            listener: UnixListener::bind(socket).unwrap(),
        })
        .collect();
    println!("\nbound");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    let open = open_all(&names, args[2].parse().unwrap(), args[3].parse().unwrap());
    println!("open {}", open.len());
    std::io::stdin().read_line(&mut line).unwrap();
}

const GREEDY: &str = "ISO4_STORAGE_GREEDY";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Each of them has all places, whatever the one before it left open, and gets
/// the names of the one before it.
#[test]
fn a_process_that_ended_leaves_the_limits_to_the_next() {
    let dirs = Dirs::new("greedy");
    let program = dirs.start();
    let (worker, store) = claimed_store(&program);
    for round in 0..3 {
        let sockets = ["a", "b"].map(|name| dirs.sockets.join(format!("{name}{round}")));
        let [a, b] = sockets.each_ref().map(|socket| socket.display());
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["greedy", "--exact", "--ignored", "--nocapture"])
            .env(GREEDY, format!("{a}\n{b}\n{worker}\n{store}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut greedy = ChildGuard(child);
        let child = &mut greedy.0;
        let start = ProcessStart::of(child.id()).unwrap();
        let said = Output::new(child.stdout.take().unwrap());
        said.wait_for("bound");
        for (n, socket) in sockets.iter().enumerate() {
            // Free as soon as the end of the process before was noticed.
            let until = Instant::now() + Duration::from_secs(20);
            while let Err(e) = program.attach(&format!("name{n}"), start, socket, &[worker]) {
                assert_eq!(link_error::<()>(Err(e)), LinkError::AlreadyAttached);
                assert!(Instant::now() < until);
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        child.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
        assert_eq!(said.wait_for("open "), "64");
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

#[test]
fn a_process_that_never_opens_anything_gets_a_connection_now_and_then() {
    let dirs = Dirs::new("no-open");
    let program = dirs.start();
    let (worker, store) = claimed_store(&program);
    let raw = Raw::bind(&program, &dirs.sockets, "raw", &[worker]);
    let mut read = VERSION.to_vec();
    Request::Read { page: 1 }.encode(&mut read);
    let mut stream = raw.accept();
    for _ in 0..8 {
        let start = Instant::now();
        stream.write_all(&read).unwrap();
        stream = raw.accept();
        assert!(
            start.elapsed() >= Duration::from_millis(50),
            "{:?}",
            start.elapsed()
        );
    }
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    stream.write_all(&opening(worker, store, 1)).unwrap();
    assert!(matches!(
        answer(&mut stream).unwrap(),
        Answer::Opened { .. }
    ));
}

/// A storage program in this process, which ends with it.
fn start_here(dirs: &Dirs, stall: Duration) -> Control {
    let control = dirs.sockets.join("control");
    let server = iso4_storage_server::Server::open(
        &dirs.data.0,
        &control,
        iso4_storage_server::Limits {
            stall,
            ..iso4_storage_server::Limits::default()
        },
    )
    .unwrap();
    std::thread::spawn(move || server.run());
    Control::new(&control, soon())
}

fn attach_here(control: &Control, dirs: &Dirs, name: &str, workers: &[WorkerId]) -> Raw {
    let socket = dirs.sockets.join(name);
    let listener = UnixListener::bind(&socket).unwrap();
    control
        .attach(Attach {
            name: name.into(),
            process: me(),
            socket,
            workers: workers.into(),
        })
        .unwrap();
    Raw { listener }
}

/// It has the time for the next 16 KiB, not for every few bytes.
#[test]
fn a_refused_save_that_comes_too_slowly_is_cut_off() {
    let dirs = Dirs::new("dribble");
    let stall = Duration::from_millis(400);
    let control = start_here(&dirs, stall);
    let worker = control.create_worker().unwrap();
    let store = control.create_store(worker).unwrap();
    control.claim(worker, store).unwrap();
    let raw = attach_here(&control, &dirs, "raw", &[worker]);
    let (mut stream, _) = raw.open(worker, store, 1);
    let start = Instant::now();
    stream.write_all(&refused_save(100)).unwrap();
    // 16 KiB would take 5 s.
    while stream.write_all(&[9; 64]).is_ok() {
        assert!(start.elapsed() < stall * 10);
        std::thread::sleep(Duration::from_millis(20));
    }
    let took = start.elapsed();
    assert!(took >= stall, "{took:?}");
}

/// More slow saves than requests are worked on at once.
#[test]
fn slow_saves_block_nobody_and_are_cut_off() {
    // Longer on a disk that is too busy for the first; whoever is blocked waits
    // longer than any of them.
    let ended = [2, 6, 18, 54]
        .into_iter()
        .any(|stall| slow_saves(Duration::from_secs(stall)));
    assert!(ended);
}

/// Returns whether the others were done before the first save was cut off.
fn slow_saves(stall: Duration) -> bool {
    let dirs = Dirs::new("slow");
    let control = start_here(&dirs, stall);
    let worker = control.create_worker().unwrap();
    let stores: Vec<_> = (0..8)
        .map(|_| {
            let store = control.create_store(worker).unwrap();
            control.claim(worker, store).unwrap();
            store
        })
        .collect();
    let raw = attach_here(&control, &dirs, "raw", &[worker]);
    let log_len = |store: StoreId| {
        let log = fs::metadata(dirs.file(worker, store, "log")).unwrap();
        log.len()
    };
    let start = Instant::now();
    // More than one piece, which is 4 pages here.
    let begin = |store: StoreId, pages: usize| {
        let (mut stream, _) = raw.open(worker, store, 1);
        stream.write_all(&save_start(store, 0, 1000)).unwrap();
        stream.write_all(&vec![8; pages * PAGE_SIZE]).unwrap();
        stream
    };
    let mut slow: Vec<_> = stores[..6].iter().map(|store| begin(*store, 30)).collect();
    while stores[..6]
        .iter()
        .any(|s| log_len(*s) <= 5 * PAGE_SIZE as u64)
    {
        if start.elapsed() >= stall {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    // Six saves on their way, and as many as are worked on at once that wait
    // for the first of them. The same process goes on. Those that wait send just
    // one piece: nobody reads on, and some sockets hold less than a page.
    let mut waiting: Vec<_> = (0..4).map(|_| begin(stores[0], 2)).collect();
    std::thread::sleep(Duration::from_millis(100));
    let limit_of_their_own = Instant::now() + stall;
    for _ in 0..20 {
        let (mut stream, opened) = raw.open(worker, stores[7], 1);
        assert!(matches!(opened, Answer::Opened { .. }));
        stream
            .write_all(&request(Request::Read { page: 1 }))
            .unwrap();
        assert!(answer(&mut stream).is_some());
    }
    let mut stream = raw.open(worker, stores[7], 1).0;
    let mut save = save_start(stores[7], 0, 1);
    save.extend([9; PAGE_SIZE]);
    stream.write_all(&save).unwrap();
    assert!(matches!(answer(&mut stream), Some(Answer::Saved(1))));
    // A claim does not wait either.
    assert_eq!(control.claim(worker, stores[1]).unwrap(), 2);
    if start.elapsed() >= stall {
        return false;
    }
    // Those that wait end with their turn, not after a limit of their own. The
    // first turn begins when the first save is cut off, and lasts as long.
    std::thread::sleep((limit_of_their_own + stall / 8).saturating_duration_since(Instant::now()));
    let open = waiting.iter_mut().all(|stream| {
        stream.set_nonblocking(true).unwrap();
        let read = stream.read(&mut [0]);
        stream.set_nonblocking(false).unwrap();
        matches!(read, Err(e) if e.kind() == ErrorKind::WouldBlock)
    });
    if start.elapsed() >= stall * 2 {
        return false;
    }
    assert!(open);
    for stream in waiting {
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        slow.push(stream);
    }
    // Each of them is cut off, and what it had written is given back.
    for stream in &mut slow {
        assert!(answer(stream).is_none());
    }
    println!("cut off after {:?}", start.elapsed());
    for store in &stores[..6] {
        let len = log_len(*store);
        assert!(len <= 5 * PAGE_SIZE as u64, "{len}");
    }
    true
}

/// Every save is held at its flush until five had the time to get there. They
/// come from one process under two names.
#[test]
fn a_fifth_request_waits_for_one_of_four() {
    static AT_WORK: AtomicU32 = AtomicU32::new(0);
    static GO_ON: AtomicBool = AtomicBool::new(false);
    let dirs = Dirs::new("at-work");
    let control = start_here(&dirs, Duration::from_secs(10));
    let worker = control.create_worker().unwrap();
    let names = ["raw", "again"].map(|name| attach_here(&control, &dirs, name, &[worker]));
    let mut saves: Vec<_> = (0..5)
        .map(|n| {
            let store = control.create_store(worker).unwrap();
            control.claim(worker, store).unwrap();
            (names[n % 2].open(worker, store, 1).0, store)
        })
        .collect();
    let data = dirs.data.0.clone();
    iso4_storage::faults::set_process_hook(Box::new(move |op| {
        if matches!(op, Op::Flush(path) if path.starts_with(&data)) {
            AT_WORK.fetch_add(1, Ordering::SeqCst);
            while !GO_ON.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        iso4_storage::faults::Answer::Go
    }));
    for (stream, store) in &mut saves {
        let mut save = save_start(*store, 0, 1);
        save.extend([9; PAGE_SIZE]);
        stream.write_all(&save).unwrap();
    }
    let until = Instant::now() + Duration::from_secs(20);
    while AT_WORK.load(Ordering::SeqCst) < 4 {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(AT_WORK.load(Ordering::SeqCst), 4);
    GO_ON.store(true, Ordering::SeqCst);
    for (stream, _) in &mut saves {
        assert!(matches!(answer(stream), Some(Answer::Saved(1))));
    }
    assert_eq!(AT_WORK.load(Ordering::SeqCst), 5);
}

/// From now on the listener has room for one connection that nobody took, and
/// this is it.
#[cfg(target_os = "linux")]
fn fill(listener: &UnixListener, socket: &Path) -> UnixStream {
    use std::os::fd::AsRawFd as _;
    // SAFETY: a valid socket, and no pointers.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
    UnixStream::connect(socket).unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn a_connect_notices_a_shorter_deadline() {
    let dirs = Dirs::new("short-connect");
    let socket = dirs.sockets.join("full");
    let listener = UnixListener::bind(&socket).unwrap();
    let _filler = fill(&listener, &socket);
    let control = Control::new(&socket, within(Duration::from_secs(5)));
    let thread = AtomicU32::new(0);
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| {
            // SAFETY: asks only for this thread's number.
            thread.store(unsafe { libc::gettid() } as u32, Ordering::Relaxed);
            control.create_worker()
        });
        until_it_waits(&thread);
        let start = Instant::now();
        control.deadline.set(start);
        assert_eq!(link_error(waiting.join().unwrap()), LinkError::TimedOut);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_full_diagnostic_pipe_does_not_stop_service() {
    use std::os::fd::AsRawFd as _;
    let dirs = Dirs::new("pipe");
    let (mut reader, mut writer) = std::io::pipe().unwrap();
    // SAFETY: an open pipe and no pointers.
    let capacity = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_GETPIPE_SZ) };
    let mut filler = vec![0; usize::try_from(capacity).unwrap()];
    writer.write_all(&filler).unwrap();
    let program = Program::with_stderr(&dirs.data.0, &dirs.sockets, writer.into());
    program
        .control
        .deadline
        .set(Instant::now() + Duration::from_secs(5));
    program.control.create_worker().unwrap();

    // Force repeated connect errors while stderr stays full.
    let (worker, store) = claimed_store(&program);
    let raw = Raw::bind(&program, &dirs.sockets, "retry", &[worker]);
    let (_open, answer) = raw.open(worker, store, 1);
    assert!(matches!(answer, Answer::Opened { .. }));
    let first = raw.accept();
    let socket = dirs.sockets.join("retry");
    let held = dirs.sockets.join("held");
    fs::rename(&socket, &held).unwrap();
    std::os::unix::fs::symlink(&socket, &socket).unwrap();
    let tasks = format!("/proc/{}/task", program.child.id());
    let process = fs::read_dir(tasks)
        .unwrap()
        .flatten()
        .map(|task| task.path())
        .find(|path| {
            fs::read_to_string(path.join("comm")).is_ok_and(|name| name.trim() == "process")
        })
        .unwrap();
    let waits = || {
        let status = fs::read_to_string(process.join("status")).unwrap();
        status
            .lines()
            .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
            .unwrap()
            .trim()
            .parse::<u64>()
            .unwrap()
    };
    // More retries than the diagnostic queue can hold.
    let target = waits() + 12;
    drop(first);
    let until = Instant::now() + Duration::from_secs(20);
    while waits() < target {
        assert!(Instant::now() < until, "retries stopped");
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::rename(held, socket).unwrap();
    let _next = raw.accept();
    reader.read_exact(&mut filler).unwrap();
    let (send, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(BufReader::new(reader).lines().nth(1));
    });
    let line = received
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(line.starts_with("[iso4-storage] process retry:"), "{line}");
}

/// Elsewhere such a connect fails at once.
#[cfg(target_os = "linux")]
#[test]
fn a_process_that_takes_no_connections_holds_nobody_longer_than_the_limit() {
    let dirs = Dirs::new("backlog");
    let stall = Duration::from_millis(900);
    let control = start_here(&dirs, stall);
    let worker = control.create_worker().unwrap();
    let store = control.create_store(worker).unwrap();
    control.claim(worker, store).unwrap();

    let deaf = dirs.sockets.join("deaf");
    let listener = UnixListener::bind(&deaf).unwrap();
    let _filler = fill(&listener, &deaf);
    // Again if the attach was not in the way of the others from start to end.
    let met = (0..10).any(|n| {
        std::thread::scope(|scope| {
            let attached = scope.spawn(|| {
                let start = Instant::now();
                let attached = control.attach(Attach {
                    name: "name".into(),
                    process: me(),
                    socket: deaf.clone(),
                    workers: vec![worker],
                });
                (attached, start.elapsed(), Instant::now())
            });
            std::thread::sleep(stall / 3);
            // Others go on meanwhile.
            let start = Instant::now();
            attach_here(&control, &dirs, &format!("other{n}"), &[worker]);
            let others = start.elapsed();
            // Not timed: it waits for the disk.
            control.create_worker().unwrap();
            let others_end = Instant::now();
            let (attached, took, end) = attached.join().unwrap();
            assert_eq!(link_error(attached), LinkError::TimedOut);
            assert!(took >= stall && took < stall * 10, "{took:?}");
            // It took all of the limit, so it began that long before its end.
            let in_the_way = end - stall < start;
            assert!(!in_the_way || others < stall / 2, "{others:?}");
            in_the_way && others_end < end
        })
    });
    assert!(met);
    // The name is free again.
    let raw = attach_here(&control, &dirs, "name", &[worker]);

    // The same for a storage program that takes none.
    let hung = Control::new(&deaf, soon());
    assert_eq!(
        link_error(ends_in_time(&hung.deadline, || hung.create_worker())),
        LinkError::TimedOut
    );

    // Later the process may be slow for a while: it is not gone.
    let mut first = raw.accept();
    let filler = fill(&raw.listener, &dirs.sockets.join("name"));
    first.write_all(&opening(worker, store, 1)).unwrap();
    assert!(matches!(answer(&mut first), Some(Answer::Opened { .. })));
    std::thread::sleep(stall * 2);
    drop((raw.accept(), filler));
    assert!(matches!(
        raw.open(worker, store, 1).1,
        Answer::Opened { .. }
    ));
}

/// Whatever one process sends, the other one's requests succeed, and the
/// storage program stays small.
#[cfg(target_os = "linux")]
#[test]
fn a_hostile_process_harms_only_itself() {
    let dirs = Dirs::new("hostile");
    let program = dirs.start();
    let (worker, store) = claimed_store(&program);
    let victim = claimed_store(&program);
    let socket = dirs.sockets.join("victim");
    let mut other = Sandbox::start(&socket);
    assert_ne!(other.start, me());
    program
        .attach("victim", other.start, &socket, &[victim.0])
        .unwrap();
    other.begin(victim, "rows");
    assert_eq!(other.ask("check"), 0);

    let raw = Raw::bind(&program, &dirs.sockets, "raw", &[worker]);
    let mut rng = Rng::new();
    let mut random = |len: u64| -> Vec<u8> { (0..len).map(|_| rng.next() as u8).collect() };
    let before = program.peak_memory();
    let stop = AtomicBool::new(false);
    let saved = AtomicU32::new(0);
    // Two more rows of the other process, so one that began after the call.
    let others_go_on = |what: &str| {
        let until = Instant::now() + Duration::from_secs(20);
        let before = saved.load(Ordering::Relaxed);
        while saved.load(Ordering::Relaxed) < before + 2 {
            if Instant::now() >= until {
                panic!("{what}");
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    std::thread::scope(|scope| {
        let (stop, saved) = (&stop, &saved);
        let rows = scope.spawn(move || {
            let (mut n, mut slowest) = (0, Duration::ZERO);
            while !stop.load(Ordering::Relaxed) {
                let start = Instant::now();
                n += 1;
                assert_eq!(other.ask("insert"), n);
                saved.fetch_add(1, Ordering::Relaxed);
                slowest = slowest.max(start.elapsed());
            }
            assert_eq!(other.ask("check"), n);
            (n, slowest)
        });
        // Unwinding drops this before the scope joins the writer.
        let finish = Stop(stop);

        // Not a message, cut off, or with an impossible length.
        for len in [0u32, 1, 65, 1 << 20, u32::MAX] {
            let mut bytes = VERSION.to_vec();
            bytes.extend(len.to_le_bytes());
            bytes.extend(random(200));
            let mut stream = raw.send(&bytes);
            assert!(answer(&mut stream).is_none(), "{len}");
        }
        for _ in 0..50 {
            let len = rng_len(&mut random);
            drop(raw.send(&random(len)));
            let (mut stream, opened) = raw.open(worker, store, 1);
            assert!(matches!(opened, Answer::Opened { .. }));
            let _ = stream.write_all(&random(len));
            // Ends or waits for more: both are its own affair.
        }
        // Lots of answers that nobody reads.
        let (mut deaf, _) = raw.open(worker, store, 1);
        deaf.set_write_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let reads = request(Request::Read { page: 1 }).repeat(10_000);
        for _ in 0..100 {
            if deaf.write_all(&reads).is_err() {
                break;
            }
        }
        others_go_on("answers nobody reads");
        // Many connections that each promise a save as large as can be, and
        // send some of it.
        let endless: Vec<_> = (0..40)
            .map(|_| {
                let (mut stream, _) = raw.open(worker, store, 1);
                stream
                    .write_all(&request(Request::Save(SaveHead {
                        store,
                        owner: 1,
                        last: 0,
                        size: u32::MAX,
                        count: u32::MAX,
                    })))
                    .unwrap();
                stream.write_all(&1u32.to_le_bytes().repeat(5000)).unwrap();
                stream
            })
            .collect();
        others_go_on("large saves");
        // A refused save without end.
        let (mut refused, _) = raw.open(worker, store, 1);
        refused.write_all(&save_start(store, 77, 1 << 20)).unwrap();
        for _ in 0..64 {
            refused.write_all(&[3; 1 << 20]).unwrap();
        }
        others_go_on("a refused save");
        // One accepted save of 64 MB.
        let (mut large, _) = raw.open(worker, store, 1);
        drop((endless, refused));
        large.write_all(&save_start(store, 0, 1 << 14)).unwrap();
        for part in 0..64 {
            if part == 32 {
                others_go_on("one large save");
            }
            large.write_all(&[4; 1 << 20]).unwrap();
        }
        assert!(matches!(answer(&mut large), Some(Answer::Saved(1))));

        drop(finish);
        let (n, slowest) = rows.join().unwrap();
        println!("the other process saved {n} rows, the slowest took {slowest:?}");
        assert!(n > 10);
    });
    let grown = program.peak_memory() - before;
    println!("memory of the storage program grew by {} KB", grown / 1024);
    assert!(grown < 32 << 20, "{grown}");
}

#[cfg(target_os = "linux")]
fn rng_len(random: &mut impl FnMut(u64) -> Vec<u8>) -> u64 {
    u64::from(random(1)[0])
}
