//! The real sandbox process next to a storage program in a process of its own,
//! and the few frames to prepare code with a database and to call it. Used by
//! the tests and by the benchmark.

#![allow(dead_code, reason = "not every user needs all of it")]

use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use iso4_storage::{faults, StoreId, WorkerId};
use iso4_storage_link::message::Attach;
use iso4_storage_link::{Control, Deadline, ProcessStart};
use iso4_types::DatabaseId;

const LIMIT: Duration = Duration::from_secs(20);

const STORAGE: &str = "ISO4_TEST_STORAGE_PROGRAM";

/// The storage program, if this process was started as one: the test program
/// starts itself again, because cargo names it no binary of another package.
pub fn storage_program() {
    let Ok(args) = std::env::var(STORAGE) else {
        return;
    };
    let (data, control) = args.split_once('\n').unwrap();
    let fault = Path::new(control).with_file_name("fault");
    faults::set_process_hook(Box::new(move |op| at_fault(&fault, op)));
    let limits = iso4_storage_server::Limits::default();
    iso4_storage_server::Server::open(Path::new(data), Path::new(control), limits)
        .unwrap()
        .run();
}

/// What happens to the next save of a store: see [`Storage::set_fault`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fault {
    KillBefore,
    KillAfter,
    /// The disk reports an error when the save is flushed.
    Fail,
    /// The save is flushed only once [`Storage::clear_fault`] is called.
    Hang,
}

fn at_fault(fault: &Path, op: &faults::Op<'_>) -> faults::Answer {
    let (faults::Op::Write { path, .. } | faults::Op::Flush(path)) = op else {
        return faults::Answer::Go;
    };
    let Ok(set) = std::fs::read_to_string(fault) else {
        return faults::Answer::Go;
    };
    let (what, store) = set.split_once(' ').unwrap();
    if !path.ends_with(Path::new(store).join("log")) {
        return faults::Answer::Go;
    }
    let flush = matches!(op, faults::Op::Flush(_));
    match what {
        "KillBefore" => std::process::exit(1),
        "KillAfter" if flush => {
            std::fs::File::open(path).unwrap().sync_all().unwrap();
            std::process::exit(1)
        }
        "Fail" if flush => {
            std::fs::remove_file(fault).unwrap();
            return faults::Answer::Fail;
        }
        "Hang" if flush => {
            let hangs = fault.with_extension("hangs");
            std::fs::write(&hangs, "").unwrap();
            while fault.exists() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        _ => {}
    }
    faults::Answer::Go
}

/// Kills the process, however the test ends.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub struct Storage {
    program: Mutex<Option<Process>>,
    pub dir: PathBuf,
    data: PathBuf,
    control: Control,
}

impl Drop for Storage {
    fn drop(&mut self) {
        *self.program.lock().unwrap() = None;
        let _ = std::fs::remove_dir_all(&self.dir);
        let _ = std::fs::remove_dir_all(&self.data);
    }
}

