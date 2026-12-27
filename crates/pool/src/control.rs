//! `ctl.sock`: tells the members about their process. A connection that was
//! welcomed is a membership; the pool ends with the last one.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::ExitStatus;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use iso4_pool::{
    ChildEvent, ChildGone, ChildId, GoneCause, HostProcess, Layout, Pool, PoolEvent, WakeError,
};
use iso4_wire::frame::write_frame;

use crate::join::{self, Common, Join, Refusal, Request, Secret};

/// How often the host process is looked at. Its end mostly shows at once, by
/// the closed connection.
const HOST_POLL: Duration = Duration::from_secs(1);
/// Without a member for this long after its start, the pool ends.
const JOIN_WAIT: Duration = Duration::from_secs(10);
/// One that follows a dead supervisor does not end before this, so that the
/// other members can come back. While their runs go on in the process it waits
/// for them up to [`JOIN_WAIT`].
const REJOIN_WAIT: Duration = Duration::from_millis(500);
/// How often the main process is looked at in that time.
const REJOIN_POLL: Duration = Duration::from_millis(10);
/// Before the next try, when the pool has no thread for a process: it doubles
/// up to the longest one, until a process is ready.
const RETRY_FIRST: Duration = Duration::from_millis(250);
const RETRY_LONGEST: Duration = Duration::from_secs(30);
/// Before an old process that may still run is looked at again.
const LOOK_AGAIN: Duration = Duration::from_secs(5);
/// Messages are few and small: only a host that reads nothing for hours gets here.
const WRITE_WAIT: Duration = Duration::from_millis(100);

enum Input {
    /// The first message of a connection; `Left` follows once it has ended.
    Asked(u64, UnixStream, Request),
    Left(u64),
    Pool(PoolEvent),
}

/// One message to the host, as `docs/protocol.md` §9 lays it out.
#[derive(PartialEq, Eq)]
pub(crate) struct Message {
    pub(crate) kind: u8,
    pub(crate) payload: Vec<u8>,
}

impl Message {
    fn ready(id: u64, pid: u32, socket: &str) -> Self {
        let mut payload = id.to_be_bytes().to_vec();
        payload.extend(pid.to_be_bytes());
        push_text(&mut payload, socket);
        Self { kind: 1, payload }
    }

    fn gone(id: u64, was_ready: bool, gone: &ChildGone) -> Self {
        let mut payload = id.to_be_bytes().to_vec();
        payload.push(was_ready.into());
        payload.push(matches!(gone.cause, GoneCause::Version(_)).into());
        let no_memory = matches!(gone.cause, GoneCause::NoMemory(_) | GoneCause::NoRoom);
        payload.push(no_memory.into());
        payload.push(matches!(gone.cause, GoneCause::ContainerFull { .. }).into());
        let (kind, value) = match &gone.cause {
            GoneCause::Exited(status) => exit_of(*status),
            _ => (0, 0),
        };
        payload.push(kind);
        payload.extend(value.to_be_bytes());
        let retry = gone.retry_in.unwrap_or_default().as_millis();
        payload.extend(u32::try_from(retry).unwrap_or(u32::MAX).to_be_bytes());
        push_text(&mut payload, &gone.cause.to_string());
        Self { kind: 2, payload }
    }

    /// `Gone`, with `wasReady`.
    fn ended_a_ready_one(&self) -> bool {
        self.kind == 2 && self.payload.get(8) == Some(&1)
    }

    fn unavailable(no_memory: bool, text: &str) -> Self {
        let mut payload = vec![no_memory.into()];
        push_text(&mut payload, text);
        Self { kind: 3, payload }
    }
}

/// As the child has it on `--id`.
fn number_of(id: ChildId) -> u64 {
    // One that did not fit was never started.
    id.to_wire().unwrap_or(u64::MAX)
}

fn exit_of(status: ExitStatus) -> (u8, i32) {
    use std::os::unix::process::ExitStatusExt as _;
    match (status.code(), status.signal()) {
        (Some(code), _) => (1, code),
        (None, Some(signal)) => (2, signal),
        (None, None) => (0, 0),
    }
}

pub(crate) fn push_text(payload: &mut Vec<u8>, text: &str) {
    // The causes hold at most one frame of the handshake.
    payload.extend((text.len() as u32).to_be_bytes());
    payload.extend(text.as_bytes());
}

pub(crate) struct Serving {
    pool: Pool,
    layout: Layout,
    common: Common,
    /// The app's main process: with it the pool ends.
    main: HostProcess,
    /// `None` until there is a member, unless an earlier supervisor left it.
    secret: Option<Secret>,
    inputs: Receiver<Input>,
    /// Keeps `inputs` open.
    _sender: Sender<Input>,
    members: HashMap<u64, UnixStream>,
    /// Since when there is none.
    alone: Option<Instant>,
    /// Since when members of a dead supervisor may come back to its process.
    follows_since: Option<Instant>,
    /// The only member has left, and its connection is still open.
    last_left: bool,
    /// The process that was reported ready and not gone.
    ready: Option<ChildId>,
    /// What a new member is told: the last end, then what followed it.
    state: Vec<Message>,
}

