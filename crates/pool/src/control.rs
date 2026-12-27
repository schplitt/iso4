//! `ctl.sock`: tells the host about its process. A connection is a membership;
//! the pool ends with the last one.

use std::collections::HashMap;
use std::io::{self, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::ExitStatus;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use iso4_pool::{
    ChildEvent, ChildGone, ChildId, GoneCause, HostProcess, Layout, Pool, PoolEvent, WakeError,
};
use iso4_wire::frame::write_frame;

/// How often the host process is looked at. Its end mostly shows at once, by
/// the closed connection.
const HOST_POLL: Duration = Duration::from_secs(1);
/// Without a member for this long after its start, the pool ends.
const JOIN_WAIT: Duration = Duration::from_secs(10);
/// Before the next try, when the pool has no thread for a process: it doubles
/// up to the longest one, until a process is ready.
const RETRY_FIRST: Duration = Duration::from_millis(250);
const RETRY_LONGEST: Duration = Duration::from_secs(30);
/// Before an old process that may still run is looked at again.
const LOOK_AGAIN: Duration = Duration::from_secs(5);
/// Messages are few and small: only a host that reads nothing for hours gets here.
const WRITE_WAIT: Duration = Duration::from_millis(100);

enum Input {
    Joined(UnixStream),
    Left(u64),
    Pool(PoolEvent),
}

/// One message to the host, as `docs/protocol.md` §9 lays it out.
#[derive(PartialEq, Eq)]
struct Message {
    kind: u8,
    payload: Vec<u8>,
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

fn push_text(payload: &mut Vec<u8>, text: &str) {
    // The causes hold at most one frame of the handshake.
    payload.extend((text.len() as u32).to_be_bytes());
    payload.extend(text.as_bytes());
}

pub(crate) struct Serving {
    pool: Pool,
    layout: Layout,
    inputs: Receiver<Input>,
    /// For the reader of each member.
    sender: Sender<Input>,
    members: HashMap<u64, UnixStream>,
    last_member: u64,
    /// Since when there is none.
    alone: Option<Instant>,
    /// The process that was reported ready and not gone.
    ready: Option<ChildId>,
    /// What a new member is told: the last end, then what followed it.
    state: Vec<Message>,
}

/// Why it is over.
enum End {
    /// The host is gone or has left.
    Host,
    /// Another supervisor owns the directory and what is in it.
    TakenOver,
}

impl Serving {
    pub(crate) fn new(pool: Pool, events: Receiver<PoolEvent>, layout: Layout) -> io::Result<Self> {
        let path = layout.control();
        // The one of a dead supervisor; this one owns the directory by now.
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let listener = UnixListener::bind(path)?;
        let (sender, inputs) = channel();
        let joined = sender.clone();
        start_thread(move || loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    if joined.send(Input::Joined(stream)).is_err() {
                        return;
                    }
                }
                // No free descriptor, for one: it may pass.
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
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
            inputs,
            sender,
            members: HashMap::new(),
            last_member: 0,
            alone: Some(Instant::now()),
            ready: None,
            state: Vec::new(),
        })
    }

    /// Returns once the pool is over and nothing of it is left.
    pub(crate) fn run(mut self, host: &HostProcess) {
        let end = self.serve(host);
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
            End::Host => layout.remove(incarnation),
            End::TakenOver => Ok(()),
        };
        // Their close tells the host that all of the above is done.
        drop(members);
        if let Err(e) = removed {
            // The process ends now, so the log's own thread would not get to it.
            let _ = writeln!(io::stderr(), "[iso4-pool] the pool directory is left: {e}");
        }
    }

    fn serve(&mut self, host: &HostProcess) -> End {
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
            match self.inputs.recv_timeout(until.min(HOST_POLL)) {
                Ok(Input::Joined(stream)) => self.join(stream),
                Ok(Input::Left(member)) => {
                    // The last one stays open until everything is cleaned up.
                    if self.members.len() == 1 {
                        return End::Host;
                    }
                    self.members.remove(&member);
                }
                Ok(Input::Pool(PoolEvent { event, .. })) => match event {
                    ChildEvent::Ready { id, pid } | ChildEvent::Adopted { id, pid, .. } => {
                        self.ready = Some(id);
                        retry = RETRY_FIRST;
                        let socket = self.layout.socket(id);
                        let socket = socket.to_string_lossy();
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
            if host.is_gone() {
                return End::Host;
            }
            if self.alone.is_some_and(|since| since.elapsed() >= JOIN_WAIT) {
                iso4_pool::log(format_args!("the host did not connect, so the pool ends"));
                return End::Host;
            }
        }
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

    fn join(&mut self, stream: UnixStream) {
        self.last_member += 1;
        let member = self.last_member;
        let reader = stream.try_clone().and_then(|mut reader| {
            let left = self.sender.clone();
            start_thread(move || {
                // It says nothing; the end of its side is what counts.
                let mut ignored = [0; 256];
                while matches!(reader.read(&mut ignored), Ok(n) if n > 0) {}
                let _ = left.send(Input::Left(member));
            })
        });
        // Without a reader its end would go unseen; the host connects again.
        if let Err(e) = reader {
            iso4_pool::log(format_args!("a host connection is refused: {e}"));
            return;
        }
        let _ = stream.set_write_timeout(Some(WRITE_WAIT));
        for message in &self.state {
            send(&stream, message);
        }
        self.members.insert(member, stream);
        self.alone = None;
    }

    fn tell(&mut self, message: Message) {
        for stream in self.members.values() {
            send(stream, &message);
        }
        self.state.push(message);
    }
}

/// A member that takes no message counts as one that left: it must not go on
/// without knowing, and its reader sees the end.
fn send(mut stream: &UnixStream, message: &Message) {
    let mut bytes = Vec::new();
    let sent = write_frame(&mut bytes, message.kind, &message.payload)
        .and_then(|()| stream.write_all(&bytes));
    if sent.is_err() {
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }
}

fn start_thread(work: impl FnOnce() + Send + 'static) -> io::Result<()> {
    std::thread::Builder::new().spawn(work).map(drop)
}