fn new_dir(parent: &Path) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = parent.join(format!("iso4-env-db-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

impl Storage {
    pub fn start() -> Self {
        // The path of a socket has to be short, the files need a real disk.
        let dir = new_dir(&std::env::temp_dir());
        let storage = Self {
            program: Mutex::new(None),
            data: new_dir(Path::new(env!("CARGO_TARGET_TMPDIR"))),
            control: Control::new(&dir.join("control"), Deadline::new(Instant::now())),
            dir,
        };
        storage.restart();
        storage
    }

    /// Kills the storage program if it runs, and starts it.
    pub fn restart(&self) {
        let mut program = self.program.lock().unwrap();
        *program = None;
        let control = self.dir.join("control");
        let _ = std::fs::remove_file(&control);
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["storage_program", "--exact", "--ignored", "--nocapture"])
            .env(
                STORAGE,
                format!("{}\n{}", self.data.display(), control.display()),
            )
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        *program = Some(Process(child));
        let until = Instant::now() + LIMIT;
        while UnixStream::connect(&control).is_err() {
            assert!(Instant::now() < until, "the storage program never started");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// For the next save of `id`.
    pub fn set_fault(&self, fault: Fault, id: DatabaseId) {
        let store = StoreId::from_bytes(id.store);
        let new = self.dir.join("fault.new");
        std::fs::write(&new, format!("{fault:?} {store}")).unwrap();
        std::fs::rename(new, self.dir.join("fault")).unwrap();
    }

    /// Until a save hangs because of [`Fault::Hang`].
    pub fn wait_for_hang(&self) {
        let until = Instant::now() + LIMIT;
        while std::fs::remove_file(self.dir.join("fault.hangs")).is_err() {
            assert!(Instant::now() < until, "no save hangs");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn clear_fault(&self) {
        let _ = std::fs::remove_file(self.dir.join("fault"));
    }

    pub fn kill(&self) {
        *self.program.lock().unwrap() = None;
    }

    /// `SIGSTOP` or `SIGCONT`.
    pub fn signal(&self, signal: i32) {
        let program = self.program.lock().unwrap();
        let pid = program.as_ref().unwrap().0.id() as i32;
        // SAFETY: a signal to our own child, which was not waited for.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    }

    fn control(&self) -> &Control {
        self.control.deadline.set(Instant::now() + LIMIT);
        &self.control
    }

    /// A new database of a new worker.
    pub fn create(&self) -> DatabaseId {
        let worker = self.control().create_worker().unwrap();
        let store = self.control().create_store(worker).unwrap();
        self.claim(DatabaseId {
            worker: *worker.bytes(),
            store: *store.bytes(),
            owner: 0,
        })
    }

    /// The same database for a new owner.
    pub fn claim(&self, id: DatabaseId) -> DatabaseId {
        let (worker, store) = (
            WorkerId::from_bytes(id.worker),
            StoreId::from_bytes(id.store),
        );
        DatabaseId {
            owner: self.control().claim(worker, store).unwrap(),
            ..id
        }
    }
}

/// The real `iso4-v8`.
pub struct Sandbox {
    process: Process,
    dir: PathBuf,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = self.process.0.kill();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Sandbox {
    /// With `--storage-socket`, unless `flags` are given in its place.
    pub fn start(flags: Option<&[&str]>) -> Self {
        Self::start_binary(Path::new(env!("CARGO_BIN_EXE_iso4-v8")), flags)
    }

    pub fn start_binary(binary: &Path, flags: Option<&[&str]>) -> Self {
        let dir = new_dir(&std::env::temp_dir());
        let mut command = Command::new(binary);
        command.arg("--socket").arg(dir.join("sock"));
        command.args(["--id", "1", "--cores", "4"]);
        match flags {
            Some(flags) => command.args(flags),
            None => command.arg("--storage-socket").arg(dir.join("storage")),
        };
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(dir.join("log")).unwrap())
            .spawn()
            .unwrap();
        let sandbox = Self {
            process: Process(child),
            dir,
        };
        let until = Instant::now() + LIMIT;
        while UnixStream::connect(sandbox.dir.join("sock")).is_err() {
            assert!(Instant::now() < until, "{}", sandbox.log());
            std::thread::sleep(Duration::from_millis(1));
        }
        sandbox
    }

    pub fn pid(&self) -> u32 {
        self.process.0.id()
    }

    /// The CPU time of the process so far, in ticks of 10 ms.
    #[cfg(target_os = "linux")]
    pub fn cpu_ticks(&self) -> u64 {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", self.pid())).unwrap();
        let after_name = stat.rsplit_once(") ").unwrap().1;
        let times = after_name.split(' ').skip(11).take(2);
        times.map(|ticks| ticks.parse::<u64>().unwrap()).sum()
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("log")).unwrap()
    }

    pub fn storage_socket(&self) -> PathBuf {
        self.dir.join("storage")
    }

    /// Lets this process use the databases of these workers.
    pub fn attach(&self, storage: &Storage, databases: &[DatabaseId]) {
        let attach = Attach {
            name: format!("sandbox{}", self.pid()),
            process: ProcessStart::of(self.pid()).unwrap(),
            socket: self.storage_socket(),
            workers: databases
                .iter()
                .map(|id| WorkerId::from_bytes(id.worker))
                .collect(),
        };
        storage.control().attach(attach).unwrap();
    }

    pub fn connect(&self) -> Connection {
        let stream = UnixStream::connect(self.dir.join("sock")).unwrap();
        stream.set_read_timeout(Some(LIMIT * 3)).unwrap();
        let mut connection = Connection {
            stream,
            next: 1,
            programs: HashMap::new(),
            hashes: HashMap::new(),
            answers: HashMap::new(),
            reports: HashMap::new(),
            took: HashMap::new(),
        };
        let mut auth = Vec::new();
        push_text(&mut auth, crate::common::VERSION);
        auth.extend([0, 0]);
        auth.extend(3u32.to_be_bytes());
        auth.extend([0xFF, 0x0F, 0x30]);
        auth.extend(16u32.to_be_bytes());
        auth.extend([0xAB; 16]);
        connection.send(0x01, &auth);
        let hello = connection.read();
        assert_eq!(hello[..2], [0x05, 0], "Hello, status ok");
        connection
    }
}

fn push_text(out: &mut Vec<u8>, text: &str) {
    out.extend((text.len() as u32).to_be_bytes());
    out.extend(text.as_bytes());
}

/// `body` of an async function as code to prepare: its export `f` gives what
/// `body` returns, as JSON.
pub fn code(body: &str) -> String {
    format!(
        "export const f = async () => \
         '<<' + JSON.stringify(await (async () => {{ {body} }})()) + '>>'"
    )
}

/// Limits of one run, in milliseconds.
#[derive(Clone, Copy, Default)]
pub struct Times {
    pub cpu: Option<u32>,
    pub wall: Option<u32>,
    pub grace: Option<u32>,
}

/// One connection of a host.
pub struct Connection {
    stream: UnixStream,
    next: u32,
    programs: HashMap<String, Option<DatabaseId>>,
    hashes: HashMap<String, [u8; 16]>,
    /// Results that came while another one was waited for.
    answers: HashMap<u32, String>,
    /// How work after a result ended.
    reports: HashMap<u32, String>,
    took: HashMap<u32, [f64; 2]>,
}

impl Connection {
    fn send(&mut self, message_type: u8, payload: &[u8]) {
        let mut out = (payload.len() as u32 + 1).to_be_bytes().to_vec();
        out.push(message_type);
        out.extend(payload);
        self.stream.write_all(&out).unwrap();
    }

    fn read(&mut self) -> Vec<u8> {
        let mut len = [0; 4];
        self.stream.read_exact(&mut len).unwrap();
        let mut body = vec![0; u32::from_be_bytes(len) as usize];
        self.stream.read_exact(&mut body).unwrap();
        body
    }

    /// The answer as text: empty if the prefix is stored.
    pub fn prepare(&mut self, prefix: &str, code: &str, database: Option<DatabaseId>) -> String {
        self.prepare_with_env(prefix, code, database, None)
    }

    /// With a data global `env`, given in V8's format.
    pub fn prepare_with_env(
        &mut self,
        prefix: &str,
        code: &str,
        database: Option<DatabaseId>,
        env: Option<&[u8]>,
    ) -> String {
        let mut code_fields = Vec::new();
        push_text(&mut code_fields, code);
        code_fields.push(0); // no filename
        let mut shape = Vec::new();
        shape.extend(u32::from(env.is_some()).to_be_bytes());
        if let Some(env) = env {
            shape.push(2); // data
            push_text(&mut shape, "env");
            shape.push(1); // enumerable
            shape.extend((env.len() as u32).to_be_bytes());
            shape.extend(env);
        }
        shape.extend([0; 4]); // no imports
        let hash = iso4_wire::frame::prefix_hash(&code_fields, &shape);
        self.hashes.insert(prefix.to_string(), hash);
        let mut payload = 7u32.to_be_bytes().to_vec();
        payload.extend(hash);
        push_text(&mut payload, prefix);
        payload.push(0); // no key
        payload.extend(&code_fields);
        payload.extend([0; 2]); // default heap
        payload.extend(&shape);
        match database {
            None => payload.push(0),
            Some(id) => {
                payload.push(1);
                payload.extend(id.worker);
                payload.extend(id.store);
                payload.extend(id.owner.to_be_bytes());
            }
        }
        self.send(0x03, &payload);
        // Results of runs that go on can come before it.
        let answer = loop {
            let body = self.read();
            if body[0] == 0x03 {
                break body;
            }
            self.keep(&body);
        };
        assert_eq!(answer[..5], [0x03, 0, 0, 0, 7], "PrecompileResult");
        if answer[5] == 1 {
            return String::new();
        }
        String::from_utf8_lossy(&answer[6..]).into_owned()
    }

    /// Names a program: what is run under `name` uses this database.
    pub fn program(&mut self, name: &str, database: Option<DatabaseId>) {
        self.programs.insert(name.to_string(), database);
    }

    /// Runs `body`, see [`code`], and gives the number of the run. Each body of
    /// a program is a prefix of its own, prepared when it is first used.
    pub fn start(&mut self, program: &str, body: &str, times: Times) -> u32 {
        let prefix = format!("{program} {body}");
        let prefix = &prefix[..prefix.floor_char_boundary(180)];
        let prefix = format!("{prefix} {}", body.len());
        if !self.hashes.contains_key(&prefix) {
            let database = self.programs[program];
            assert_eq!(self.prepare(&prefix, &code(body), database), "");
        }
        self.start_prefix(&prefix, times)
    }

    /// Runs `f` of a stored prefix.
    pub fn start_prefix(&mut self, prefix: &str, times: Times) -> u32 {
        let run = self.next;
        self.next += 1;
        let mut payload = run.to_be_bytes().to_vec();
        push_text(&mut payload, prefix);
        payload.extend(self.hashes[prefix]);
        // The other limits lie between the wall limit and the grace limit.
        for (limit, others) in [(times.cpu, 0), (times.wall, 5), (times.grace, 0)] {
            match limit {
                None => payload.push(0),
                Some(ms) => {
                    payload.push(1);
                    payload.extend(ms.to_be_bytes());
                }
            }
            payload.extend(std::iter::repeat_n(0, others));
        }
        payload.extend([0; 8]); // no globals, no rebinds
        push_text(&mut payload, "f");
        // No arguments, in V8's format: an empty array.
        let args = [0xFF, 0x0F, b'A', 0, b'$', 0, 0];
        payload.extend((args.len() as u32).to_be_bytes());
        payload.extend(args);
        self.send(PREFIX_RUN, &payload);
        run
    }

    /// Also in the middle of its code.
    pub fn abort(&mut self, run: u32) {
        let mut payload = run.to_be_bytes().to_vec();
        payload.push(1);
        self.send(0x07, &payload);
    }

    /// The result of a run as text, whether it failed or not.
    pub fn finish(&mut self, run: u32) -> String {
        loop {
            if let Some(answer) = self.answers.remove(&run) {
                return answer;
            }
            let body = self.read();
            self.keep(&body);
        }
    }

    /// How the work ended that a run left open with its result.
    pub fn report(&mut self, run: u32) -> String {
        loop {
            if let Some(report) = self.reports.remove(&run) {
                return report;
            }
            let body = self.read();
            self.keep(&body);
        }
    }

    fn keep(&mut self, body: &[u8]) {
        let (to, from) = match body[0] {
            0x02 => (&mut self.answers, 9),
            0x07 => (&mut self.reports, 5),
            _ => return,
        };
        let of = u32::from_be_bytes(body[1..5].try_into().unwrap());
        if body[0] == 0x02 && body[9] == 1 {
            self.took.insert(of, times_of(body));
        }
        let text = String::from_utf8_lossy(&body[from..]).into_owned();
        assert!(to.insert(of, text).is_none(), "run {of} ended twice");
    }

    /// The total time and the CPU time of a run that gave a result, in
    /// milliseconds. After [`Self::finish`].
    pub fn took(&self, run: u32) -> [f64; 2] {
        self.took[&run]
    }

    /// The JSON of what `body` returns.
    pub fn json(&mut self, program: &str, body: &str) -> String {
        let run = self.start(program, body, Times::default());
        json_in(&self.finish(run))
    }
}

/// `wallTimeMs` and `cpuTimeMs` of a successful result.
fn times_of(body: &[u8]) -> [f64; 2] {
    let number = |at: usize| u32::from_be_bytes(body[at..at + 4].try_into().unwrap()) as usize;
    // The run, the allowance and two flags come before the value.
    let mut at = 11;
    at += 4 + number(at);
    for _list in ["skipped exports", "stdout", "stderr"] {
        let len = number(at);
        at += 4;
        for _ in 0..len {
            at += 4 + number(at);
        }
    }
    // The duration comes first.
    [at + 8, at + 16].map(|at| f64::from_be_bytes(body[at..at + 8].try_into().unwrap()))
}

/// `PrefixRun`.
const PREFIX_RUN: u8 = 0x04;

/// What code of [`code`] returned. Raw bytes follow it, and they can be `>>` too, so
/// the value itself must not contain that.
pub fn json_in(answer: &str) -> String {
    // V8 sends some texts with two bytes a character. JSON itself has no zeros.
    let text = answer.replace('\0', "");
    let json = text
        .split_once("<<")
        .and_then(|(_, rest)| rest.split_once(">>"));
    json.unwrap_or_else(|| panic!("the run failed: {answer}"))
        .0
        .to_string()
}