/// Why it is over.
enum End {
    /// The last member has left, or the main process is gone.
    App,
    /// Another supervisor owns the directory and what is in it.
    TakenOver,
}

impl Serving {
    /// `secret` is what an earlier supervisor left, and `follows` says that it
    /// left a child too.
    pub(crate) fn new(
        pool: Pool,
        events: Receiver<PoolEvent>,
        layout: Layout,
        common: Common,
        main: HostProcess,
        secret: Option<Secret>,
        follows: bool,
    ) -> io::Result<Self> {
        let path = layout.control();
        // The one of a dead supervisor; this one owns the directory by now.
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let listener = UnixListener::bind(path)?;
        let (sender, inputs) = channel();
        let asked = sender.clone();
        start_thread(move || {
            for member in 1..=u64::MAX {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let asked = asked.clone();
                        // Without a reader its end would go unseen; the host
                        // connects again.
                        let reader = start_thread(move || read_member(member, &stream, &asked));
                        if let Err(e) = reader {
                            iso4_pool::log(format_args!("a host connection is refused: {e}"));
                        }
                    }
                    // No free descriptor, for one: it may pass.
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        })?;
        let told = sender.clone();
        start_thread(move || {
            for event in events {
                if told.send(Input::Pool(event)).is_err() {
                    return;
                }
            }
        })?;
        Ok(Self {
            pool,
            layout,
            common,
            main,
            secret,
            inputs,
            _sender: sender,
            members: HashMap::new(),
            alone: Some(Instant::now()),
            follows_since: follows.then(Instant::now),
            last_left: false,
            ready: None,
            state: Vec::new(),
        })
    }

    /// Returns once the pool is over and nothing of it is left. Connections
    /// that wait then are closed with the process, without an answer.
    pub(crate) fn run(mut self) {
        let end = self.serve();
        if matches!(end, End::App) {
            // From here on nobody finds it; the end of the removal says if that failed.
            let _ = std::fs::remove_file(self.layout.control());
        }
        let Self {
            pool,
            layout,
            members,
            ..
        } = self;
        let incarnation = pool.incarnation();
        // Ends the processes, unless another supervisor has them.
        drop(pool);
        let removed = match end {
            End::App => layout.remove(incarnation),
            End::TakenOver => Ok(()),
        };
        // Their close tells the host that all of the above is done.
        drop(members);
        if let Err(e) = removed {
            // The process ends now, so the log's own thread would not get to it.
            let _ = writeln!(io::stderr(), "[iso4-pool] the pool directory is left: {e}");
        }
    }

    fn serve(&mut self) -> End {
        let mut wake_at = Some(Instant::now());
        let mut retry = RETRY_FIRST;
        loop {
            let now = Instant::now();
            if wake_at.is_some_and(|at| at <= now) {
                wake_at = match self.pool.wake_without_key() {
                    Ok(()) => None,
                    Err(WakeError::TakenOver) => return End::TakenOver,
                    Err(e @ WakeError::Blocked) => {
                        self.unavailable(false, &e.to_string());
                        Some(now + LOOK_AGAIN)
                    }
                    // No failure: room can come at any time, and a look is cheap.
                    Err(e @ WakeError::NoMemory) => {
                        self.unavailable(true, &e.to_string());
                        Some(now + RETRY_FIRST)
                    }
                    Err(e) => {
                        self.unavailable(false, &e.to_string());
                        let at = now + retry;
                        retry = (retry * 2).min(RETRY_LONGEST);
                        Some(at)
                    }
                };
            }
            let until = wake_at.map_or(HOST_POLL, |at| at.saturating_duration_since(now));
            let poll = if self.last_left {
                REJOIN_POLL
            } else {
                HOST_POLL
            };
            let input = self.inputs.recv_timeout(until.min(poll));
            // Before a join is answered.
            if self.main.is_gone() {
                return End::App;
            }
            match input {
                Ok(Input::Asked(member, stream, Request::Join(join))) => {
                    self.join(member, stream, &join);
                }
                Ok(Input::Asked(_, stream, Request::OtherVersion)) => {
                    refuse(&stream, &Refusal::version());
                    // Its host started this one and can do nothing with it,
                    // unless somebody was a member before.
                    if self.secret.is_none() {
                        return End::App;
                    }
                }
                Ok(Input::Left(member)) if self.members.contains_key(&member) => {
                    // The last one stays open until everything is cleaned up.
                    if self.members.len() == 1 {
                        self.last_left = true;
                    } else {
                        self.members.remove(&member);
                    }
                }
                // One that was refused.
                Ok(Input::Left(_)) => {}
                Ok(Input::Pool(PoolEvent { event, .. })) => match event {
                    ChildEvent::Ready { id, pid } | ChildEvent::Adopted { id, pid, .. } => {
                        // A new process has no runs of others.
                        if matches!(event, ChildEvent::Ready { .. }) {
                            self.follows_since = None;
                        }
                        self.ready = Some(id);
                        retry = RETRY_FIRST;
                        // Below the directory: a host goes by its own open one.
                        let socket = format!("{id}/sock");
                        // What failed before it is over; a new member would take it as the present.
                        self.state.retain(Message::ended_a_ready_one);
                        self.tell(Message::ready(number_of(id), pid, &socket));
                    }
                    ChildEvent::Gone(gone) => {
                        let was_ready = self.ready.take_if(|ready| *ready == gone.id).is_some();
                        self.state.clear();
                        self.tell(Message::gone(number_of(gone.id), was_ready, &gone));
                        // The pool itself waits after a failure.
                        wake_at = Some(Instant::now());
                    }
                    ChildEvent::Blocked { .. } => {
                        self.ready = None;
                        let text = "an old process may still run, so no other starts";
                        self.unavailable(false, text);
                        wake_at = Some(Instant::now() + LOOK_AGAIN);
                    }
                    ChildEvent::Drained { .. } => {}
                    ChildEvent::TakenOver => return End::TakenOver,
                },
                // This side holds a sender, so it is never disconnected.
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
            }
            if self.last_left && !self.others_may_come() {
                return End::App;
            }
            if self.alone.is_some_and(|since| since.elapsed() >= JOIN_WAIT) {
                iso4_pool::log(format_args!("no host joined, so the pool ends"));
                return End::App;
            }
        }
    }

    /// Whether members of the dead supervisor before this one are waited for.
    fn others_may_come(&self) -> bool {
        self.follows_since.is_some_and(|since| {
            let waited = since.elapsed();
            waited < REJOIN_WAIT || (waited < JOIN_WAIT && self.pool.running() > 0)
        })
    }

    fn unavailable(&mut self, no_memory: bool, text: &str) {
        let message = Message::unavailable(no_memory, text);
        if self.state.last() == Some(&message) {
            return;
        }
        // Only an end before it stays of what was told.
        self.state.retain(|message| message.kind == 2);
        self.tell(message);
    }

    fn join(&mut self, member: u64, stream: UnixStream, join: &Join) {
        if let Err(refusal) = self.common.check(join) {
            return refuse(&stream, &refusal);
        }
        let secret = match self.keep_secret(join.secret) {
            Ok(secret) => secret,
            Err(e) => {
                iso4_pool::log(format_args!("a host connection is refused: {e}"));
                let _ = stream.shutdown(Shutdown::Both);
                return;
            }
        };
        let _ = stream.set_write_timeout(Some(WRITE_WAIT));
        send(&stream, &self.common.welcome(&self.main, &secret));
        for message in &self.state {
            send(&stream, message);
        }
        if std::mem::take(&mut self.last_left) {
            self.members.clear();
        }
        self.members.insert(member, stream);
        self.alone = None;
    }

    /// The one secret of the directory. It is on disk before anybody is told it.
    fn keep_secret(&mut self, known: Option<Secret>) -> io::Result<Secret> {
        if let Some(secret) = self.secret {
            return Ok(secret);
        }
        let secret = match known {
            Some(secret) => secret,
            None => {
                let mut drawn = Secret::default();
                File::open("/dev/urandom")?.read_exact(&mut drawn)?;
                drawn
            }
        };
        self.layout.write_token(&secret)?;
        self.secret = Some(secret);
        Ok(secret)
    }

    fn tell(&mut self, message: Message) {
        for stream in self.members.values() {
            send(stream, &message);
        }
        self.state.push(message);
    }
}

/// Runs on a thread of its own, until the connection has ended.
fn read_member(member: u64, mut stream: &UnixStream, inputs: &Sender<Input>) {
    // Closed without a word: this is no host, or one that stands still.
    let Ok(request) = join::read(stream) else {
        return;
    };
    match stream.try_clone() {
        Ok(copy) => {
            let _ = inputs.send(Input::Asked(member, copy, request));
        }
        Err(e) => {
            iso4_pool::log(format_args!("a host connection is refused: {e}"));
            return;
        }
    }
    // It says nothing more; the end of its side is what counts.
    let mut ignored = [0; 256];
    while matches!(stream.read(&mut ignored), Ok(n) if n > 0) {}
    let _ = inputs.send(Input::Left(member));
}

/// Also ends the reader's side; what was sent still arrives.
fn refuse(stream: &UnixStream, refusal: &Refusal) {
    let _ = stream.set_write_timeout(Some(WRITE_WAIT));
    send(stream, &refusal.message());
    let _ = stream.shutdown(Shutdown::Both);
}

/// A member that takes no message counts as one that left: it must not go on
/// without knowing, and its reader sees the end.
fn send(mut stream: &UnixStream, message: &Message) {
    let mut bytes = Vec::new();
    let sent = write_frame(&mut bytes, message.kind, &message.payload)
        .and_then(|()| stream.write_all(&bytes));
    if sent.is_err() {
        let _ = stream.shutdown(Shutdown::Both);
    }
}

fn start_thread(work: impl FnOnce() + Send + 'static) -> io::Result<()> {
    std::thread::Builder::new().spawn(work).map(drop)
}
