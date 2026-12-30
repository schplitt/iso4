//! Per-connection frame glue. `handle_client` runs the handshake, then
//! becomes the connection's demux: the only socket reader, it hands run
//! requests to the [`Engine`] and routes run-tagged frames to each run's
//! [`RunHandle`] by the leading run id. Runs answer through [`ConnLink`],
//! one serialized writer, so frames from concurrent runs never interleave.
//!
//! A corrupt frame ends the demux: every run in flight on this connection
//! fails cleanly, other connections are untouched.

use std::collections::HashMap;
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use iso4_core::trace;
use iso4_core::{
    Addr, Caller, Engine, HostLink, Inbound, LinkError, NoopObserver, Outbound, Refusal, RunHandle,
};
use iso4_types as types;

use crate::outbox::Outbox;
use crate::wire;
use iso4_wire::frame as ipc;
use iso4_wire::pieces::{Arrival, Assembler, TS_TO_RUST_SPLIT};

/// How long a freshly accepted connection has to deliver its whole
/// `Authenticate` frame, measured from the first byte of the length prefix.
///
/// The host writes that frame immediately after `connect()`, so this is orders
/// of magnitude more time than the handshake actually takes; it exists so that
/// a connection which never gets around to authenticating stops occupying a
/// thread. Tests use a short deadline so the suite does not wait on it.
#[cfg(not(test))]
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(2);
#[cfg(test)]
const HANDSHAKE_DEADLINE: Duration = Duration::from_millis(200);

/// Reader that bounds the handshake as a whole rather than each read inside it.
///
/// A plain `set_read_timeout` is not enough: the socket timer restarts on every
/// successful read, so a peer that sends one byte per interval keeps its
/// connection, and its thread, for as long as it cares to. This computes the
/// time left before each read instead and hands that to the socket, so the
/// budget is spent whether the peer is silent or merely slow. `read_exact` in
/// the frame reader loops over `read`, so a partial frame is covered too.
///
/// Used for the `Authenticate` frame only. The deadline is dropped once the
/// peer is authenticated, because an idle connection is normal after that —
/// the host's pool holds connections open between runs and they may wait
/// indefinitely for the next one.
struct HandshakeReader<'a> {
    stream: &'a mut UnixStream,
    deadline: Instant,
}

impl Read for HandshakeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "handshake deadline passed",
            ));
        }
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buf)
    }
}

/// Best-effort `Hello` write on a rejected handshake. The connection is about
/// to close either way, so a write failure here is only worth a log line.
fn send_hello(
    stream: &mut UnixStream,
    status: ipc::HelloStatus,
    child: &ipc::ChildFacts,
    message: &str,
) {
    if let Err(e) = ipc::write_rust_to_ts_frame(
        stream,
        ipc::RustToTsMessageType::Hello,
        &ipc::encode_hello_payload(status, child, iso4_core::wire::probe(), message),
    ) {
        iso4_core::log!("[iso4-v8] failed to write rejection Hello frame: {e}");
    }
}

/// The connection's writer as the engine sees it: one frame per message,
/// the run's wire id from the address. A frame over the protocol ceiling is
/// refused synchronously as `TooLarge`, so the sender can substitute.
struct ConnLink {
    outbox: Outbox,
    runs: ConnRuns,
    /// The demux owns it: half values go with the connection, which a run
    /// can outlive.
    pieces: Weak<Mutex<Assembler>>,
    /// Read per completion for the slot allowance it carries.
    engine: Arc<Engine>,
}

impl HostLink for ConnLink {
    fn send(&self, to: Addr, msg: Outbound) -> Result<(), LinkError> {
        let Addr::Run(run_id) = to;
        let (message_type, head, tail) = match msg {
            Outbound::Started => {
                let out = self.outbox.send_started(run_id, || {
                    let runs = Arc::clone(&self.runs);
                    Box::new(move || {
                        let handle = runs
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .get(&run_id)
                            .map(|route| route.handle.clone());
                        if let Some(handle) = handle {
                            handle.deliver(Inbound::StartedOut);
                        }
                    })
                });
                return match out {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(LinkError::Queued),
                    Err(e) => Err(LinkError::Closed(e.to_string())),
                };
            }
            Outbound::BridgeCall {
                call_id,
                target,
                args,
            } => {
                let header =
                    wire::encode_bridge_call_header(run_id, call_id, &target, args.len() as u32);
                (ipc::RustToTsMessageType::BridgeCall, header, args)
            }
            Outbound::StreamPull { stream_id, credit } => (
                ipc::RustToTsMessageType::StreamPull,
                ipc::encode_stream_pull_payload(run_id, stream_id, credit),
                Vec::new(),
            ),
            Outbound::StreamCancel { stream_id, reason } => (
                ipc::RustToTsMessageType::StreamCancel,
                ipc::encode_stream_cancel_payload(run_id, stream_id, &reason),
                Vec::new(),
            ),
            Outbound::StreamChunk { stream_id, data } => {
                // Header as head, the chunk as tail: the data is not copied
                // again here.
                let mut head = Vec::with_capacity(12);
                head.extend_from_slice(&run_id.to_be_bytes());
                head.extend_from_slice(&stream_id.to_be_bytes());
                head.extend_from_slice(&(data.len() as u32).to_be_bytes());
                (ipc::RustToTsMessageType::StreamChunk, head, data)
            }
            Outbound::StreamEnd { stream_id, error } => (
                ipc::RustToTsMessageType::StreamEnd,
                ipc::encode_stream_end_payload(run_id, stream_id, error.as_deref()),
                Vec::new(),
            ),
            Outbound::Result { completion } => (
                ipc::RustToTsMessageType::Result,
                wire::encode_run_completion_payload(
                    run_id,
                    completion,
                    self.engine.slot_allowance(),
                ),
                Vec::new(),
            ),
            Outbound::RunComplete { report } => (
                ipc::RustToTsMessageType::RunComplete,
                wire::encode_run_complete_payload(run_id, &report),
                Vec::new(),
            ),
        };
        self.outbox
            .send_frame(message_type, head, tail)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::InvalidInput {
                    LinkError::TooLarge(e.to_string())
                } else {
                    LinkError::Closed(e.to_string())
                }
            })
    }

    fn withdraw_started(&self, to: Addr) {
        let Addr::Run(run_id) = to;
        self.outbox.withdraw_started(run_id);
    }

    /// The run's route goes before its final answer, so the host can reuse
    /// the id as soon as it has the answer. Half a value for it is freed.
    fn finished(&self, to: Addr) {
        let Addr::Run(run_id) = to;
        self.runs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&run_id);
        if let Some(pieces) = self.pieces.upgrade() {
            let mut pieces = pieces.lock().unwrap_or_else(|p| p.into_inner());
            // A half `Run` under this id stays: whether it is a duplicate is
            // decided once it is whole.
            if pieces.begun(run_id).is_some_and(|t| !starts_a_run(t)) {
                pieces.discard(run_id);
            }
        }
    }

    fn answered(&self, _to: Addr) {
        self.outbox.run_answered();
    }
}

/// Decode a run-tagged frame into the engine's message. The leading run id
/// is routing state the caller already consumed; a malformed payload is
/// reported as the run's own connection loss (the frame cannot be
/// delivered, the connection stays usable for its other runs).
fn inbound_of(frame: ipc::TsToRustFrame) -> Result<Inbound, String> {
    match frame.message_type {
        ipc::TsToRustMessageType::BridgeResponse => {
            wire::parse_bridge_response_payload(&frame.payload)
                .map(|(_run_id, call_id, result)| Inbound::BridgeResponse { call_id, result })
                .map_err(|e| format!("response decode: {e}"))
        }
        ipc::TsToRustMessageType::StreamChunk => {
            let mut payload = frame.payload;
            let chunk = ipc::parse_stream_chunk_payload(&payload)
                .map_err(|e| format!("stream chunk decode: {e}"))?;
            let stream_id = chunk.stream_id;
            // The data is the payload's tail: shift it down in place rather
            // than copying it out.
            let header = payload.len() - chunk.data.len();
            payload.drain(..header);
            Ok(Inbound::StreamChunk {
                stream_id,
                data: payload,
            })
        }
        ipc::TsToRustMessageType::StreamEnd => ipc::parse_stream_end_payload(&frame.payload)
            .map(|end| Inbound::StreamEnd {
                stream_id: end.stream_id,
                error: (!end.ok).then(|| {
                    end.error
                        .unwrap_or_else(|| "the host body source failed".to_string())
                }),
            })
            .map_err(|e| format!("stream end decode: {e}")),
        ipc::TsToRustMessageType::StreamPull => ipc::parse_stream_pull_payload(&frame.payload)
            .map(|pull| Inbound::StreamPull {
                stream_id: pull.stream_id,
                credit: pull.credit,
            })
            .map_err(|e| format!("stream pull decode: {e}")),
        ipc::TsToRustMessageType::StreamCancel => ipc::parse_stream_cancel_payload(&frame.payload)
            .map(|cancel| Inbound::StreamCancel {
                stream_id: cancel.stream_id,
                reason: cancel.reason,
            })
            .map_err(|e| format!("stream cancel decode: {e}")),
        other => Err(format!("{other:?} is not a run message")),
    }
}

fn starts_a_run(message_type: u8) -> bool {
    message_type == ipc::TsToRustMessageType::Run as u8
        || message_type == ipc::TsToRustMessageType::PrefixRun as u8
}

/// One in-flight run as the demux routes it.
struct RunRoute {
    handle: RunHandle,
    /// Per-run inbound frame cap (the run's memory budget).
    frame_cap: u32,
}

/// This connection's in-flight runs by wire run id, shared between the demux
/// and the link, which drops a run when it finishes.
type ConnRuns = Arc<Mutex<HashMap<u32, RunRoute>>>;

/// The per-run inbound frame allowance: a frame over it fails that run
/// alone. The demux read itself is bounded by the flat protocol ceiling.
fn frame_cap_for(heap: types::HeapLimits) -> u32 {
    match (heap.soft_memory_mb, heap.hard_memory_mb) {
        (0, 0) => ipc::DEFAULT_MAX_FRAME_LENGTH,
        (0, hard) => hard.saturating_mul(1024 * 1024),
        (soft, _) => soft.saturating_mul(1024 * 1024),
    }
}

/// `Err` with the host's refusal text when `frame` is not this child's key;
/// absent equals absent.
fn check_key(
    own: Option<&str>,
    frame: Option<&str>,
    what: impl FnOnce() -> String,
) -> Result<(), String> {
    if own == frame {
        return Ok(());
    }
    let what = what();
    let describe = |key: Option<&str>| match key {
        Some(k) => format!("key {k:?}"),
        None => "no key".to_string(),
    };
    iso4_core::log!(
        "[iso4-v8] {what} carries {}, this runtime has {} — refusing",
        describe(frame),
        describe(own)
    );
    Err(format!(
        "{what} carries {}, which does not match this runtime",
        describe(frame)
    ))
}

/// Every open connection of this child, shared by all sessions.
#[derive(Default)]
pub struct Connections {
    table: Mutex<ConnTable>,
    /// Set once a `Drain` found no run in flight. A run start holds it shared.
    drained: RwLock<bool>,
    /// Runs whose `Run` or `PrefixRun` is arriving in pieces.
    arriving: AtomicUsize,
    /// The send queue of every connection, in the order they opened.
    #[cfg(test)]
    outboxes: Mutex<Vec<crate::outbox::Watch>>,
}

/// One run counted in [`Connections::arriving`].
struct ArrivingRun(Arc<Connections>);

impl Drop for ArrivingRun {
    fn drop(&mut self) {
        self.0.arriving.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct ConnTable {
    next_id: u64,
    open: HashMap<u64, OpenConn>,
    /// The highest incarnation accepted from a supervisor.
    highest_incarnation: Option<u64>,
    /// A `drained` answer is out, or failed: exit once no other is pending
    /// and no Node connection is left.
    exit_armed: bool,
    /// `drained` answers neither written nor failed yet.
    drain_answers: usize,
}

impl ConnTable {
    fn exit_due(&self) -> bool {
        self.exit_armed
            && self.drain_answers == 0
            && self.open.values().all(|c| c.role != ipc::PeerRole::Node)
    }

    /// Whether a higher incarnation replaced the supervisor on connection `id`.
    fn is_replaced(&self, id: u64) -> bool {
        self.open
            .get(&id)
            .is_none_or(|c| c.incarnation.is_some() && c.incarnation < self.highest_incarnation)
    }

    fn exit_if_idle(&self) {
        if self.exit_due() {
            iso4_core::log!("[iso4-v8] drained and no Node connection left, exiting");
            #[cfg(not(test))]
            std::process::exit(0);
        }
    }
}

struct OpenConn {
    role: ipc::PeerRole,
    incarnation: Option<u64>,
    /// A clone of the socket, kept only where the fence may shut it down.
    socket: Option<UnixStream>,
}

/// A connection's entry in [`Connections`], removed when the session ends.
struct Registered {
    conns: Arc<Connections>,
    id: u64,
}

impl Drop for Registered {
    fn drop(&mut self) {
        let mut table = self.conns.table.lock().unwrap_or_else(|p| p.into_inner());
        table.open.remove(&self.id);
        table.exit_if_idle();
    }
}

impl Connections {
    /// Add an authenticated connection. A drained child refuses it
    /// (`Err(None)`), and so does a supervisor below the highest incarnation
    /// (`Err` holds the highest); one above it closes the older ones.
    fn admit(
        self: &Arc<Self>,
        role: ipc::PeerRole,
        incarnation: Option<u64>,
        socket: Option<UnixStream>,
    ) -> Result<Registered, Option<u64>> {
        let mut table = self.table.lock().unwrap_or_else(|p| p.into_inner());
        if self.is_drained() {
            return Err(None);
        }
        if let (ipc::PeerRole::Supervisor, Some(n)) = (role, incarnation) {
            match table.highest_incarnation {
                Some(highest) if n < highest => return Err(Some(highest)),
                Some(highest) if n == highest => {}
                _ => {
                    table.highest_incarnation = Some(n);
                    for conn in table.open.values() {
                        if let (ipc::PeerRole::Supervisor, Some(socket), Some(m)) =
                            (conn.role, &conn.socket, conn.incarnation)
                        {
                            if m < n {
                                let _ = socket.shutdown(std::net::Shutdown::Both);
                            }
                        }
                    }
                }
            }
        }
        let id = table.next_id;
        table.next_id += 1;
        table.open.insert(
            id,
            OpenConn {
                role,
                incarnation,
                socket,
            },
        );
        Ok(Registered {
            conns: Arc::clone(self),
            id,
        })
    }

    /// Count a run from its first piece on, until the guard drops.
    fn run_arriving(self: &Arc<Self>) -> ArrivingRun {
        // So a `Drain` being decided sees this run or comes before it.
        let _drained = self.drained.read().unwrap_or_else(|p| p.into_inner());
        self.arriving.fetch_add(1, Ordering::SeqCst);
        ArrivingRun(Arc::clone(self))
    }

    /// Whether a `Drain` was accepted; its answer may still be on its way.
    pub fn is_drained(&self) -> bool {
        *self.drained.read().unwrap_or_else(|p| p.into_inner())
    }

    /// The `StatsPush` status. Never waits: while a `Drain` is being decided
    /// it reports the memory state.
    fn status(&self, under_pressure: bool) -> &'static str {
        if self.drained.try_read().is_ok_and(|drained| *drained) {
            "draining"
        } else if under_pressure {
            "under memory pressure"
        } else {
            "ok"
        }
    }

    /// Take no fresh run from now on, if none is in flight; else change
    /// nothing. `Drained` holds the exit until `drain_answered`. `None`: the
    /// supervisor on connection `id` is replaced, nothing changed.
    fn drain(&self, id: u64, engine: &Engine) -> Option<ipc::DrainStatus> {
        // Held throughout, so a replacement is admitted before or after, not between.
        let mut table = self.table.lock().unwrap_or_else(|p| p.into_inner());
        if table.is_replaced(id) {
            return None;
        }
        if !self.is_drained() {
            let mut drained = self.drained.write().unwrap_or_else(|p| p.into_inner());
            if self.arriving.load(Ordering::SeqCst) > 0 || engine.running() > 0 {
                return Some(ipc::DrainStatus::Busy);
            }
            *drained = true;
        }
        table.drain_answers += 1;
        Some(ipc::DrainStatus::Drained)
    }

    /// A `drained` answer is out, or failed: exit now, or when the last other
    /// one is and the last Node connection ended.
    fn drain_answered(&self) {
        let mut table = self.table.lock().unwrap_or_else(|p| p.into_inner());
        table.drain_answers -= 1;
        table.exit_armed = true;
        table.exit_if_idle();
    }

    /// Revoke for the supervisor on connection `id`, unless it is replaced.
    fn revoke(&self, id: u64, engine: &Engine, prefix_id: &str, hash: &[u8; 16]) {
        let table = self.table.lock().unwrap_or_else(|p| p.into_inner());
        let revoked = !table.is_replaced(id) && engine.revoke_prefix(prefix_id, hash);
        drop(table);
        iso4_core::log!("[iso4-v8] Revoke prefix_id={prefix_id:?} (revoked={revoked})");
    }
}

/// How often a supervisor peer gets a `StatsPush` without `--tick-ms`.
pub const DEFAULT_TICK: Duration = Duration::from_millis(250);

/// One `StatsPush`: the child's load and the loop threads in a turn, both read now.
fn push_stats(engine: &Engine, conns: &Connections, outbox: &Outbox) -> std::io::Result<()> {
    // Read first: a run that starts in between counts twice rather than not at all.
    let arriving = conns.arriving.load(Ordering::SeqCst);
    let load = engine.load();
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    let stamps = engine.turn_stamps();
    let now = Instant::now();
    let turns = stamps
        .iter()
        .map(|t| ipc::TurnAge {
            age_ms: u32::try_from(now.saturating_duration_since(t.started).as_millis())
                .unwrap_or(u32::MAX),
            wall_cap_ms: u32::try_from(t.wall_cap.as_millis()).unwrap_or(u32::MAX),
        })
        .collect();
    let payload = ipc::encode_stats_push_payload(&ipc::StatsPush {
        rss_bytes: load.rss_bytes,
        idle_bytes: load.idle_bytes,
        max_cap_bytes: load.max_cap_bytes,
        instances: count(load.instances),
        running: count(load.running + arriving),
        turns,
        status: conns.status(load.under_pressure).to_string(),
    });
    outbox.send_frame(ipc::RustToTsMessageType::StatsPush, payload, Vec::new())
}

/// Push now, then every `tick` from a thread of its own, so a push does not
/// wait on the demux or a core loop. The thread stops when the returned
/// sender drops or a send fails.
fn start_stats_push(
    engine: &Arc<Engine>,
    conns: &Arc<Connections>,
    outbox: Outbox,
    tick: Duration,
) -> std::io::Result<crossbeam_channel::Sender<()>> {
    push_stats(engine, conns, &outbox)?;
    let (stop, stopped) = crossbeam_channel::bounded::<()>(0);
    let (engine, conns) = (Arc::clone(engine), Arc::clone(conns));
    std::thread::Builder::new()
        .name("iso4-stats-push".to_string())
        .spawn(move || {
            while let Err(crossbeam_channel::RecvTimeoutError::Timeout) = stopped.recv_timeout(tick)
            {
                if let Err(e) = push_stats(&engine, &conns, &outbox) {
                    iso4_core::log!("[iso4-v8] StatsPush stopped: {e}");
                    return;
                }
            }
        })?;
    Ok(stop)
}

/// `child` is this child's flags; every `Run` and `Precompile` must carry its key.
/// A supervisor peer gets a `StatsPush` right after `Hello`, then every `tick`.
pub fn handle_client(
    mut stream: UnixStream,
    engine: Arc<Engine>,
    child: Arc<ipc::ChildFacts>,
    conns: Arc<Connections>,
    tick: Duration,
) {
    // ── Step 1 & 2: authenticate ──────────────────────────────────────────

    // The first frame comes from a peer that has shown nothing yet, so it is
    // read on a deadline and against a ceiling of its own (`AUTH_MAX_FRAME_LENGTH`)
    // rather than the one sized for run payloads.
    let auth_frame = {
        let mut reader = HandshakeReader {
            stream: &mut stream,
            deadline: Instant::now() + HANDSHAKE_DEADLINE,
        };
        match ipc::read_ts_to_rust_frame_with_limit(&mut reader, ipc::AUTH_MAX_FRAME_LENGTH) {
            Ok(f) => f,
            Err(e) => {
                iso4_core::log!("[iso4-v8] failed to read first frame: {e}");
                return;
            }
        }
    };

    // Authenticated peers may idle: the host's pool keeps connections open
    // between runs, so every read after this one blocks for as long as it
    // takes. Failing to clear the deadline would put the handshake limit on an
    // idle connection, so it is fatal rather than best-effort.
    if let Err(e) = stream.set_read_timeout(None) {
        iso4_core::log!("[iso4-v8] failed to clear the handshake deadline: {e} — closing");
        return;
    }

    if auth_frame.message_type != ipc::TsToRustMessageType::Authenticate {
        iso4_core::log!(
            "[iso4-v8] expected Authenticate, got {:?} — closing",
            auth_frame.message_type
        );
        return;
    }

    // The version comes first and is read alone: past it, another version's
    // layout may differ.
    let version = match ipc::parse_authenticate_version(&auth_frame.payload) {
        Ok(v) => v,
        Err(e) => {
            iso4_core::log!("[iso4-v8] bad Authenticate payload: {e}");
            return;
        }
    };
    if version != ipc::VERSION {
        let message = format!(
            "iso4 version mismatch: the peer is {version}, this iso4-v8 binary is {}. \
             Install @iso4/sandbox and @iso4/v8-* at the same version.",
            ipc::VERSION
        );
        iso4_core::log!("[iso4-v8] {message} — closing");
        send_hello(
            &mut stream,
            ipc::HelloStatus::VersionMismatch,
            &child,
            &message,
        );
        return;
    }

    let auth = match ipc::parse_authenticate_payload(&auth_frame.payload) {
        Ok(a) => a,
        Err(e) => {
            // The payload shape itself is wrong — the peer is not speaking this
            // protocol at all, so there is nothing meaningful to reply with.
            iso4_core::log!("[iso4-v8] bad Authenticate payload: {e}");
            return;
        }
    };

    // ── V8 serialization format check ────────────────────────────────────────
    // Values cross this socket as V8 serialization blobs, so both V8s must
    // agree on the format. The host's probe is a serialized `null` whose second
    // byte is the format version Node writes; V8's ReadHeader hard-rejects
    // anything newer than the reader knows. This is a byte comparison — the
    // probe for this binary was computed once at process start in a throwaway
    // isolate, so no isolate plumbing reaches the session layer.
    //
    // Read and write are split on purpose: peer probes are accepted up to the
    // version this V8 READS (its native format), while every blob this binary
    // emits — the Hello probe included — carries the relabelled WRITE version
    // (see `blob::relabel_write_version`). One binary spans Node lines on
    // either side of V8's 15→16 format bump.
    let host_version = iso4_core::wire::probe_format_version(&auth.probe);
    let read_version = iso4_core::wire::read_format_version();
    match host_version {
        // A supervisor's probe is parsed but never compared.
        _ if auth.role == ipc::PeerRole::Supervisor => {}
        Some(v) if v <= read_version => {}
        _ => {
            let message = format!(
                "V8 serialization format mismatch between Node (writes format {}) and the \
                 iso4-v8 binary (reads up to format {read_version}). \
                 Update @iso4/sandbox and @iso4/v8-* together — they are released in lockstep.",
                host_version
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "an unrecognised format".to_string()),
            );
            iso4_core::log!("[iso4-v8] {message} — closing");
            send_hello(
                &mut stream,
                ipc::HelloStatus::V8FormatMismatch,
                &child,
                &message,
            );
            return;
        }
    }

    // Only a fenced supervisor can be shut down from elsewhere.
    let socket = match (auth.role, auth.incarnation) {
        (ipc::PeerRole::Supervisor, Some(_)) => match stream.try_clone() {
            Ok(s) => Some(s),
            Err(e) => {
                iso4_core::log!("[iso4-v8] failed to clone the connection socket: {e} — closing");
                return;
            }
        },
        _ => None,
    };
    let registered = match conns.admit(auth.role, auth.incarnation, socket) {
        Ok(r) => r,
        Err(None) => {
            iso4_core::log!(
                "[iso4-v8] this child is drained and takes no new connection — closing"
            );
            return;
        }
        Err(Some(highest)) => {
            let message = format!(
                "supervisor incarnation {} is stale: this child already accepted {highest}",
                auth.incarnation.unwrap_or_default()
            );
            iso4_core::log!("[iso4-v8] {message} — closing");
            send_hello(
                &mut stream,
                ipc::HelloStatus::StaleIncarnation,
                &child,
                &message,
            );
            return;
        }
    };

    if let Err(e) = ipc::write_rust_to_ts_frame(
        &mut stream,
        ipc::RustToTsMessageType::Hello,
        &ipc::encode_hello_payload(ipc::HelloStatus::Ok, &child, iso4_core::wire::probe(), ""),
    ) {
        iso4_core::log!("[iso4-v8] failed to write Hello frame: {e}");
        return;
    }

    iso4_core::log!("[iso4-v8] handshake complete");

    // ── Step 3: the demux loop ────────────────────────────────────────────
    //
    // This thread is the connection's only reader. Run-tagged frames
    // (BridgeResponse, stream frames, Terminate) route to the owning run's
    // channel; runs execute on the core loop threads and write their
    // outbound frames through ONE serialized writer, so frames from
    // concurrent runs never interleave mid-frame. Control frames are handled
    // inline here.
    let outbox = match Outbox::spawn(&stream) {
        Ok(o) => o,
        Err(e) => {
            iso4_core::log!("[iso4-v8] failed to start the connection writer: {e} — closing");
            return;
        }
    };
    #[cfg(test)]
    conns
        .outboxes
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(outbox.watch());
    // Before `registered` drops, which may exit: a peer that only ended its
    // write side still reads what is queued for it.
    // A run of it may still have to queue its completion. Only a Node
    // connection holds the exit, so only that one waits for its runs.
    struct FlushOnDrop {
        outbox: Outbox,
        node_of: Option<Arc<Connections>>,
    }
    impl Drop for FlushOnDrop {
        fn drop(&mut self) {
            match &self.node_of {
                Some(conns) => self.outbox.flush_runs(|| conns.is_drained()),
                None => self.outbox.flush(),
            }
        }
    }
    let _flush = FlushOnDrop {
        outbox: outbox.clone(),
        node_of: (auth.role == ipc::PeerRole::Node).then(|| Arc::clone(&conns)),
    };
    let conn_runs: ConnRuns = Arc::new(Mutex::new(HashMap::new()));
    // Declared after `_flush`, so half values go before a flush that can wait long.
    let pieces = Arc::new(Mutex::new(Assembler::new(TS_TO_RUST_SPLIT)));
    let mut arriving_runs: HashMap<u32, ArrivingRun> = HashMap::new();
    let caller = Caller {
        link: Arc::new(ConnLink {
            outbox: outbox.clone(),
            runs: Arc::clone(&conn_runs),
            pieces: Arc::downgrade(&pieces),
            engine: Arc::clone(&engine),
        }),
        observer: Arc::new(NoopObserver),
        // Bridge call ids never repeat on this connection, across runs.
        call_ids: Arc::new(AtomicU32::new(0)),
        // Only host-type descriptors stamped with this key rehydrate
        // (docs/protocol.md §4.4.6).
        brand_key: iso4_core::wire::brand_key_for_token(&auth.descriptor_token),
    };

    // However the demux ends, a panic included, every run in flight on this
    // connection fails cleanly; a warm instance's channel outlives it.
    struct FailRunsOnDrop(ConnRuns);
    impl Drop for FailRunsOnDrop {
        fn drop(&mut self) {
            let routes: Vec<RunRoute> = {
                let mut runs = self.0.lock().unwrap_or_else(|p| p.into_inner());
                runs.drain().map(|(_, r)| r).collect()
            };
            for route in routes {
                route
                    .handle
                    .deliver(Inbound::ConnectionLost { detail: None });
            }
        }
    }
    let _teardown = FailRunsOnDrop(Arc::clone(&conn_runs));
    // Dropped when the demux ends, which stops the pusher.
    let _pusher = if auth.role == ipc::PeerRole::Supervisor {
        match start_stats_push(&engine, &conns, outbox.clone(), tick) {
            Ok(stop) => Some(stop),
            // A supervisor without pushes cannot tell this child from a stuck one.
            Err(e) => {
                iso4_core::log!("[iso4-v8] cannot push stats: {e} — closing");
                return;
            }
        }
    } else {
        None
    };

    // `Assembler::room`, which only a piece changes.
    let mut room = ipc::DEFAULT_MAX_FRAME_LENGTH;
    loop {
        let mut frame = match ipc::read_ts_to_rust_frame_with_limit(&mut stream, room) {
            Ok(f) => f,
            Err(e) => {
                iso4_core::log!("[iso4-v8] {}", read_failure(&e, room));
                break;
            }
        };

        // Held until the run is started.
        let mut _arriving_run = None;
        if frame.message_type == ipc::TsToRustMessageType::Piece {
            match take_piece(&pieces, &conn_runs, &frame.payload, &mut room) {
                Ok(Arrival::Begun {
                    run_id,
                    message_type,
                    ..
                }) => {
                    if starts_a_run(message_type) {
                        arriving_runs.insert(run_id, conns.run_arriving());
                    }
                    continue;
                }
                Ok(Arrival::More) => continue,
                Ok(Arrival::Gone { run_id }) => {
                    arriving_runs.remove(&run_id);
                    continue;
                }
                Ok(Arrival::Whole {
                    run_id,
                    frame: whole,
                }) => {
                    _arriving_run = arriving_runs.remove(&run_id);
                    frame = match ipc::parse_ts_to_rust_message_type(whole.message_type) {
                        Ok(message_type) => ipc::TypedFrame {
                            message_type,
                            payload: whole.payload,
                        },
                        Err(e) => {
                            iso4_core::log!("[iso4-v8] {e} — closing");
                            break;
                        }
                    };
                }
                Err(e) => {
                    iso4_core::log!("[iso4-v8] corrupt piece: {e} — closing");
                    break;
                }
            }
        }

        // A run's later messages wait for its value; only `Terminate` overtakes.
        let ordered = matches!(
            frame.message_type,
            ipc::TsToRustMessageType::Run
                | ipc::TsToRustMessageType::PrefixRun
                | ipc::TsToRustMessageType::BridgeResponse
                | ipc::TsToRustMessageType::StreamChunk
                | ipc::TsToRustMessageType::StreamEnd
                | ipc::TsToRustMessageType::StreamPull
                | ipc::TsToRustMessageType::StreamCancel
        );
        if let Some(run_id) = peek_run_id(&frame.payload).filter(|_| ordered) {
            let pieces = pieces.lock().unwrap_or_else(|p| p.into_inner());
            if pieces.begun(run_id).is_some() {
                iso4_core::log!(
                    "[iso4-v8] {:?} inside a message in pieces of run {run_id} — closing",
                    frame.message_type
                );
                break;
            }
        }

        match frame.message_type {
            // Only whole messages come out of the pieces.
            ipc::TsToRustMessageType::Piece => {
                iso4_core::log!("[iso4-v8] a piece inside pieces — closing");
                break;
            }
            ipc::TsToRustMessageType::Close => {
                trace!("[iso4-v8] connection closed by host");
                break;
            }
            ipc::TsToRustMessageType::Authenticate => {
                iso4_core::log!("[iso4-v8] unexpected second Authenticate — closing");
                break;
            }
            ipc::TsToRustMessageType::Run => {
                let (frame_key, req) = match ipc::parse_run_payload(&frame.payload) {
                    Ok(p) => p,
                    Err(e) => {
                        iso4_core::log!("[iso4-v8] malformed Run payload: {e} — closing");
                        break;
                    }
                };
                let run_id = req.run_id;
                let what = || format!("run {run_id}");
                if let Err(message) = check_key(child.key.as_deref(), frame_key.as_deref(), what) {
                    engine.refuse(&caller, run_id, Refusal::Internal(message));
                    continue;
                }
                start_run(&engine, &conns, &conn_runs, &caller, run_id, |register| {
                    engine.run(req, &caller, &mut |handle| {
                        outbox.run_began();
                        register(handle);
                    })
                });
            }
            ipc::TsToRustMessageType::Precompile => {
                let payload = match ipc::parse_precompile_payload(&frame.payload) {
                    Ok(p) => p,
                    Err(e) => {
                        iso4_core::log!("[iso4-v8] malformed Precompile payload: {e} — closing");
                        break;
                    }
                };
                let what = || format!("Precompile of prefix id {:?}", payload.id);
                let error = match check_key(child.key.as_deref(), payload.key.as_deref(), what) {
                    Err(message) => Some(Refusal::Internal(message).to_payload()),
                    Ok(()) => engine
                        .prepare(
                            payload.id,
                            payload.code,
                            payload.filename,
                            payload.heap,
                            payload.globals,
                            payload.imports,
                            payload.hash,
                        )
                        .err()
                        .map(|e| e.to_payload()),
                };
                let result =
                    wire::encode_precompile_result_payload(payload.request_id, error.as_ref());
                if let Err(e) = outbox.send_frame(
                    ipc::RustToTsMessageType::PrecompileResult,
                    result,
                    Vec::new(),
                ) {
                    iso4_core::log!("[iso4-v8] failed to write PrecompileResult frame: {e}");
                }
            }
            ipc::TsToRustMessageType::PrefixRun => {
                let req = match ipc::parse_prefix_run_payload(&frame.payload) {
                    Ok(p) => p,
                    Err(e) => {
                        iso4_core::log!("[iso4-v8] malformed PrefixRun payload: {e} — closing");
                        break;
                    }
                };
                let run_id = req.run_id;
                start_run(&engine, &conns, &conn_runs, &caller, run_id, |register| {
                    engine.prefix_run(req, &caller, &mut |handle| {
                        outbox.run_began();
                        register(handle);
                    })
                });
            }
            ipc::TsToRustMessageType::DisposePrefix => {
                match ipc::parse_dispose_prefix_payload(&frame.payload) {
                    Ok((request_id, prefix_id)) => {
                        let (instances, running) = engine.dispose_prefix(&prefix_id);
                        let payload = if auth.role == ipc::PeerRole::Supervisor {
                            let n = |v: usize| u32::try_from(v).unwrap_or(u32::MAX);
                            let busy = (running > 0).then(|| (n(instances), n(running)));
                            ipc::encode_supervisor_dispose_result(request_id, busy)
                        } else {
                            request_id.to_be_bytes().to_vec()
                        };
                        // Answered once dropped, so the host's next Precompile of this id finds it gone.
                        if let Err(e) = outbox.send_frame(
                            ipc::RustToTsMessageType::DisposePrefixResult,
                            payload,
                            Vec::new(),
                        ) {
                            iso4_core::log!(
                                "[iso4-v8] failed to write DisposePrefixResult frame: {e}"
                            );
                        }
                    }
                    Err(e) => {
                        iso4_core::log!("[iso4-v8] malformed DisposePrefix payload: {e} — closing");
                        break;
                    }
                }
            }
            ipc::TsToRustMessageType::Drain => match ipc::parse_drain_payload(&frame.payload) {
                Ok(request_id) => {
                    let status = if auth.role == ipc::PeerRole::Supervisor {
                        match conns.drain(registered.id, &engine) {
                            Some(status) => status,
                            None => {
                                iso4_core::log!(
                                    "[iso4-v8] Drain from a replaced supervisor — closing"
                                );
                                break;
                            }
                        }
                    } else {
                        iso4_core::log!("[iso4-v8] Drain needs the supervisor role — refused");
                        ipc::DrainStatus::Refused
                    };
                    // The exit waits for the answer, not for the pushes behind it.
                    let send = if status == ipc::DrainStatus::Drained {
                        Outbox::send_and_wait
                    } else {
                        Outbox::send_frame
                    };
                    if let Err(e) = send(
                        &outbox,
                        ipc::RustToTsMessageType::DrainResult,
                        ipc::encode_drain_result_payload(request_id, status),
                        Vec::new(),
                    ) {
                        iso4_core::log!("[iso4-v8] failed to write DrainResult frame: {e}");
                    }
                    if status == ipc::DrainStatus::Drained {
                        conns.drain_answered();
                    }
                }
                Err(e) => {
                    iso4_core::log!("[iso4-v8] malformed Drain payload: {e} — closing");
                    break;
                }
            },
            ipc::TsToRustMessageType::Revoke => match ipc::parse_revoke_payload(&frame.payload) {
                Ok((prefix_id, hash)) => {
                    if auth.role == ipc::PeerRole::Supervisor {
                        conns.revoke(registered.id, &engine, &prefix_id, &hash);
                    } else {
                        iso4_core::log!("[iso4-v8] Revoke needs the supervisor role — ignored");
                    }
                }
                Err(e) => {
                    iso4_core::log!("[iso4-v8] malformed Revoke payload: {e} — closing");
                    break;
                }
            },
            ipc::TsToRustMessageType::Stats => {
                // Capacity/usage snapshot. Sent by the host's dedicated
                // control connection, so it never queues behind runs; the
                // payload is empty and the reply is one StatsResult frame.
                let stats = engine.stats();
                if let Err(e) = outbox.send_frame(
                    ipc::RustToTsMessageType::StatsResult,
                    wire::encode_stats_payload(&stats),
                    Vec::new(),
                ) {
                    iso4_core::log!("[iso4-v8] failed to write StatsResult frame: {e}");
                    break;
                }
            }
            ipc::TsToRustMessageType::ListPrefixes => {
                let request_id = match ipc::parse_list_prefixes_payload(&frame.payload) {
                    Ok(id) => id,
                    Err(e) => {
                        iso4_core::log!("[iso4-v8] malformed ListPrefixes payload: {e} — closing");
                        break;
                    }
                };
                let result = if auth.role == ipc::PeerRole::Supervisor {
                    let list = engine.list_prefixes();
                    wire::encode_list_prefixes_result_payload(
                        request_id,
                        Ok(&list),
                        ipc::DEFAULT_MAX_FRAME_LENGTH,
                    )
                } else {
                    iso4_core::log!("[iso4-v8] ListPrefixes from a node-role peer — refusing");
                    let refusal =
                        Refusal::Internal("ListPrefixes needs the supervisor role".to_string())
                            .to_payload();
                    wire::encode_list_prefixes_result_payload(
                        request_id,
                        Err(&refusal),
                        ipc::DEFAULT_MAX_FRAME_LENGTH,
                    )
                };
                if let Err(e) = outbox.send_frame(
                    ipc::RustToTsMessageType::ListPrefixesResult,
                    result,
                    Vec::new(),
                ) {
                    iso4_core::log!("[iso4-v8] failed to write ListPrefixesResult frame: {e}");
                }
            }
            ipc::TsToRustMessageType::BridgeResponse
            | ipc::TsToRustMessageType::StreamChunk
            | ipc::TsToRustMessageType::StreamEnd
            | ipc::TsToRustMessageType::StreamPull
            | ipc::TsToRustMessageType::StreamCancel => {
                if let Err(e) = route_run_frame(&conn_runs, frame) {
                    iso4_core::log!("[iso4-v8] {e} — closing");
                    break;
                }
            }
            ipc::TsToRustMessageType::Terminate => {
                if let Err(e) = route_terminate(&conn_runs, frame) {
                    iso4_core::log!("[iso4-v8] {e} — closing");
                    break;
                }
            }
        }
    }

    // Teardown happens in `FailRunsOnDrop` above — shared by the normal exit
    // here and a panic unwind.
}

/// Take one `Piece`. The first piece of a run's message decides its fate: for
/// an unknown run it is thrown away, over the run's allowance it fails that
/// run now and the rest is thrown away. `room` is what it leaves for a whole frame.
fn take_piece(
    pieces: &Mutex<Assembler>,
    conn_runs: &ConnRuns,
    payload: &[u8],
    room: &mut u32,
) -> std::io::Result<Arrival> {
    // Held over the route lookup, so a run that ends now either is unknown
    // here or frees the value in `finished`.
    let mut pieces = pieces.lock().unwrap_or_else(|p| p.into_inner());
    let arrival = pieces.push(payload)?;
    *room = pieces.room();
    let Arrival::Begun {
        run_id,
        message_type,
        total,
    } = arrival
    else {
        return Ok(arrival);
    };
    if starts_a_run(message_type) {
        return Ok(arrival);
    }
    let route = conn_runs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&run_id)
        .map(|route| (route.handle.clone(), route.frame_cap));
    match route {
        None => {
            pieces.discard(run_id);
            log_late(ipc::parse_ts_to_rust_message_type(message_type)?);
        }
        Some((handle, cap)) if total > cap => {
            pieces.discard(run_id);
            drop(pieces);
            handle.deliver(over_cap(total as usize, cap));
        }
        Some(_) => {}
    }
    Ok(arrival)
}

fn log_late(message_type: ipc::TsToRustMessageType) {
    match message_type {
        ipc::TsToRustMessageType::BridgeResponse => {
            iso4_core::log!("[iso4-v8] ignoring late BridgeResponse (run already completed)")
        }
        _ => iso4_core::log!("[iso4-v8] ignoring late stream frame (run already completed)"),
    }
}

/// What a message over its run's inbound allowance does to the run.
fn over_cap(frame_len: usize, cap: u32) -> Inbound {
    Inbound::ConnectionLost {
        detail: Some(format!(
            "frame length {frame_len} exceeds max frame length {cap}"
        )),
    }
}

/// Route one run-tagged frame (BridgeResponse / stream frames) to its run.
/// Every such payload leads with the wire run id. Unknown runs get the
/// late-frame discard (the run completed while the frame was in flight);
/// a frame over its run's inbound allowance, or one whose payload does not
/// decode, fails that run alone. A payload too short to carry a run id is
/// CORRUPT — `Err` closes the connection (the blast-radius rule:
/// unparseable framing fails this connection's runs loudly rather than
/// leaving one waiting forever).
fn route_run_frame(conn_runs: &ConnRuns, frame: ipc::TsToRustFrame) -> Result<(), String> {
    let Some(run_id) = peek_run_id(&frame.payload) else {
        return Err(format!(
            "truncated {:?} frame (no run id)",
            frame.message_type
        ));
    };
    let runs = conn_runs.lock().unwrap_or_else(|p| p.into_inner());
    let Some(route) = runs.get(&run_id) else {
        log_late(frame.message_type);
        return Ok(());
    };
    let frame_len = frame.payload.len().saturating_add(1);
    let cap = route.frame_cap;
    let handle = route.handle.clone();
    // Decoding copies the payload; finishing runs take this lock.
    drop(runs);
    let msg = if frame_len > cap as usize {
        over_cap(frame_len, cap)
    } else {
        match inbound_of(frame) {
            Ok(msg) => msg,
            Err(detail) => Inbound::ConnectionLost {
                detail: Some(detail),
            },
        }
    };
    handle.deliver(msg);
    Ok(())
}

/// Route a Terminate to its run; [`RunHandle::deliver`] decides soft or hard.
fn route_terminate(conn_runs: &ConnRuns, frame: ipc::TsToRustFrame) -> Result<(), String> {
    let (run_id, mode) = match ipc::parse_terminate_payload(&frame.payload) {
        Ok(parsed) => parsed,
        // A Terminate that cannot be parsed is corrupt framing — close the
        // connection rather than leaving the (unidentifiable) target running.
        Err(e) => return Err(format!("malformed Terminate payload: {e}")),
    };
    let handle = conn_runs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&run_id)
        .map(|route| route.handle.clone());
    let Some(handle) = handle else {
        // The run completed just before the abort landed: a benign race.
        iso4_core::log!("[iso4-v8] ignoring stray Terminate (run {run_id} already completed)");
        return Ok(());
    };
    handle.deliver(Inbound::Terminate { mode });
    Ok(())
}

/// The leading `u32` of a run-tagged payload.
fn peek_run_id(payload: &[u8]) -> Option<u32> {
    payload.first_chunk().map(|b| u32::from_be_bytes(*b))
}

/// What the log says when no further frame can be read. `room`: the longest
/// one allowed beside the messages begun in pieces.
fn read_failure(error: &std::io::Error, room: u32) -> String {
    if error.kind() == std::io::ErrorKind::UnexpectedEof {
        return "connection closed without close frame".to_string();
    }
    let max = ipc::DEFAULT_MAX_FRAME_LENGTH;
    let too_long = error.get_ref().is_some_and(|e| e.is::<ipc::FrameTooLong>());
    if too_long && room < max {
        return format!(
            "connection error: {error} (messages begun in pieces leave room for {room} of {max} bytes)"
        );
    }
    format!("connection error: {error}")
}

/// Start a run through the engine, routed under `run_id` once the engine
/// registers it. A duplicate id is refused before anything is acquired:
/// replacing a live route would strand the first run. The demux is this
/// connection's only route inserter, so the check holds through the start.
fn start_run(
    engine: &Engine,
    conns: &Connections,
    conn_runs: &ConnRuns,
    caller: &Caller,
    run_id: u32,
    start: impl FnOnce(&mut dyn FnMut(RunHandle)) -> Result<(), Refusal>,
) {
    // Held until the run is counted, so a `Drain` sees it or refuses it.
    let mut drained = Some(conns.drained.read().unwrap_or_else(|p| p.into_inner()));
    let started = if drained.as_deref() == Some(&true) {
        Err(Refusal::CapacityCpu(
            "this child is draining and takes no new runs".into(),
        ))
    } else {
        start_routed(conn_runs, run_id, |register| {
            // The engine counts a run before it registers it. Its answer may
            // wait for room in the outbox; no `Drain` waits with it.
            start(&mut |handle| {
                register(handle);
                drained = None;
            })
        })
    };
    drop(drained);
    if let Err(refusal) = started {
        engine.refuse(caller, run_id, refusal);
    }
}

fn start_routed(
    conn_runs: &ConnRuns,
    run_id: u32,
    start: impl FnOnce(&mut dyn FnMut(RunHandle)) -> Result<(), Refusal>,
) -> Result<(), Refusal> {
    let in_flight = conn_runs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains_key(&run_id);
    if in_flight {
        iso4_core::log!(
            "[iso4-v8] run {run_id} is already in flight on this connection — refusing the duplicate"
        );
        return Err(Refusal::Internal(format!(
            "run id {run_id} is already in flight on this connection; every \
             concurrent run needs a distinct id"
        )));
    }
    let mut register = |handle: RunHandle| {
        let frame_cap = frame_cap_for(handle.heap);
        let replaced = conn_runs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(run_id, RunRoute { handle, frame_cap });
        debug_assert!(replaced.is_none(), "run id checked before the start");
    };
    start(&mut register).inspect_err(|_| {
        conn_runs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&run_id);
    })
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use iso4_wire::pieces::{
        encode_piece_header, PIECE_MAX_DATA, RUST_TO_TS_SPLIT, STREAM_CHUNK_MAX_FRAME,
    };
    use std::io::Write;

    fn run_frame(message_type: ipc::TsToRustMessageType, payload: Vec<u8>) -> ipc::TsToRustFrame {
        ipc::TypedFrame {
            message_type,
            payload,
        }
    }

    #[test]
    fn run_frames_decode_into_engine_messages() {
        let mut chunk = Vec::new();
        chunk.extend_from_slice(&9u32.to_be_bytes());
        chunk.extend_from_slice(&2u32.to_be_bytes());
        chunk.extend_from_slice(&3u32.to_be_bytes());
        chunk.extend_from_slice(b"abc");
        match inbound_of(run_frame(ipc::TsToRustMessageType::StreamChunk, chunk)).unwrap() {
            Inbound::StreamChunk { stream_id, data } => {
                assert_eq!((stream_id, data.as_slice()), (2, &b"abc"[..]));
            }
            other => panic!("expected a chunk, got {other:?}"),
        }

        // ok = false with no message names the host source.
        let mut end = Vec::new();
        end.extend_from_slice(&9u32.to_be_bytes());
        end.extend_from_slice(&2u32.to_be_bytes());
        end.push(0);
        end.push(0);
        match inbound_of(run_frame(ipc::TsToRustMessageType::StreamEnd, end)).unwrap() {
            Inbound::StreamEnd { stream_id, error } => {
                assert_eq!(stream_id, 2);
                assert_eq!(error.as_deref(), Some("the host body source failed"));
            }
            other => panic!("expected an end, got {other:?}"),
        }

        let short = vec![0u8; 6];
        let err = inbound_of(run_frame(ipc::TsToRustMessageType::StreamChunk, short)).unwrap_err();
        assert!(err.contains("stream chunk decode"), "{err}");
    }

    /// A tick no test outlives: a supervisor session gets only the first push.
    const ONE_PUSH: Duration = Duration::from_secs(3600);

    /// A child started with `--id 1`, no `--kind`, and `--key` when `key` is set.
    fn facts(key: Option<&str>) -> Arc<ipc::ChildFacts> {
        Arc::new(ipc::ChildFacts {
            id: 1,
            kind: ipc::ChildKind::None,
            key: key.map(str::to_string),
        })
    }

    /// The probe a host sends. The first one starts V8, and only
    /// `init_platform` starts it for every test thread.
    fn host_probe() -> Vec<u8> {
        iso4_core::testing::init_platform();
        iso4_core::wire::probe().to_vec()
    }

    /// How long a test waits for a frame: far longer than a slow machine takes.
    const FRAME_DEADLINE: Duration = Duration::from_secs(60);

    /// The host's and the runtime's end of a connection.
    fn session_pair() -> (UnixStream, UnixStream) {
        let (host, runtime) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(FRAME_DEADLINE)).unwrap();
        host.set_write_timeout(Some(FRAME_DEADLINE)).unwrap();
        (host, runtime)
    }

    /// The next frame, or the error of a connection that ended. Panics when
    /// neither comes in time.
    fn read_frame(host: &mut impl std::io::Read) -> std::io::Result<ipc::RustToTsFrame> {
        ipc::read_rust_to_ts_frame(host).inspect_err(|e| {
            assert!(
                !matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ),
                "the session sent no frame in time and stayed open"
            );
        })
    }

    /// Both ends of a connection whose `Authenticate` already waits in the
    /// socket: a session's handshake clock runs from its start, and building
    /// the message may start V8 first.
    fn greeted_pair(payload: &[u8]) -> (UnixStream, UnixStream) {
        let (mut host, runtime) = session_pair();
        ipc::write_ts_to_rust_frame(&mut host, ipc::TsToRustMessageType::Authenticate, payload)
            .unwrap();
        (host, runtime)
    }

    /// Drive `handle_client` over a socket pair with the given Authenticate
    /// payload and return the first frame it writes back (if any).
    fn handshake(payload: Vec<u8>) -> Option<ipc::RustToTsFrame> {
        handshake_as(payload, facts(None))
    }

    /// [`handshake`] against a child with the given flags.
    fn handshake_as(payload: Vec<u8>, child: Arc<ipc::ChildFacts>) -> Option<ipc::RustToTsFrame> {
        let (mut host, runtime) = greeted_pair(&payload);
        let engine = Arc::new(iso4_core::testing::engine(0, 0));
        let server = std::thread::spawn(move || {
            handle_client(runtime, engine, child, Arc::default(), DEFAULT_TICK)
        });

        let frame = read_frame(&mut host).ok();
        drop(host);
        server.join().unwrap();
        frame
    }

    /// Spawn `handle_client` over a socket pair. Returns the host end, which
    /// the caller keeps open, plus a receiver that fires when the session
    /// thread finishes — so a session that never ends fails the test instead of
    /// hanging the suite.
    fn spawn_session() -> (UnixStream, crossbeam_channel::Receiver<()>) {
        let (host, runtime) = session_pair();
        (host, serve(runtime, None, Arc::default()))
    }

    /// The runtime half of [`spawn_session`], for a child started with `--key`
    /// when `key` is set, sharing `conns` with other sessions of that child.
    fn serve(
        runtime: UnixStream,
        key: Option<&str>,
        conns: Arc<Connections>,
    ) -> crossbeam_channel::Receiver<()> {
        let engine = Arc::new(iso4_core::testing::engine(0, 0));
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        let child = facts(key);
        std::thread::spawn(move || {
            handle_client(runtime, engine, child, conns, ONE_PUSH);
            let _ = done_tx.send(());
        });
        done_rx
    }

    #[test]
    fn a_connection_that_never_authenticates_is_dropped() {
        // `_host` stays open for the whole test, so nothing except the deadline
        // can end this session: no EOF, no error, just a peer that says
        // nothing. Before the deadline existed the read blocked forever and the
        // thread was never reclaimed.
        let (_host, done) = spawn_session();

        done.recv_timeout(HANDSHAKE_DEADLINE * 20)
            .expect("a silent peer kept its session thread");
    }

    #[test]
    fn a_first_frame_over_the_handshake_ceiling_is_refused() {
        // Valid probe bytes up front, right version — the frame is
        // refused purely for its size, which is what the pre-handshake ceiling
        // is for: how much an unproven peer can make the runtime buffer. A
        // real probe is a few bytes, so nothing legitimate comes near 4 KiB.
        let mut probe = host_probe();
        probe.resize(5_000, 0);
        let (mut host, runtime) = greeted_pair(&authenticate(probe));
        let done = serve(runtime, None, Arc::default());

        done.recv_timeout(HANDSHAKE_DEADLINE * 20)
            .expect("an oversized first frame was not refused");
        assert!(
            read_frame(&mut host).is_err(),
            "an oversized first frame must not be answered"
        );
    }

    fn authenticate(probe: Vec<u8>) -> Vec<u8> {
        authenticate_as(ipc::PeerRole::Node, probe)
    }

    fn authenticate_as(role: ipc::PeerRole, probe: Vec<u8>) -> Vec<u8> {
        authenticate_full(ipc::VERSION, role, None, probe)
    }

    fn authenticate_full(
        version: &str,
        role: ipc::PeerRole,
        incarnation: Option<u64>,
        probe: Vec<u8>,
    ) -> Vec<u8> {
        ipc::encode_authenticate_payload(&ipc::AuthenticatePayload {
            version: version.to_string(),
            role,
            incarnation,
            probe,
            descriptor_token: vec![0xab; iso4_core::wire::DESCRIPTOR_TOKEN_LEN],
        })
    }

    /// The version a `Hello` reports, right behind its status.
    fn hello_version(payload: &[u8]) -> String {
        let len = u32::from_be_bytes(payload[1..5].try_into().unwrap()) as usize;
        String::from_utf8(payload[5..5 + len].to_vec()).unwrap()
    }

    /// `status`, `probe`, `message` out of a `Hello` payload.
    fn parse_hello(payload: &[u8]) -> (u8, Vec<u8>, String) {
        let (status, _, rest) = split_hello(payload);
        let probe_len = u32::from_be_bytes(rest[0..4].try_into().unwrap()) as usize;
        let probe = rest[4..4 + probe_len].to_vec();
        let msg_start = 4 + probe_len + 4;
        let msg_len =
            u32::from_be_bytes(rest[4 + probe_len..msg_start].try_into().unwrap()) as usize;
        assert_eq!(rest.len(), msg_start + msg_len, "no trailing bytes");
        let message = String::from_utf8(rest[msg_start..msg_start + msg_len].to_vec()).unwrap();
        (status, probe, message)
    }

    /// `status`, the child facts, and the bytes from the probe on.
    fn split_hello(payload: &[u8]) -> (u8, ipc::ChildFacts, &[u8]) {
        let status = payload[0];
        // Shift so childId sits at index 1, where it sat before the version.
        let payload = &payload[4 + hello_version(payload).len()..];
        let id = u64::from_be_bytes(payload[1..9].try_into().unwrap());
        let kind = match payload[9] {
            0 => ipc::ChildKind::None,
            1 => ipc::ChildKind::Prefix,
            2 => ipc::ChildKind::Oneoff,
            3 => ipc::ChildKind::Quarantine,
            other => panic!("kind {other}"),
        };
        let (key, rest) = match payload[10] {
            0 => (None, &payload[11..]),
            1 => {
                let len = u32::from_be_bytes(payload[11..15].try_into().unwrap()) as usize;
                let key = String::from_utf8(payload[15..15 + len].to_vec()).unwrap();
                (Some(key), &payload[15 + len..])
            }
            other => panic!("key presence {other}"),
        };
        (status, ipc::ChildFacts { id, kind, key }, rest)
    }

    #[test]
    fn valid_handshake_is_acknowledged_with_the_runtime_probe() {
        let frame = handshake(authenticate(host_probe())).expect("expected a Hello frame");
        assert_eq!(frame.message_type, ipc::RustToTsMessageType::Hello);
        let (status, probe, message) = parse_hello(&frame.payload);
        assert_eq!(status, ipc::HelloStatus::Ok as u8);
        assert_eq!(probe, iso4_core::wire::probe());
        assert_eq!(message, "");
    }

    /// The read side of the read/write split: a host whose V8 natively writes
    /// format 16 (Node 27+) is accepted, because this binary READS up to 16
    /// even though it relabels its own writes to 15.
    #[test]
    fn a_format_16_probe_is_accepted() {
        let mut probe = host_probe();
        probe[1] = 0x10;
        let frame = handshake(authenticate(probe)).expect("expected a Hello frame");
        let (status, _, message) = parse_hello(&frame.payload);
        assert_eq!(status, ipc::HelloStatus::Ok as u8);
        assert_eq!(message, "");
    }

    /// The write side of the split: the Hello probe — like every blob this
    /// binary emits — advertises the relabelled format 15, so Node 22–26 can
    /// read it.
    #[test]
    fn the_hello_probe_advertises_write_format_15() {
        let frame = handshake(authenticate(host_probe())).expect("expected a Hello frame");
        let (status, probe, _) = parse_hello(&frame.payload);
        assert_eq!(status, ipc::HelloStatus::Ok as u8);
        assert_eq!(probe[0], iso4_core::wire::V8_BLOB_HEADER_TAG);
        assert_eq!(probe[1], 0x0F);
    }

    #[test]
    fn impossible_v8_format_version_is_refused_loudly() {
        // A probe claiming a serialization format far newer than anything this
        // V8 can read is refused with a reason, not a silent close.
        let probe = vec![iso4_core::wire::V8_BLOB_HEADER_TAG, 0x63, 0x30];
        let frame = handshake(authenticate(probe)).expect("expected a Hello frame");
        let (status, _, message) = parse_hello(&frame.payload);
        assert_eq!(status, ipc::HelloStatus::V8FormatMismatch as u8);
        assert!(
            message.contains("V8 serialization format mismatch"),
            "unhelpful message: {message}"
        );
    }

    #[test]
    fn probe_that_is_not_a_blob_is_refused_loudly() {
        let frame = handshake(authenticate(vec![0x01, 0x02])).expect("expected a Hello frame");
        let (status, _, message) = parse_hello(&frame.payload);
        assert_eq!(status, ipc::HelloStatus::V8FormatMismatch as u8);
        assert!(message.contains("unrecognised format"), "{message}");
    }

    #[test]
    fn version_mismatch_is_refused_loudly() {
        let payload = authenticate_full("9.9.9", ipc::PeerRole::Node, None, host_probe());
        let frame = handshake(payload).expect("expected a Hello frame");
        let (status, _, message) = parse_hello(&frame.payload);
        assert_eq!(status, ipc::HelloStatus::VersionMismatch as u8);
        assert_eq!(hello_version(&frame.payload), ipc::VERSION);
        assert!(
            message.contains("9.9.9") && message.contains(ipc::VERSION),
            "{message}"
        );
    }

    #[test]
    fn another_version_is_answered_whatever_follows_its_version() {
        // Past the version, another version's layout may differ.
        let mut payload = Vec::new();
        payload.extend_from_slice(&5u32.to_be_bytes());
        payload.extend_from_slice(b"9.9.9");
        payload.extend_from_slice(&[0xee; 3]);
        let frame = handshake(payload).expect("expected a Hello frame");
        assert_eq!(frame.payload[0], ipc::HelloStatus::VersionMismatch as u8);
        assert_eq!(hello_version(&frame.payload), ipc::VERSION);
    }

    #[test]
    fn a_supervisor_with_a_wrong_probe_is_accepted() {
        let frame = handshake(authenticate_as(ipc::PeerRole::Supervisor, vec![0x01, 0x02]))
            .expect("expected a Hello frame");
        let (status, probe, message) = parse_hello(&frame.payload);
        assert_eq!(status, ipc::HelloStatus::Ok as u8);
        assert_eq!(probe, iso4_core::wire::probe(), "the child's own probe");
        assert_eq!(message, "");
    }

    #[test]
    fn a_supervisor_still_gets_the_version_check() {
        let payload = authenticate_full("9.9.9", ipc::PeerRole::Supervisor, Some(1), host_probe());
        let frame = handshake(payload).expect("expected a Hello frame");
        let (status, _, message) = parse_hello(&frame.payload);
        assert_eq!(status, ipc::HelloStatus::VersionMismatch as u8);
        assert_eq!(hello_version(&frame.payload), ipc::VERSION);
        assert!(message.contains("9.9.9"), "{message}");
    }

    #[test]
    fn node_with_a_wrong_probe_is_still_refused() {
        let frame = handshake(authenticate_as(ipc::PeerRole::Node, vec![0x01, 0x02]))
            .expect("expected a Hello frame");
        let (status, _, _) = parse_hello(&frame.payload);
        assert_eq!(status, ipc::HelloStatus::V8FormatMismatch as u8);
    }

    #[test]
    fn an_unknown_role_closes_without_a_hello() {
        let mut payload = authenticate(host_probe());
        payload[4 + ipc::VERSION.len()] = 2;
        assert!(handshake(payload).is_none());
    }

    #[test]
    fn hello_reports_the_child_facts() {
        let child = Arc::new(ipc::ChildFacts {
            id: u64::MAX,
            kind: ipc::ChildKind::Oneoff,
            key: Some("tenant-a".to_string()),
        });
        let frame = handshake_as(authenticate(host_probe()), Arc::clone(&child))
            .expect("expected a Hello frame");
        let (status, got, _) = split_hello(&frame.payload);
        assert_eq!(status, ipc::HelloStatus::Ok as u8);
        assert_eq!(got, *child);
        // The probe and message still follow the facts, with nothing after.
        let (_, probe, message) = parse_hello(&frame.payload);
        assert_eq!(probe, iso4_core::wire::probe());
        assert_eq!(message, "");
    }

    #[test]
    fn hello_reports_no_kind_and_no_key_when_absent() {
        let frame = handshake(authenticate(host_probe())).expect("expected a Hello frame");
        let (_, got, _) = split_hello(&frame.payload);
        assert_eq!(got, *facts(None));
    }

    #[test]
    fn rejection_hellos_carry_the_child_facts() {
        let child = Arc::new(ipc::ChildFacts {
            id: 42,
            kind: ipc::ChildKind::Prefix,
            key: Some("k".to_string()),
        });
        let wrong_probe = authenticate(vec![0x01, 0x02]);
        let wrong_version = authenticate_full("9.9.9", ipc::PeerRole::Node, None, host_probe());
        for (payload, want) in [
            (wrong_probe, ipc::HelloStatus::V8FormatMismatch),
            (wrong_version, ipc::HelloStatus::VersionMismatch),
        ] {
            let frame = handshake_as(payload, Arc::clone(&child)).expect("expected a Hello frame");
            let (status, got, _) = split_hello(&frame.payload);
            assert_eq!(status, want as u8);
            assert_eq!(got, *child);
        }
    }

    // ── The supervisor incarnation fence ──────────────────────────────────

    /// Authenticate a supervisor with `incarnation` on a session sharing
    /// `conns`; returns the host end, the Hello status, and the done signal.
    fn supervisor_on(
        conns: &Arc<Connections>,
        incarnation: Option<u64>,
    ) -> (UnixStream, u8, crossbeam_channel::Receiver<()>) {
        let (mut host, runtime) = greeted_pair(&authenticate_full(
            ipc::VERSION,
            ipc::PeerRole::Supervisor,
            incarnation,
            host_probe(),
        ));
        let done = serve(runtime, None, Arc::clone(conns));
        let frame = read_frame(&mut host).expect("expected a Hello frame");
        (host, frame.payload[0], done)
    }

    #[test]
    fn a_lower_incarnation_is_refused_as_stale() {
        let conns = Arc::new(Connections::default());
        let (_newer, status, _) = supervisor_on(&conns, Some(5));
        assert_eq!(status, ipc::HelloStatus::Ok as u8);

        let (_older, status, done) = supervisor_on(&conns, Some(4));
        assert_eq!(status, ipc::HelloStatus::StaleIncarnation as u8);
        done.recv_timeout(std::time::Duration::from_secs(10))
            .expect("a stale supervisor's session ends");
    }

    #[test]
    fn an_equal_incarnation_is_accepted_and_keeps_the_other_open() {
        let conns = Arc::new(Connections::default());
        let (_first, status, first_done) = supervisor_on(&conns, Some(5));
        assert_eq!(status, ipc::HelloStatus::Ok as u8);
        let (_second, status, _) = supervisor_on(&conns, Some(5));
        assert_eq!(status, ipc::HelloStatus::Ok as u8);
        assert!(
            first_done
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "an equal incarnation must not close the first"
        );
    }

    #[test]
    fn a_higher_incarnation_closes_older_supervisors_only() {
        let conns = Arc::new(Connections::default());
        let (mut older, status, older_done) = supervisor_on(&conns, Some(1));
        assert_eq!(status, ipc::HelloStatus::Ok as u8);
        // Set while the peer is open: macOS refuses socket options once it has closed.
        older
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let (_unfenced, status, unfenced_done) = supervisor_on(&conns, None);
        assert_eq!(status, ipc::HelloStatus::Ok as u8);

        let (_newer, status, _) = supervisor_on(&conns, Some(2));
        assert_eq!(status, ipc::HelloStatus::Ok as u8);

        older_done
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the older supervisor's session ends");
        // Only stats pushes may precede the close.
        let err = loop {
            match read_frame(&mut older) {
                Ok(frame) => {
                    assert_eq!(frame.message_type, ipc::RustToTsMessageType::StatsPush);
                }
                Err(e) => break e,
            }
        };
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::UnexpectedEof,
            "the older supervisor's socket is closed"
        );
        assert!(
            unfenced_done
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "a supervisor without an incarnation takes no part in the fence"
        );
    }

    #[test]
    fn a_supervisor_without_an_incarnation_is_accepted_after_the_fence_rose() {
        let conns = Arc::new(Connections::default());
        let (_newer, status, _) = supervisor_on(&conns, Some(7));
        assert_eq!(status, ipc::HelloStatus::Ok as u8);
        let (_unfenced, status, _) = supervisor_on(&conns, None);
        assert_eq!(status, ipc::HelloStatus::Ok as u8);
    }

    // ── The demux: several runs on one connection ─────────────────────────

    use iso4_core::testing::testval::{self, TestValue};

    /// [`drain`], and the answer is the very next frame: no `Started` before it.
    fn drain_next(host: &mut UnixStream, request_id: u32) -> ipc::DrainStatus {
        send(
            host,
            ipc::TsToRustMessageType::Drain,
            &request_id.to_be_bytes(),
        );
        let answer = read_frame(host).expect("an answer");
        assert_eq!(answer.message_type, ipc::RustToTsMessageType::DrainResult);
        let (id, status) = ipc::parse_drain_result_payload(&answer.payload).unwrap();
        assert_eq!(id, request_id);
        status
    }

    fn pstr(out: &mut Vec<u8>, s: &str) {
        out.extend_from_slice(&(s.len() as u32).to_be_bytes());
        out.extend_from_slice(s.as_bytes());
    }

    fn push_key(out: &mut Vec<u8>, key: Option<&str>) {
        match key {
            Some(k) => {
                out.push(1);
                pstr(out, k);
            }
            None => out.push(0),
        }
    }

    /// A minimal `Run` payload: one bridge global "tool", explicit wall and
    /// (optionally) CPU and memory, everything else at the runtime defaults.
    fn run_payload_full(
        run_id: u32,
        code: &str,
        memory_mb: Option<u32>,
        cpu_ms: Option<u32>,
        wall_ms: u32,
    ) -> Vec<u8> {
        run_payload_keyed(run_id, None, code, memory_mb, cpu_ms, wall_ms)
    }

    /// [`run_payload_full`] with `key` right after the run id.
    fn run_payload_keyed(
        run_id: u32,
        key: Option<&str>,
        code: &str,
        memory_mb: Option<u32>,
        cpu_ms: Option<u32>,
        wall_ms: u32,
    ) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&run_id.to_be_bytes());
        push_key(&mut p, key);
        pstr(&mut p, code);
        p.push(0); // filename absent
                   // heap: memory, hardMemory; then cpu, wall, export, stdout,
                   // stderr, bridgeBytes, bridgeCalls, grace — each an Optional<u32>.
        match memory_mb {
            Some(v) => {
                p.push(1);
                p.extend_from_slice(&v.to_be_bytes());
            }
            None => p.push(0),
        }
        p.push(0); // hardMemory absent
        match cpu_ms {
            Some(v) => {
                p.push(1);
                p.extend_from_slice(&v.to_be_bytes());
            }
            None => p.push(0),
        }
        p.push(1);
        p.extend_from_slice(&wall_ms.to_be_bytes());
        p.extend_from_slice(&[0; 6]);
        // globals: one bridge def
        p.extend_from_slice(&1u32.to_be_bytes());
        p.push(0); // kind = bridge
        pstr(&mut p, "tool");
        p.push(1); // enumerable
                   // imports: none
        p.extend_from_slice(&0u32.to_be_bytes());
        p.push(0); // call absent
        p
    }

    fn run_payload_with_cpu(run_id: u32, code: &str, cpu_ms: Option<u32>, wall_ms: u32) -> Vec<u8> {
        run_payload_full(run_id, code, None, cpu_ms, wall_ms)
    }

    fn run_payload(run_id: u32, code: &str, wall_ms: u32) -> Vec<u8> {
        run_payload_full(run_id, code, None, None, wall_ms)
    }

    /// A successful BridgeResponse payload: runId, callId, ok, number value.
    fn bridge_response(run_id: u32, call_id: u32, value: f64) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&run_id.to_be_bytes());
        p.extend_from_slice(&call_id.to_be_bytes());
        p.push(1); // ok
        p.push(1); // value present
        let blob = testval::to_blob(&TestValue::Number(value));
        p.extend_from_slice(&(blob.len() as u32).to_be_bytes());
        p.extend_from_slice(&blob);
        p
    }

    /// The next frame but `Started`, which has its own tests.
    fn next_frame(host: &mut UnixStream) -> std::io::Result<ipc::RustToTsFrame> {
        loop {
            let frame = read_frame(host)?;
            if frame.message_type != ipc::RustToTsMessageType::Started {
                return Ok(frame);
            }
        }
    }

    /// [`next_frame`], with the values that come in pieces joined by `pieces`.
    fn next_whole(host: &mut UnixStream, pieces: &mut Assembler) -> ipc::RustToTsFrame {
        loop {
            let frame = whole_or_started(host, pieces);
            if frame.message_type != ipc::RustToTsMessageType::Started {
                return frame;
            }
        }
    }

    /// The next frame of any kind, with the values in pieces joined by `pieces`.
    fn whole_or_started(host: &mut UnixStream, pieces: &mut Assembler) -> ipc::RustToTsFrame {
        loop {
            let frame = read_frame(host).expect("a frame");
            if frame.message_type != ipc::RustToTsMessageType::Piece {
                return frame;
            }
            match pieces.push(&frame.payload).unwrap() {
                Arrival::Whole { frame, .. } => {
                    let kind = ipc::parse_rust_to_ts_message_type(frame.message_type);
                    return ipc::TypedFrame {
                        message_type: kind.unwrap(),
                        payload: frame.payload,
                    };
                }
                Arrival::Gone { run_id } => panic!("the runtime dropped run {run_id}'s value"),
                Arrival::Begun { .. } | Arrival::More => {}
            }
        }
    }

    /// Read the next `n` frames of every kind as (type, run id).
    fn next_kinds(host: &mut UnixStream, n: usize) -> Vec<(ipc::RustToTsMessageType, u32)> {
        (0..n)
            .map(|_| {
                let frame = read_frame(host).expect("a frame");
                let run_id = peek_run_id(&frame.payload).expect("a run id");
                if frame.message_type == ipc::RustToTsMessageType::Started {
                    assert_eq!(ipc::parse_started_payload(&frame.payload).unwrap(), run_id);
                }
                (frame.message_type, run_id)
            })
            .collect()
    }

    /// The next frame but `Started` must be a `Result`; returns (runId, decoded default export)
    /// for a success payload.
    fn read_success_result(host: &mut UnixStream) -> (u32, TestValue) {
        let frame = next_frame(host).expect("a Result frame");
        assert_eq!(frame.message_type, ipc::RustToTsMessageType::Result);
        let p = &frame.payload;
        let run_id = u32::from_be_bytes(p[0..4].try_into().unwrap());
        // p[4..8] is slotAllowance.
        assert_eq!(
            p[8], 1,
            "run {run_id} must succeed, payload says ok = {}",
            p[8]
        );
        assert_eq!(p[9], 1);
        let blob_len = u32::from_be_bytes(p[10..14].try_into().unwrap()) as usize;
        let exports = testval::from_blob(&p[14..14 + blob_len]);
        (run_id, exports)
    }

    /// Read one BridgeCall frame: (runId, callId).
    fn read_bridge_call(host: &mut UnixStream) -> (u32, u32) {
        let frame = next_frame(host).expect("a BridgeCall frame");
        assert_eq!(
            frame.message_type,
            ipc::RustToTsMessageType::BridgeCall,
            "{}",
            String::from_utf8_lossy(&frame.payload)
        );
        (
            u32::from_be_bytes(frame.payload[0..4].try_into().unwrap()),
            u32::from_be_bytes(frame.payload[4..8].try_into().unwrap()),
        )
    }

    /// [`open_session`] on an engine whose one-offs share `threads` core
    /// loops, refused once `max_waiting` wait for their first turn.
    fn open_session_on_cores(
        threads: usize,
        max_waiting: usize,
    ) -> (UnixStream, crossbeam_channel::Receiver<()>) {
        let (mut host, runtime) = greeted_pair(&authenticate_as(ipc::PeerRole::Node, host_probe()));
        let engine = Arc::new(iso4_core::testing::engine_on_cores(
            0,
            0,
            threads,
            max_waiting,
        ));
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            handle_client(runtime, engine, facts(None), Arc::default(), DEFAULT_TICK);
            let _ = done_tx.send(());
        });
        let hello = next_frame(&mut host).expect("a Hello frame");
        assert_eq!(hello.message_type, ipc::RustToTsMessageType::Hello);
        (host, done_rx)
    }

    /// A one-off that holds a core from its BridgeCall until its CPU limit.
    const HOG: &str = "tool(); for (;;) {}";

    /// Read one Result frame: (runId, ok, payload text).
    fn read_result(host: &mut UnixStream) -> (u32, bool, String) {
        result_of(&next_frame(host).expect("a Result frame"))
    }

    fn result_of(frame: &ipc::RustToTsFrame) -> (u32, bool, String) {
        assert_eq!(frame.message_type, ipc::RustToTsMessageType::Result);
        let p = &frame.payload;
        (
            u32::from_be_bytes(p[0..4].try_into().unwrap()),
            p[8] == 1,
            String::from_utf8_lossy(p).into_owned(),
        )
    }

    /// Handshake on an open connection; returns after the Hello.
    fn open_session() -> (UnixStream, crossbeam_channel::Receiver<()>) {
        open_keyed_session(None)
    }

    /// [`open_session`] for a child started with `--key <key>`.
    fn open_keyed_session(key: Option<&str>) -> (UnixStream, crossbeam_channel::Receiver<()>) {
        open_session_as(ipc::PeerRole::Node, key)
    }

    /// [`open_session`] for a peer of `role`.
    fn open_session_as(
        role: ipc::PeerRole,
        key: Option<&str>,
    ) -> (UnixStream, crossbeam_channel::Receiver<()>) {
        let (mut host, runtime) = greeted_pair(&authenticate_as(role, host_probe()));
        let done = serve(runtime, key, Arc::default());
        let hello = next_frame(&mut host).expect("a Hello frame");
        assert_eq!(hello.message_type, ipc::RustToTsMessageType::Hello);
        if role == ipc::PeerRole::Supervisor {
            let push = next_frame(&mut host).expect("the first StatsPush");
            assert_eq!(push.message_type, ipc::RustToTsMessageType::StatsPush);
        }
        (host, done)
    }

    /// A `Precompile` of `code` under `id`, no filename, default heap, no shape.
    fn precompile_payload(request_id: u32, id: &str, code: &str) -> Vec<u8> {
        precompile_keyed(request_id, id, None, code)
    }

    /// [`precompile_payload`] with `key` after the id.
    fn precompile_keyed(request_id: u32, id: &str, key: Option<&str>, code: &str) -> Vec<u8> {
        precompile_full(request_id, id, key, code, [None, None])
    }

    /// [`precompile_keyed`] with the heap block: `memoryMb`, `hardMemoryMb`.
    fn precompile_full(
        request_id: u32,
        id: &str,
        key: Option<&str>,
        code: &str,
        heap: [Option<u32>; 2],
    ) -> Vec<u8> {
        let mut code_fields = (code.len() as u32).to_be_bytes().to_vec();
        code_fields.extend_from_slice(code.as_bytes());
        code_fields.push(0); // no filename
        let shape_fields = [0u8; 8]; // globals count, imports count
        let mut v = request_id.to_be_bytes().to_vec();
        v.extend_from_slice(&ipc::prefix_hash(&code_fields, &shape_fields));
        v.extend_from_slice(&(id.len() as u32).to_be_bytes());
        v.extend_from_slice(id.as_bytes());
        push_key(&mut v, key);
        v.extend_from_slice(&code_fields);
        for line in heap {
            match line {
                Some(mb) => {
                    v.push(1);
                    v.extend_from_slice(&mb.to_be_bytes());
                }
                None => v.push(0),
            }
        }
        v.extend_from_slice(&shape_fields);
        v
    }

    fn dispose_payload(request_id: u32, id: &str) -> Vec<u8> {
        let mut v = request_id.to_be_bytes().to_vec();
        v.extend_from_slice(&(id.len() as u32).to_be_bytes());
        v.extend_from_slice(id.as_bytes());
        v
    }

    /// Send one control frame and read its answer.
    fn ask(
        host: &mut UnixStream,
        kind: ipc::TsToRustMessageType,
        payload: Vec<u8>,
    ) -> ipc::RustToTsFrame {
        ipc::write_ts_to_rust_frame(host, kind, &payload).unwrap();
        next_frame(host).expect("an answer")
    }

    #[test]
    fn dispose_prefix_is_answered_for_a_held_and_an_unknown_id() {
        let (mut host, _done) = open_session();
        let stored = ask(
            &mut host,
            ipc::TsToRustMessageType::Precompile,
            precompile_payload(1, "p", "export default 1"),
        );
        assert_eq!(
            stored.message_type,
            ipc::RustToTsMessageType::PrecompileResult
        );
        assert_eq!(stored.payload, [0, 0, 0, 1, 1, 0]);

        for (request_id, id) in [(5, "p"), (6, "never-held")] {
            let answer = ask(
                &mut host,
                ipc::TsToRustMessageType::DisposePrefix,
                dispose_payload(request_id, id),
            );
            assert_eq!(
                answer.message_type,
                ipc::RustToTsMessageType::DisposePrefixResult
            );
            assert_eq!(answer.payload, request_id.to_be_bytes());
        }

        // Dropped before the answer: the id takes other code at once.
        let again = ask(
            &mut host,
            ipc::TsToRustMessageType::Precompile,
            precompile_payload(2, "p", "export default 2"),
        );
        assert_eq!(again.payload, [0, 0, 0, 2, 1, 0]);
    }

    /// One `ListPrefixesResult` row: id, hash, state, memoryMb, hardMemoryMb.
    type ListRow = (String, [u8; 16], u8, u32, u32);

    /// Ask for the prefix list and decode an ok answer.
    fn list_prefixes(host: &mut UnixStream, request_id: u32) -> Vec<ListRow> {
        let answer = ask(
            host,
            ipc::TsToRustMessageType::ListPrefixes,
            request_id.to_be_bytes().to_vec(),
        );
        assert_eq!(
            answer.message_type,
            ipc::RustToTsMessageType::ListPrefixesResult
        );
        let p = &answer.payload;
        let u32_at = |at: usize| u32::from_be_bytes(p[at..at + 4].try_into().unwrap());
        assert_eq!(u32_at(0), request_id);
        assert_eq!(&p[4..6], &[1, 0], "ok, no error");
        let mut rows = Vec::new();
        let mut at = 10;
        for _ in 0..u32_at(6) {
            let len = u32_at(at) as usize;
            let id = String::from_utf8(p[at + 4..at + 4 + len].to_vec()).unwrap();
            at += 4 + len;
            let hash: [u8; 16] = p[at..at + 16].try_into().unwrap();
            let state = p[at + 16];
            rows.push((id, hash, state, u32_at(at + 17), u32_at(at + 21)));
            at += 25;
        }
        assert_eq!(at, p.len(), "no trailing bytes");
        rows
    }

    /// The hash a `Precompile` payload carries.
    fn hash_of(precompile: &[u8]) -> [u8; 16] {
        precompile[4..20].try_into().unwrap()
    }

    /// A `PrefixRun` of export `f` on `id`, default limits, no arguments.
    fn prefix_run_payload(run_id: u32, id: &str, hash: [u8; 16]) -> Vec<u8> {
        let mut p = run_id.to_be_bytes().to_vec();
        pstr(&mut p, id);
        p.extend_from_slice(&hash);
        p.extend_from_slice(&[0u8; 8]); // run limits, all absent
        p.extend_from_slice(&[0u8; 8]); // globals count, import rebinds count
        pstr(&mut p, "f");
        let args = testval::to_blob(&TestValue::Array(Vec::new()));
        p.extend_from_slice(&(args.len() as u32).to_be_bytes());
        p.extend_from_slice(&args);
        p
    }

    #[test]
    fn a_supervisor_lists_the_prefixes_sorted_with_their_state() {
        iso4_core::testing::init_platform();
        let (mut host, _done) = open_session_as(ipc::PeerRole::Supervisor, None);
        assert!(list_prefixes(&mut host, 1).is_empty());

        let b = precompile_full(1, "b", None, "export const f = () => 1", [None, None]);
        let a = precompile_full(
            2,
            "a",
            None,
            "export const f = () => 2",
            [Some(64), Some(100)],
        );
        let x = precompile_payload(3, "x", "throw new Error('boom')");
        for (request_id, payload) in [(1u32, &b), (2, &a), (3, &x)] {
            let stored = ask(
                &mut host,
                ipc::TsToRustMessageType::Precompile,
                payload.clone(),
            );
            assert_eq!(stored.payload, [0, 0, 0, request_id as u8, 1, 0]);
        }
        // The first run of "x" fails its cold start and marks it broken.
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::PrefixRun,
            &prefix_run_payload(1, "x", hash_of(&x)),
        )
        .unwrap();
        let failed = next_frame(&mut host).expect("a Result");
        assert_eq!(failed.message_type, ipc::RustToTsMessageType::Result);
        assert_eq!(failed.payload[8], 0, "the cold start must fail");

        let default = types::HeapLimits::default();
        let (soft, hard) = (default.soft_memory_mb, default.hard_memory_mb);
        assert_eq!(
            list_prefixes(&mut host, 2),
            [
                ("a".to_string(), hash_of(&a), 0, 64, 100),
                ("b".to_string(), hash_of(&b), 0, soft, hard),
                ("x".to_string(), hash_of(&x), 1, soft, hard),
            ]
        );

        let disposed = ask(
            &mut host,
            ipc::TsToRustMessageType::DisposePrefix,
            dispose_payload(4, "b"),
        );
        assert_eq!(
            disposed.message_type,
            ipc::RustToTsMessageType::DisposePrefixResult
        );
        let ids: Vec<String> = list_prefixes(&mut host, 3)
            .into_iter()
            .map(|row| row.0)
            .collect();
        assert_eq!(ids, ["a", "x"]);

        // The connection goes on.
        let again = ask(
            &mut host,
            ipc::TsToRustMessageType::Precompile,
            precompile_payload(5, "b", "export default 3"),
        );
        assert_eq!(again.payload, [0, 0, 0, 5, 1, 0]);
    }

    #[test]
    fn a_node_peer_is_refused_the_list_and_the_connection_goes_on() {
        let (mut host, _done) = open_session();
        let stored = ask(
            &mut host,
            ipc::TsToRustMessageType::Precompile,
            precompile_payload(1, "p", "export default 1"),
        );
        assert_eq!(stored.payload, [0, 0, 0, 1, 1, 0]);

        let refused = ask(
            &mut host,
            ipc::TsToRustMessageType::ListPrefixes,
            9u32.to_be_bytes().to_vec(),
        );
        assert_eq!(
            refused.message_type,
            ipc::RustToTsMessageType::ListPrefixesResult
        );
        assert_eq!(&refused.payload[..6], &[0, 0, 0, 9, 0, 1]);
        let text = String::from_utf8_lossy(&refused.payload);
        assert!(text.contains("ERR_INTERNAL"), "{text}");
        assert!(
            text.contains("ListPrefixes needs the supervisor role"),
            "{text}"
        );

        let again = ask(
            &mut host,
            ipc::TsToRustMessageType::Precompile,
            precompile_payload(2, "q", "export default 2"),
        );
        assert_eq!(again.payload, [0, 0, 0, 2, 1, 0]);
    }

    #[test]
    fn a_malformed_list_prefixes_closes_the_connection() {
        let (mut host, done) = open_session_as(ipc::PeerRole::Supervisor, None);
        // A valid request is answered first, so the close below is the payload's.
        assert!(list_prefixes(&mut host, 1).is_empty());
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::ListPrefixes,
            &[0, 0, 0, 2, 0],
        )
        .unwrap();
        done.recv_timeout(Duration::from_secs(5))
            .expect("a malformed ListPrefixes did not close the connection");
    }

    /// Child key, frame key, and the refusal text after "<what> carries ".
    const KEY_MISMATCHES: [(Option<&str>, Option<&str>, &str); 4] = [
        (None, Some("k"), "key \"k\""),
        (Some("k"), None, "no key"),
        (Some("k"), Some("K"), "key \"K\""),
        (Some("a b\"c"), Some("a b\"c\n"), "key \"a b\\\"c\\n\""),
    ];

    #[test]
    fn a_run_with_another_key_is_refused_and_the_connection_goes_on() {
        iso4_core::testing::init_platform();
        for (own, sent, said) in KEY_MISMATCHES {
            let (mut host, _done) = open_keyed_session(own);
            ipc::write_ts_to_rust_frame(
                &mut host,
                ipc::TsToRustMessageType::Run,
                &run_payload_keyed(1, sent, "export default 1", None, None, 10_000),
            )
            .unwrap();
            let refusal = next_frame(&mut host).expect("a refusal Result");
            assert_eq!(refusal.message_type, ipc::RustToTsMessageType::Result);
            assert_eq!(&refusal.payload[0..4], &1u32.to_be_bytes());
            assert_eq!(refusal.payload[8], 0, "the run must fail");
            let text = String::from_utf8_lossy(&refusal.payload);
            assert!(text.contains("ERR_INTERNAL"), "{text}");
            let expected = format!("run 1 carries {said}, which does not match this runtime");
            assert!(text.contains(&expected), "{own:?} {sent:?}: {text}");

            // The same connection runs a frame with the child's own key.
            ipc::write_ts_to_rust_frame(
                &mut host,
                ipc::TsToRustMessageType::Run,
                &run_payload_keyed(2, own, "export default 7", None, None, 10_000),
            )
            .unwrap();
            assert_eq!(read_success_result(&mut host).0, 2);
        }
    }

    #[test]
    fn a_precompile_with_another_key_is_refused_and_the_connection_goes_on() {
        for (own, sent, said) in KEY_MISMATCHES {
            let (mut host, _done) = open_keyed_session(own);
            let refused = ask(
                &mut host,
                ipc::TsToRustMessageType::Precompile,
                precompile_keyed(1, "p", sent, "export default 1"),
            );
            assert_eq!(
                refused.message_type,
                ipc::RustToTsMessageType::PrecompileResult
            );
            assert_eq!(&refused.payload[..6], &[0, 0, 0, 1, 0, 1]);
            let text = String::from_utf8_lossy(&refused.payload);
            assert!(text.contains("ERR_INTERNAL"), "{text}");
            let expected = format!(
                "Precompile of prefix id \"p\" carries {said}, which does not match this runtime"
            );
            assert!(text.contains(&expected), "{own:?} {sent:?}: {text}");

            // Nothing was stored: other code under the id is not ERR_PREFIX_ID_TAKEN.
            let stored = ask(
                &mut host,
                ipc::TsToRustMessageType::Precompile,
                precompile_keyed(2, "p", own, "export default 2"),
            );
            assert_eq!(stored.payload, [0, 0, 0, 2, 1, 0]);
        }
    }

    #[test]
    fn a_malformed_key_closes_the_connection() {
        let (mut host, done) = open_keyed_session(Some("k"));
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::Run,
            &run_payload_keyed(1, Some(""), "export default 1", None, None, 10_000),
        )
        .unwrap();
        done.recv_timeout(Duration::from_secs(5))
            .expect("an empty key did not close the connection");
    }

    #[test]
    fn a_close_frame_ends_the_session_while_the_socket_stays_open() {
        let (mut host, done) = open_session();

        ipc::write_ts_to_rust_frame(&mut host, ipc::TsToRustMessageType::Close, &[]).unwrap();

        done.recv_timeout(Duration::from_secs(5))
            .expect("a Close frame did not end the session");
        assert!(
            next_frame(&mut host).is_err(),
            "the runtime closes its end after Close"
        );
    }

    #[test]
    fn two_runs_interleave_on_one_connection_with_correct_routing() {
        iso4_core::testing::init_platform();
        let (mut host, _done) = open_session();

        // Two runs in flight at once on one connection, each suspended on a
        // bridge call.
        let code = "export default await tool()";
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::Run,
            &run_payload(1, code, 10_000),
        )
        .unwrap();
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::Run,
            &run_payload(2, code, 10_000),
        )
        .unwrap();

        // Both BridgeCall frames arrive (worker scheduling decides the
        // order); each leads with its owning run id.
        let mut calls = std::collections::HashMap::from([
            read_bridge_call(&mut host),
            read_bridge_call(&mut host),
        ]);
        assert_eq!(calls.len(), 2, "both runs sent bridge calls");
        let c1 = calls.remove(&1).expect("run 1 sent a call");
        let c2 = calls.remove(&2).expect("run 2 sent a call");

        // Answer run 2 first: the demux must route each response to its own
        // run, and run 2 must complete while run 1 stays suspended.
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::BridgeResponse,
            &bridge_response(2, c2, 22.0),
        )
        .unwrap();
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::BridgeResponse,
            &bridge_response(1, c1, 11.0),
        )
        .unwrap();

        let mut results = std::collections::HashMap::from([
            read_success_result(&mut host),
            read_success_result(&mut host),
        ]);
        let exports_of = |v: TestValue| match v {
            TestValue::Object(fields) => fields
                .into_iter()
                .find(|(k, _)| k == "default")
                .map(|(_, v)| v)
                .expect("a default export"),
            other => panic!("exports blob did not hold an object: {other:?}"),
        };
        assert_eq!(
            exports_of(results.remove(&1).expect("run 1 result")),
            TestValue::Number(11.0)
        );
        assert_eq!(
            exports_of(results.remove(&2).expect("run 2 result")),
            TestValue::Number(22.0)
        );
    }

    #[test]
    fn a_frame_over_a_runs_allowance_fails_that_run_alone() {
        // Item (4)'s narrowed rule: only a frame the host could never have
        // sent (over the flat protocol ceiling) kills the connection. A
        // frame within the ceiling but over ONE run's own inbound allowance
        // (its memoryMb budget) fails that run cleanly — the connection and
        // its other runs keep going.
        iso4_core::testing::init_platform();
        let (mut host, _done) = open_session();

        let code = "export default await tool()";
        // Run 1: 8 MB memory budget → 8 MiB inbound allowance.
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::Run,
            &run_payload_full(1, code, Some(8), None, 10_000),
        )
        .unwrap();
        // Run 2: no memory budget (protocol-default allowance).
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::Run,
            &run_payload(2, code, 10_000),
        )
        .unwrap();
        let mut calls = std::collections::HashMap::from([
            read_bridge_call(&mut host),
            read_bridge_call(&mut host),
        ]);
        let c1 = calls.remove(&1).expect("run 1 sent a call");
        let c2 = calls.remove(&2).expect("run 2 sent a call");

        // A 9 MiB response for run 1: inside the wire ceiling, over run 1's
        // allowance.
        let mut oversized = bridge_response(1, c1, 1.0);
        oversized.resize(9 * 1024 * 1024, 0);
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::BridgeResponse,
            &oversized,
        )
        .unwrap();

        // Run 1 fails; the connection survives and run 2 completes.
        let failure = next_frame(&mut host).expect("run 1's failure Result");
        assert_eq!(failure.message_type, ipc::RustToTsMessageType::Result);
        assert_eq!(
            u32::from_be_bytes(failure.payload[0..4].try_into().unwrap()),
            1
        );
        assert_eq!(failure.payload[8], 0, "run 1 must fail on its allowance");

        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::BridgeResponse,
            &bridge_response(2, c2, 22.0),
        )
        .unwrap();
        let (run_id, _exports) = read_success_result(&mut host);
        assert_eq!(run_id, 2, "the co-resident run completes normally");
    }

    #[test]
    fn an_abort_while_queued_for_a_first_turn_ends_the_run_before_it_starts() {
        let (mut host, _done) = open_session_on_cores(1, 1024);
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::Run,
            &run_payload_with_cpu(1, HOG, Some(500), 10_000),
        )
        .unwrap();
        assert_eq!(read_bridge_call(&mut host).0, 1, "the hog holds the core");
        // Its sync body would send a BridgeCall if it ran.
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::Run,
            &run_payload(2, "export default await tool()", 10_000),
        )
        .unwrap();
        let mut terminate = 2u32.to_be_bytes().to_vec();
        terminate.push(0); // soft
        ipc::write_ts_to_rust_frame(&mut host, ipc::TsToRustMessageType::Terminate, &terminate)
            .unwrap();

        // Answered without a core, before the hog ends.
        let (run_id, ok, text) = read_result(&mut host);
        assert_eq!((run_id, ok), (2, false));
        assert!(text.contains("ERR_ABORTED"), "{text}");
        // A BridgeCall here instead fails `read_result`: the body ran.
        let (run_id, ok, text) = read_result(&mut host);
        assert_eq!((run_id, ok), (1, false));
        assert!(text.contains("ERR_CPU_TIMEOUT"), "{text}");
    }

    #[test]
    fn started_comes_before_the_result_of_a_run_whose_code_ran_and_only_then() {
        use ipc::RustToTsMessageType::{Result as Done, Started};
        iso4_core::testing::init_platform();
        let (mut host, done) = open_session();
        let mut run = |run_id, code: &str, frames| {
            ipc::write_ts_to_rust_frame(
                &mut host,
                ipc::TsToRustMessageType::Run,
                &run_payload(run_id, code, 10_000),
            )
            .unwrap();
            next_kinds(&mut host, frames)
        };
        assert_eq!(run(1, "export default 1", 2), [(Started, 1), (Done, 1)]);
        assert_eq!(run(2, "throw 1", 2), [(Started, 2), (Done, 2)]);
        assert_eq!(run(3, "export default (", 1), [(Done, 3)]);
        drop(host);
        done.recv_timeout(FRAME_DEADLINE).expect("the session ends");
    }

    #[test]
    fn a_run_refused_or_aborted_before_its_first_turn_never_says_started() {
        use ipc::RustToTsMessageType::{BridgeCall, Result as Done, Started};
        let (mut host, done) = open_session_on_cores(1, 1);
        let mut aborts = host.try_clone().unwrap();
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::Run,
            &run_payload_with_cpu(1, HOG, Some(600_000), 600_000),
        )
        .unwrap();
        assert_eq!(next_kinds(&mut host, 2), [(Started, 1), (BridgeCall, 1)]);
        for run_id in [2, 3] {
            ipc::write_ts_to_rust_frame(
                &mut host,
                ipc::TsToRustMessageType::Run,
                &run_payload(run_id, "export default 7", 10_000),
            )
            .unwrap();
        }
        // The next frame of any kind: a `Started` fails it.
        let mut ends = |run_id, code: &str| {
            let frame = read_frame(&mut host).expect("a frame");
            let text = String::from_utf8_lossy(&frame.payload);
            let is = (frame.message_type, peek_run_id(&frame.payload).unwrap());
            assert_eq!(is, (Done, run_id), "{text}");
            assert_eq!(frame.payload[8], 0, "it failed: {text}");
            // Behind the head and the length of the code.
            assert!(frame.payload[15..].starts_with(code.as_bytes()), "{text}");
        };
        // Run 1 holds the core until its own abort.
        ends(3, "ERR_CAPACITY_CPU");
        terminate_hard(&mut aborts, 2);
        ends(2, "ERR_ABORTED");
        terminate_hard(&mut aborts, 1);
        ends(1, "ERR_ABORTED");
        drop(host);
        drop(aborts);
        done.recv_timeout(FRAME_DEADLINE).expect("the session ends");
    }

    /// Two connections to one child with a single core and the prefix `p`:
    /// `slow`, whose first run answers with 4 MB nobody reads, and `quick`.
    struct OneSlowHost {
        slow: UnixStream,
        quick: UnixStream,
        supervisor: UnixStream,
        hash: [u8; 16],
        engine: Arc<Engine>,
        conns: Arc<Connections>,
        /// Last, so that every connection is closed when it waits.
        _sessions: Sessions,
    }

    /// Ends the test with the panic of a session's thread.
    struct Sessions(Vec<std::thread::JoinHandle<()>>);

    impl Drop for Sessions {
        fn drop(&mut self) {
            if !std::thread::panicking() {
                for session in self.0.drain(..) {
                    session.join().unwrap();
                }
            }
        }
    }

    fn one_slow_host() -> OneSlowHost {
        one_slow_host_of(Some("export default 'x'.repeat(4 * 1024 * 1024)"))
    }

    /// The first run on `slow` is `big`, if any, and its result has begun.
    fn one_slow_host_of(big: Option<&str>) -> OneSlowHost {
        let engine = Arc::new(iso4_core::testing::engine_on_cores(0, 0, 1, 1024));
        let conns = Arc::new(Connections::default());
        let mut sessions = Sessions(Vec::new());
        let mut open = |role| {
            let (mut host, runtime) = greeted_pair(&authenticate_as(role, host_probe()));
            let (engine, conns) = (Arc::clone(&engine), Arc::clone(&conns));
            // Less than a piece: nothing gets out behind a large result that has begun.
            let room: libc::c_int = 4096;
            // SAFETY: `room` is one int, as the length says, and `runtime`
            // keeps the descriptor open.
            let ok = unsafe {
                libc::setsockopt(
                    std::os::fd::AsRawFd::as_raw_fd(&runtime),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&raw const room).cast(),
                    size_of_val(&room) as libc::socklen_t,
                )
            };
            assert_eq!(ok, 0);
            sessions.0.push(std::thread::spawn(move || {
                handle_client(runtime, engine, facts(None), conns, ONE_PUSH)
            }));
            next_frame(&mut host).expect("a Hello frame");
            host
        };
        let mut slow = open(ipc::PeerRole::Node);
        on_outbox(&conns, 0, crate::outbox::Watch::never_stalls);
        let mut quick = open(ipc::PeerRole::Node);
        let mut supervisor = open(ipc::PeerRole::Supervisor);
        next_frame(&mut supervisor).expect("the first StatsPush");
        let p = precompile_payload(1, "p", "export function f() { return 1 }");
        let hash = hash_of(&p);
        let stored = ask(&mut quick, ipc::TsToRustMessageType::Precompile, p);
        assert_eq!(
            stored.message_type,
            ipc::RustToTsMessageType::PrecompileResult
        );
        if let Some(big) = big {
            send(
                &mut slow,
                ipc::TsToRustMessageType::Run,
                &run_payload(1, big, 10_000),
            );
        }
        // The result has begun once more is there than the 9 bytes of the Started.
        let sent = std::time::Instant::now();
        let mut held: libc::c_int = 0;
        while big.is_some() && held <= 9 {
            // SAFETY: FIONREAD writes one int, `held`, and `slow` keeps the
            // descriptor open.
            let ok = unsafe {
                libc::ioctl(
                    std::os::fd::AsRawFd::as_raw_fd(&slow),
                    libc::FIONREAD,
                    &mut held,
                )
            };
            assert_eq!(ok, 0);
            assert!(
                sent.elapsed() < Duration::from_secs(60),
                "the socket holds {held} bytes"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        OneSlowHost {
            slow,
            quick,
            supervisor,
            hash,
            engine,
            conns,
            _sessions: sessions,
        }
    }

    impl OneSlowHost {
        /// A one-off and a call to `p` on `quick`.
        fn quick_pair(&mut self, run_id: u32) {
            let call = prefix_run_payload(run_id + 1, "p", self.hash);
            let runs = [
                (
                    ipc::TsToRustMessageType::Run,
                    run_payload(run_id, "export default 1", 10_000),
                ),
                (ipc::TsToRustMessageType::PrefixRun, call),
            ];
            for (kind, payload) in runs {
                send(&mut self.quick, kind, &payload);
                assert!(read_result(&mut self.quick).1);
            }
        }

        /// The one-off 2 or the call 3 to `p` on `slow`.
        fn slow_run(&mut self, run_id: u32) {
            let (kind, payload) = if run_id == 2 {
                let run = run_payload(2, "export default 1", 10_000);
                (ipc::TsToRustMessageType::Run, run)
            } else {
                let call = prefix_run_payload(3, "p", self.hash);
                (ipc::TsToRustMessageType::PrefixRun, call)
            };
            send(&mut self.slow, kind, &payload);
        }

        /// Both of them, until their `Started` wait behind the large result.
        fn slow_pair(&mut self) {
            self.slow_run(2);
            self.slow_run(3);
            self.wait_for_started(&[2, 3]);
        }

        /// The runs on `slow` whose `Started` is not out.
        fn waiting_started(&self) -> Vec<u32> {
            let mut runs = on_outbox(&self.conns, 0, crate::outbox::Watch::waiting_started);
            runs.sort_unstable();
            runs
        }

        fn wait_for_started(&self, runs: &[u32]) {
            let start = std::time::Instant::now();
            while self.waiting_started() != runs {
                assert!(start.elapsed() < Duration::from_secs(60), "{runs:?}");
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        /// Until so many one-offs run and so many warm instances are busy.
        fn wait_for(&self, oneoffs: usize, warm: usize) {
            let start = std::time::Instant::now();
            loop {
                let stats = self.engine.stats();
                let now = (stats.oneoff_running, stats.warm_busy);
                if now == (oneoffs, warm) {
                    break;
                }
                assert!(start.elapsed() < Duration::from_secs(60), "{now:?}");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    #[test]
    fn a_host_that_stops_reading_delays_only_its_own_runs() {
        // Warm: the instance of `p` exists; else the slow call cold-starts it.
        for warm in [true, false] {
            let mut hosts = one_slow_host();
            if warm {
                hosts.quick_pair(100);
            }
            hosts.slow_pair();
            for pair in 0..20 {
                hosts.quick_pair(200 + 2 * pair);
            }
            // Nothing was read meanwhile: the slow host's own still wait.
            assert_eq!(hosts.waiting_started(), [2, 3], "warm={warm}");
            assert_eq!(
                hosts.engine.stats().warm_busy,
                1,
                "warm={warm}: the slow call waits on the shared instance"
            );
            // Its own runs start once it reads on, each announced first.
            let mut kinds = Vec::new();
            while kinds.len() < 4 {
                let frame = read_frame(&mut hosts.slow).expect("a frame");
                let run_id = peek_run_id(&frame.payload).unwrap();
                if run_id != 1 {
                    kinds.push((run_id, frame.message_type));
                }
            }
            for run_id in [2, 3] {
                let own: Vec<_> = kinds
                    .iter()
                    .filter(|k| k.0 == run_id)
                    .map(|k| k.1)
                    .collect();
                assert_eq!(
                    own,
                    [
                        ipc::RustToTsMessageType::Started,
                        ipc::RustToTsMessageType::Result
                    ],
                    "warm={warm}, run {run_id}"
                );
            }
        }
    }

    #[test]
    fn a_run_aborted_while_its_started_waits_never_says_started() {
        for hard in [false, true] {
            let mut hosts = one_slow_host_of(None);
            // Nothing goes out, however long this takes.
            let writer = on_outbox(&hosts.conns, 0, crate::outbox::Watch::hold);
            hosts.slow_pair();
            hosts.wait_for(1, 1);
            for run_id in [2u32, 3] {
                let mut payload = run_id.to_be_bytes().to_vec();
                payload.push(if hard {
                    types::TerminateMode::Hard as u8
                } else {
                    types::TerminateMode::Soft as u8
                });
                send(
                    &mut hosts.slow,
                    ipc::TsToRustMessageType::Terminate,
                    &payload,
                );
            }
            // Both have ended before anything is out.
            hosts.wait_for(0, 0);
            drop(writer);
            let mut results = [(); 2].map(|()| {
                let frame = read_frame(&mut hosts.slow).expect("a frame");
                let text = String::from_utf8_lossy(&frame.payload);
                assert_eq!(
                    frame.message_type,
                    ipc::RustToTsMessageType::Result,
                    "hard={hard}: {text}"
                );
                assert!(text.contains("ERR_ABORTED"), "{text}");
                peek_run_id(&frame.payload).unwrap()
            });
            results.sort_unstable();
            assert_eq!(results, [2, 3]);
        }
    }

    #[test]
    fn a_drain_waits_for_a_run_set_aside() {
        for (run_id, oneoffs, warm) in [(2, 1, 0), (3, 0, 1)] {
            let mut hosts = one_slow_host_of(None);
            let writer = on_outbox(&hosts.conns, 0, crate::outbox::Watch::hold);
            hosts.slow_run(run_id);
            hosts.wait_for_started(&[run_id]);
            hosts.wait_for(oneoffs, warm);
            assert_eq!(drain(&mut hosts.supervisor, 1), ipc::DrainStatus::Busy);
            assert_eq!(hosts.waiting_started(), [run_id]);
            // It finishes once its Started is out; then the drain is answered.
            drop(writer);
            let (done, ok, text) = read_result(&mut hosts.slow);
            assert_eq!((done, ok), (run_id, true), "{text}");
            drain_when_idle(&mut hosts.supervisor);
        }
    }

    #[test]
    fn a_oneoff_is_refused_with_err_capacity_cpu_once_too_many_wait_for_a_first_turn() {
        let (mut host, _done) = open_session_on_cores(1, 1);
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::Run,
            &run_payload_with_cpu(1, HOG, Some(500), 10_000),
        )
        .unwrap();
        assert_eq!(read_bridge_call(&mut host).0, 1, "the hog holds the core");
        for run_id in [2, 3] {
            ipc::write_ts_to_rust_frame(
                &mut host,
                ipc::TsToRustMessageType::Run,
                &run_payload(run_id, "export default 7", 10_000),
            )
            .unwrap();
        }
        // Run 2 waits for the core; run 3 is past the bound.
        let (run_id, ok, text) = read_result(&mut host);
        assert_eq!((run_id, ok), (3, false));
        assert!(text.contains("ERR_CAPACITY_CPU"), "{text}");

        let (run_id, ok, _) = read_result(&mut host);
        assert_eq!((run_id, ok), (1, false), "the hog ends at its CPU limit");
        assert_eq!(read_success_result(&mut host).0, 2);
        // Run 2 got its first turn, so its place is free again.
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::Run,
            &run_payload(4, "export default 7", 10_000),
        )
        .unwrap();
        assert_eq!(read_success_result(&mut host).0, 4);
    }

    #[test]
    fn hard_terminate_kills_a_cpu_bound_oneoff_mid_turn() {
        // A synchronous spin under a 60 s CPU cap can only be stopped early by
        // the HARD abort's mid-turn kill (`GuardCtl::abort_executing`) — a soft
        // (routed) Terminate would sit unread, and the wall here is
        // 10 s. The prompt ERR_ABORTED (not ERR_WALL_TIMEOUT, not a hang)
        // proves the route's token reaches the one-off's guard.
        iso4_core::testing::init_platform();
        let (mut host, _done) = open_session();
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::Run,
            &run_payload_with_cpu(1, "for (;;) {}", Some(60_000), 10_000),
        )
        .unwrap();
        // Give the worker time to boot its isolate and enter the spin.
        std::thread::sleep(Duration::from_millis(300));
        let mut terminate = 1u32.to_be_bytes().to_vec();
        terminate.push(1); // hard
        ipc::write_ts_to_rust_frame(&mut host, ipc::TsToRustMessageType::Terminate, &terminate)
            .unwrap();

        let started = std::time::Instant::now();
        let frame = next_frame(&mut host).expect("a Result frame");
        assert_eq!(frame.message_type, ipc::RustToTsMessageType::Result);
        let p = &frame.payload;
        assert_eq!(u32::from_be_bytes(p[0..4].try_into().unwrap()), 1);
        assert_eq!(p[8], 0, "the aborted run must fail");
        let text = String::from_utf8_lossy(p);
        assert!(
            text.contains("ERR_ABORTED"),
            "unexpected failure shape: {text}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the abort must land mid-turn, not at the wall"
        );
    }

    #[test]
    fn hard_terminate_mid_continuation_concludes_promptly() {
        // The kill lands inside a microtask-checkpoint continuation, where
        // V8's terminate flag alone is consumed silently: prompt
        // ERR_ABORTED, never a hang to the wall.
        iso4_core::testing::init_platform();
        let (mut host, _done) = open_session();
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::Run,
            &run_payload_with_cpu(
                1,
                "export default await tool().then(() => { for (;;) {} })",
                Some(60_000),
                10_000,
            ),
        )
        .unwrap();
        let (run_id, call_id) = read_bridge_call(&mut host);
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::BridgeResponse,
            &bridge_response(run_id, call_id, 1.0),
        )
        .unwrap();
        // Give the response turn time to enter the spinning continuation.
        std::thread::sleep(Duration::from_millis(300));
        let mut terminate = 1u32.to_be_bytes().to_vec();
        terminate.push(1); // hard
        ipc::write_ts_to_rust_frame(&mut host, ipc::TsToRustMessageType::Terminate, &terminate)
            .unwrap();

        let started = std::time::Instant::now();
        let frame = next_frame(&mut host).expect("a Result frame");
        assert_eq!(frame.message_type, ipc::RustToTsMessageType::Result);
        let p = &frame.payload;
        assert_eq!(u32::from_be_bytes(p[0..4].try_into().unwrap()), 1);
        assert_eq!(p[8], 0, "the aborted run must fail");
        let text = String::from_utf8_lossy(p);
        assert!(
            text.contains("ERR_ABORTED"),
            "unexpected failure shape: {text}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the hard abort must conclude promptly, not hang to the wall"
        );
    }

    #[test]
    fn soft_terminate_mid_turn_abandons_at_the_boundary() {
        // A soft Terminate arriving while the run's turn is executing is
        // NOT delivered mid-JS: it queues and lands once the turn yields.
        // The continuation here burns briefly and then suspends forever on
        // a fresh promise — the abort must land right after that turn, as
        // a clean abandon, not hang and not interrupt.
        iso4_core::testing::init_platform();
        let (mut host, _done) = open_session();
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::Run,
            &run_payload(
                1,
                "export default await tool().then(() => new Promise(() => {}))",
                10_000,
            ),
        )
        .unwrap();
        let (run_id, call_id) = read_bridge_call(&mut host);
        // Response first, soft Terminate right behind it: the demux routes
        // both in order, so the abort is queued while the response turn
        // runs and abandons the run at its boundary.
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::BridgeResponse,
            &bridge_response(run_id, call_id, 1.0),
        )
        .unwrap();
        let mut terminate = 1u32.to_be_bytes().to_vec();
        terminate.push(0); // soft
        ipc::write_ts_to_rust_frame(&mut host, ipc::TsToRustMessageType::Terminate, &terminate)
            .unwrap();

        let started = std::time::Instant::now();
        let frame = next_frame(&mut host).expect("a Result frame");
        assert_eq!(frame.message_type, ipc::RustToTsMessageType::Result);
        let p = &frame.payload;
        assert_eq!(u32::from_be_bytes(p[0..4].try_into().unwrap()), 1);
        assert_eq!(p[8], 0, "the aborted run must fail");
        let text = String::from_utf8_lossy(p);
        assert!(
            text.contains("ERR_ABORTED"),
            "unexpected failure shape: {text}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the soft abort must land at the turn boundary, not the wall"
        );
    }

    #[test]
    fn a_duplicate_run_id_is_refused_and_the_first_run_survives() {
        iso4_core::testing::init_platform();
        let (mut host, _done) = open_session();

        // Run 1 suspends on its bridge call…
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::Run,
            &run_payload(1, "export default await tool()", 10_000),
        )
        .unwrap();
        let (_, c1) = read_bridge_call(&mut host);

        // …then a second Run arrives with the SAME id. Silently replacing
        // the route would strand run 1 (its frames discarded as late), so
        // the duplicate is refused loudly instead.
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::Run,
            &run_payload(1, "export default 2", 10_000),
        )
        .unwrap();
        let refusal = next_frame(&mut host).expect("a refusal Result");
        assert_eq!(refusal.message_type, ipc::RustToTsMessageType::Result);
        assert_eq!(
            u32::from_be_bytes(refusal.payload[0..4].try_into().unwrap()),
            1
        );
        assert_eq!(refusal.payload[4], 0, "the duplicate must fail");
        let text = String::from_utf8_lossy(&refusal.payload);
        assert!(
            text.contains("already in flight"),
            "unexpected refusal shape: {text}"
        );
        assert!(
            text.contains("ERR_INTERNAL"),
            "unexpected refusal code: {text}"
        );
        assert!(
            text.contains(
                "run id 1 is already in flight on this connection; every \
                 concurrent run needs a distinct id"
            ),
            "the refusal text changed: {text}"
        );

        // Run 1 is unharmed: its response still routes and it completes.
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::BridgeResponse,
            &bridge_response(1, c1, 11.0),
        )
        .unwrap();
        let (run_id, exports) = read_success_result(&mut host);
        assert_eq!(run_id, 1);
        match exports {
            TestValue::Object(fields) => {
                let default = fields
                    .into_iter()
                    .find(|(k, _)| k == "default")
                    .map(|(_, v)| v);
                assert_eq!(default, Some(TestValue::Number(11.0)));
            }
            other => panic!("exports blob did not hold an object: {other:?}"),
        }
    }

    #[test]
    fn a_finished_runs_id_can_be_used_again() {
        iso4_core::testing::init_platform();
        let (mut host, _done) = open_session();
        for _ in 0..2 {
            ipc::write_ts_to_rust_frame(
                &mut host,
                ipc::TsToRustMessageType::Run,
                &run_payload(1, "export default 7", 10_000),
            )
            .unwrap();
            let (run_id, _exports) = read_success_result(&mut host);
            assert_eq!(run_id, 1);
        }
    }

    #[test]
    fn a_corrupt_frame_fails_the_connections_runs_loudly() {
        iso4_core::testing::init_platform();
        let (mut host, done) = open_session();

        // One run in flight, suspended on its bridge call…
        ipc::write_ts_to_rust_frame(
            &mut host,
            ipc::TsToRustMessageType::Run,
            &run_payload(1, "export default await tool()", 10_000),
        )
        .unwrap();
        let _ = read_bridge_call(&mut host);

        // …then framing dies: an unknown frame type. The demux must stop
        // reading (framing is untrustworthy) and every run on THIS
        // connection must fail loudly — never hang, never a wrong-run
        // delivery.
        use std::io::Write;
        host.write_all(&1u32.to_be_bytes()).unwrap();
        host.write_all(&[0xEE]).unwrap();
        host.flush().unwrap();

        let frame = next_frame(&mut host).expect("a failure Result frame");
        assert_eq!(frame.message_type, ipc::RustToTsMessageType::Result);
        let p = &frame.payload;
        assert_eq!(u32::from_be_bytes(p[0..4].try_into().unwrap()), 1);
        assert_eq!(p[4], 0, "the displaced run must fail");
        let text = String::from_utf8_lossy(p);
        assert!(
            text.contains("ERR_INTERNAL") && text.contains("connection closed"),
            "unexpected failure shape: {text}"
        );

        // The demux thread exits after teardown.
        done.recv_timeout(std::time::Duration::from_secs(10))
            .expect("the session thread ends after a corrupt frame");
    }

    #[test]
    fn a_malformed_descriptor_token_is_refused_without_a_reply() {
        // A wrong-size token is a malformed payload: the peer is not speaking
        // this protocol, so the connection closes with no Hello — same policy
        // as any other malformed Authenticate.
        let payload = ipc::encode_authenticate_payload(&ipc::AuthenticatePayload {
            version: ipc::VERSION.to_string(),
            role: ipc::PeerRole::Node,
            incarnation: None,
            probe: host_probe(),
            descriptor_token: vec![0xab; 8],
        });
        assert!(
            handshake(payload).is_none(),
            "a malformed token must not be answered"
        );
    }

    #[test]
    fn the_log_says_why_no_frame_can_be_read() {
        let max = ipc::DEFAULT_MAX_FRAME_LENGTH;
        let read = |bytes: &[u8], room| {
            let error = ipc::read_ts_to_rust_frame_with_limit(&mut &*bytes, room).unwrap_err();
            read_failure(&error, room)
        };
        assert_eq!(read(&[], max), "connection closed without close frame");
        let long = (max + 1).to_be_bytes();
        assert_eq!(
            read(&long, max),
            "connection error: frame length 67108865 exceeds max frame length 67108864"
        );
        assert_eq!(
            read(&long, 7),
            "connection error: frame length 67108865 exceeds max frame length 7 \
             (messages begun in pieces leave room for 7 of 67108864 bytes)"
        );
        let cut = read(&[0, 0, 0, 2, 1], 7);
        assert!(cut.starts_with("connection error: "), "{cut}");
        assert!(!cut.contains("room"), "{cut}");
    }

    // ── Drain, Revoke, the supervisor's dispose answer ─────────────────────

    fn drain(host: &mut UnixStream, request_id: u32) -> ipc::DrainStatus {
        let answer = ask(
            host,
            ipc::TsToRustMessageType::Drain,
            request_id.to_be_bytes().to_vec(),
        );
        assert_eq!(answer.message_type, ipc::RustToTsMessageType::DrainResult);
        let (id, status) = ipc::parse_drain_result_payload(&answer.payload).unwrap();
        assert_eq!(id, request_id);
        status
    }

    fn send(host: &mut UnixStream, kind: ipc::TsToRustMessageType, payload: &[u8]) {
        ipc::write_ts_to_rust_frame(host, kind, payload).unwrap();
    }

    #[test]
    fn a_node_peer_is_refused_a_drain_and_keeps_running() {
        let (mut host, _done) = open_session();
        assert_eq!(drain(&mut host, 3), ipc::DrainStatus::Refused);
        send(
            &mut host,
            ipc::TsToRustMessageType::Run,
            &run_payload(1, "export default 7", 10_000),
        );
        assert_eq!(read_success_result(&mut host).0, 1);
    }

    /// Drain until the last run's slot is released.
    fn drain_when_idle(host: &mut UnixStream) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match drain(host, 9) {
                ipc::DrainStatus::Drained => return,
                ipc::DrainStatus::Busy => {}
                ipc::DrainStatus::Refused => panic!("a supervisor may drain"),
            }
            assert!(Instant::now() < deadline, "the runs never ended");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The next frame refuses `run_id` because the child is drained.
    fn read_draining_refusal(host: &mut UnixStream, run_id: u32) {
        let frame = ipc::read_rust_to_ts_frame(host).expect("a Result frame");
        assert_draining_refusal(&frame, run_id);
    }

    fn assert_draining_refusal(frame: &ipc::RustToTsFrame, run_id: u32) {
        assert_eq!(frame.message_type, ipc::RustToTsMessageType::Result);
        let text = String::from_utf8_lossy(&frame.payload);
        assert_eq!(frame.payload[..4], run_id.to_be_bytes(), "{text}");
        // Past the slotAllowance: failed, no success, a failure and its code.
        let mut failure = vec![0, 0, 1];
        pstr(&mut failure, "ERR_CAPACITY_CPU");
        assert!(frame.payload[8..].starts_with(&failure), "{text}");
        assert!(text.contains("this child is draining"), "{text}");
    }

    /// Wait for a session's thread to end, and pass its panic on.
    fn join_soon(session: std::thread::JoinHandle<()>) {
        let deadline = Instant::now() + FRAME_DEADLINE;
        while !session.is_finished() {
            assert!(Instant::now() < deadline, "the session never ends");
            std::thread::sleep(Duration::from_millis(1));
        }
        session.join().expect("the session ends without a panic");
    }

    /// A one-off that waits for the host's answer and returns it.
    const TOOL: &str = "export default await tool()";

    /// Answer the bridge call `call_id` of `run_id`, and read the run's success.
    fn answer_and_finish(host: &mut UnixStream, run_id: u32, call_id: u32) -> TestValue {
        send(
            host,
            ipc::TsToRustMessageType::BridgeResponse,
            &bridge_response(run_id, call_id, 11.0),
        );
        let (finished, exports) = read_success_result(host);
        assert_eq!(finished, run_id);
        exports
    }

    fn default_of(exports: TestValue) -> TestValue {
        match exports {
            TestValue::Object(fields) => fields.into_iter().next().expect("an export").1,
            other => panic!("exports blob did not hold an object: {other:?}"),
        }
    }

    /// A list of globals with only the bridge global "tool".
    fn only_tool() -> Vec<u8> {
        let mut globals = 1u32.to_be_bytes().to_vec();
        globals.push(0); // kind = bridge
        pstr(&mut globals, "tool");
        globals.push(1); // enumerable
        globals
    }

    /// [`prefix_run_payload`] that binds "tool", as each call must.
    fn prefix_run_with_tool(run_id: u32, id: &str, hash: [u8; 16]) -> Vec<u8> {
        let mut payload = prefix_run_payload(run_id, id, hash);
        let globals = 4 + 4 + id.len() + hash.len() + 8;
        payload.splice(globals..globals + 4, only_tool());
        payload
    }

    /// [`precompile_payload`] of a prefix that declares the bridge global "tool".
    fn precompile_with_tool(request_id: u32, id: &str, code: &str) -> Vec<u8> {
        let mut shape = only_tool();
        shape.extend_from_slice(&0u32.to_be_bytes()); // imports count
        let mut code_fields = Vec::new();
        pstr(&mut code_fields, code);
        code_fields.push(0); // no filename
        let mut payload = precompile_payload(request_id, id, code);
        payload.truncate(payload.len() - 8);
        payload.extend_from_slice(&shape);
        payload[4..20].copy_from_slice(&ipc::prefix_hash(&code_fields, &shape));
        payload
    }

    /// Stop the writer of the `nth` connection of `conns`.
    fn hold_writer(conns: &Connections, nth: usize) -> crate::outbox::WriterHeld {
        on_outbox(conns, nth, crate::outbox::Watch::hold)
    }

    fn on_outbox<T>(
        conns: &Connections,
        nth: usize,
        then: impl Fn(&crate::outbox::Watch) -> T,
    ) -> T {
        let deadline = Instant::now() + FRAME_DEADLINE;
        loop {
            if let Some(outbox) = conns.outboxes.lock().unwrap().get(nth) {
                return then(outbox);
            }
            assert!(Instant::now() < deadline, "connection {nth} never opened");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn terminate_hard(host: &mut UnixStream, run_id: u32) {
        let mut payload = run_id.to_be_bytes().to_vec();
        payload.push(types::TerminateMode::Hard as u8);
        send(host, ipc::TsToRustMessageType::Terminate, &payload);
    }

    #[test]
    fn a_busy_drain_changes_nothing_and_a_drained_child_refuses_fresh_runs() {
        let (mut host, _done) = open_session_as(ipc::PeerRole::Supervisor, None);
        let run = |host: &mut UnixStream, run_id, code| {
            let payload = run_payload(run_id, code, 60_000);
            send(host, ipc::TsToRustMessageType::Run, &payload);
        };
        run(&mut host, 1, TOOL);
        let (run_id, call_id) = read_bridge_call(&mut host);
        assert_eq!(run_id, 1, "run 1 is in flight");
        assert_eq!(drain(&mut host, 1), ipc::DrainStatus::Busy);

        // The run in flight goes on, and fresh ones are still taken.
        run(&mut host, 2, "export default 7");
        let (run_id, exports) = read_success_result(&mut host);
        assert_eq!((run_id, default_of(exports)), (2, TestValue::Number(7.0)));
        let exports = answer_and_finish(&mut host, 1, call_id);
        assert_eq!(default_of(exports), TestValue::Number(11.0));

        drain_when_idle(&mut host);
        assert_eq!(drain(&mut host, 3), ipc::DrainStatus::Drained, "idempotent");
        run(&mut host, 3, "export default 7");
        read_draining_refusal(&mut host, 3);
        send(
            &mut host,
            ipc::TsToRustMessageType::PrefixRun,
            &prefix_run_payload(4, "unknown", [0; 16]),
        );
        read_draining_refusal(&mut host, 4);
    }

    #[test]
    fn a_drained_child_takes_no_new_connection() {
        let conns = Arc::new(Connections::default());
        let (mut sup, status, _) = supervisor_on(&conns, None);
        assert_eq!(status, ipc::HelloStatus::Ok as u8);
        next_frame(&mut sup).expect("the first StatsPush");
        assert_eq!(drain(&mut sup, 1), ipc::DrainStatus::Drained);

        for role in [ipc::PeerRole::Node, ipc::PeerRole::Supervisor] {
            let (mut late, runtime) = greeted_pair(&authenticate_as(role, host_probe()));
            let done = serve(runtime, None, Arc::clone(&conns));
            done.recv_timeout(Duration::from_secs(5))
                .expect("the session ends");
            let read = late.read(&mut [0; 1]);
            assert_eq!(read.expect("closed"), 0, "closed without a Hello");
        }
    }

    #[test]
    fn a_drain_holds_for_every_connection_of_the_child() {
        let conns = Arc::new(Connections::default());
        let (mut node, runtime) = greeted_pair(&authenticate_as(ipc::PeerRole::Node, host_probe()));
        serve(runtime, None, Arc::clone(&conns));
        next_frame(&mut node).expect("a Hello frame");
        let (mut sup, status, _) = supervisor_on(&conns, None);
        assert_eq!(status, ipc::HelloStatus::Ok as u8);
        next_frame(&mut sup).expect("the first StatsPush");

        assert_eq!(drain(&mut sup, 1), ipc::DrainStatus::Drained);
        assert!(conns.is_drained());
        send(
            &mut node,
            ipc::TsToRustMessageType::Run,
            &run_payload(1, "export default 7", 10_000),
        );
        read_draining_refusal(&mut node, 1);
    }

    #[test]
    fn a_session_writes_what_is_queued_before_its_connection_counts_as_ended() {
        const RUNS: u32 = 3;
        let conns = Arc::new(Connections::default());
        let (mut node, runtime) = greeted_pair(&authenticate_as(ipc::PeerRole::Node, host_probe()));
        let ended = serve(runtime, None, Arc::clone(&conns));
        let hello = ipc::read_rust_to_ts_frame(&mut node).expect("a Hello frame");
        assert_eq!(hello.message_type, ipc::RustToTsMessageType::Hello);
        let writer = hold_writer(&conns, 0);
        *conns.drained.write().unwrap() = true;
        for run_id in 0..RUNS {
            let payload = run_payload(run_id, "export default 7", 10_000);
            send(&mut node, ipc::TsToRustMessageType::Run, &payload);
        }
        node.shutdown(std::net::Shutdown::Write).unwrap();

        writer.until_awaited(u64::from(RUNS));
        assert_eq!(writer.counts(), (u64::from(RUNS), 0));
        assert_eq!(conns.table.lock().unwrap().open.len(), 1);
        drop(writer);
        for run_id in 0..RUNS {
            read_draining_refusal(&mut node, run_id);
        }
        ended
            .recv_timeout(FRAME_DEADLINE)
            .expect("the session ends");
        assert!(conns.table.lock().unwrap().open.is_empty());
    }

    #[test]
    fn a_run_on_another_connection_keeps_the_child_busy() {
        let engine = Arc::new(iso4_core::testing::engine(0, 0));
        let conns = Arc::new(Connections::default());
        let open = |role| {
            let (mut host, runtime) = greeted_pair(&authenticate_as(role, host_probe()));
            let (engine, conns) = (Arc::clone(&engine), Arc::clone(&conns));
            let session = std::thread::spawn(move || {
                handle_client(runtime, engine, facts(None), conns, ONE_PUSH)
            });
            next_frame(&mut host).expect("a Hello frame");
            (host, session)
        };
        let (mut node, node_session) = open(ipc::PeerRole::Node);
        let (mut sup, sup_session) = open(ipc::PeerRole::Supervisor);
        next_frame(&mut sup).expect("the first StatsPush");
        send(
            &mut node,
            ipc::TsToRustMessageType::Run,
            &run_payload(1, TOOL, 60_000),
        );
        let (run_id, call_id) = read_bridge_call(&mut node);
        assert_eq!(run_id, 1);
        assert_eq!(drain(&mut sup, 1), ipc::DrainStatus::Busy);
        let exports = answer_and_finish(&mut node, 1, call_id);
        assert_eq!(default_of(exports), TestValue::Number(11.0));
        drain_when_idle(&mut sup);
        drop((node, sup));
        for session in [node_session, sup_session] {
            join_soon(session);
        }
    }

    #[test]
    fn no_drain_is_decided_until_a_starting_run_is_counted() {
        let engine = iso4_core::testing::engine(0, 0);
        let conns = Connections::default();
        let (link, _results) = iso4_core::testing::channel_link();
        let caller = Caller {
            link,
            observer: Arc::new(NoopObserver),
            call_ids: Arc::new(AtomicU32::new(0)),
            brand_key: String::new(),
        };
        let payload = run_payload(1, "export default 7", 10_000);
        let (_, req) = ipc::parse_run_payload(&payload).unwrap();
        let engine = Arc::new(engine);
        let mut started = false;
        let runs = ConnRuns::default();
        start_run(&engine, &conns, &runs, &caller, 1, |register| {
            assert!(conns.drained.try_write().is_err(), "a drain has to wait");
            engine.run(req, &caller, &mut |handle| {
                assert!(engine.running() > 0, "counted before it is registered");
                assert!(conns.drained.try_write().is_err(), "a drain has to wait");
                register(handle);
                assert!(conns.drained.try_write().is_ok(), "a drain may go on");
                started = true;
            })
        });
        assert!(started);
        assert!(conns.drained.try_write().is_ok());
    }

    /// Counts the refusals; each fails the test while a drain would wait.
    struct FreeWhileRefusing(Arc<Connections>, AtomicU32);

    impl HostLink for FreeWhileRefusing {
        fn send(&self, _to: Addr, _msg: Outbound) -> Result<(), LinkError> {
            assert!(self.0.drained.try_write().is_ok(), "a drain would wait");
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }
    }

    #[test]
    fn a_refusal_is_sent_after_the_drain_lock_is_free() {
        let engine = iso4_core::testing::engine(0, 0);
        let conns = Arc::new(Connections::default());
        let link = Arc::new(FreeWhileRefusing(Arc::clone(&conns), AtomicU32::new(0)));
        let caller = Caller {
            link: link.clone(),
            observer: Arc::new(NoopObserver),
            call_ids: Arc::new(AtomicU32::new(0)),
            brand_key: String::new(),
        };
        let runs = ConnRuns::default();
        start_run(&engine, &conns, &runs, &caller, 1, |_| {
            Err(Refusal::CapacityCpu("full".into()))
        });
        assert_eq!(link.1.load(std::sync::atomic::Ordering::Relaxed), 1);
        *conns.drained.write().unwrap() = true;
        start_run(&engine, &conns, &runs, &caller, 2, |_| {
            panic!("a drained child starts nothing")
        });
        assert_eq!(link.1.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    #[test]
    fn background_work_after_the_result_keeps_the_child_busy() {
        let (mut host, _done) = open_session_as(ipc::PeerRole::Supervisor, None);
        let code = "export const f = () => { waitUntil(new Promise((r) => setTimeout(r, 25_000))); return 1 }";
        let pre = precompile_payload(1, "p", code);
        let hash = hash_of(&pre);
        ask(&mut host, ipc::TsToRustMessageType::Precompile, pre);
        send(
            &mut host,
            ipc::TsToRustMessageType::PrefixRun,
            &prefix_run_payload(1, "p", hash),
        );
        let (run_id, returned) = read_success_result(&mut host);
        assert_eq!((run_id, returned), (1, TestValue::Number(1.0)));
        assert_eq!(drain(&mut host, 1), ipc::DrainStatus::Busy);
        terminate_hard(&mut host, 1);
        let complete = next_frame(&mut host).expect("the run's end");
        assert_eq!(complete.message_type, ipc::RustToTsMessageType::RunComplete);
        assert_eq!(complete.payload[..4], 1u32.to_be_bytes());
        // A warm call is counted out before its completion, so no second try.
        assert_eq!(drain(&mut host, 2), ipc::DrainStatus::Drained);
    }

    #[test]
    fn a_replaced_supervisor_neither_drains_nor_revokes() {
        let engine = iso4_core::testing::engine(0, 0);
        let conns = Arc::new(Connections::default());
        let admit = |n| {
            conns
                .admit(ipc::PeerRole::Supervisor, Some(n), None)
                .unwrap_or_else(|_| panic!("incarnation {n} is admitted"))
        };
        let old = admit(1);
        let code = "export const f = () => 1";
        let pre = ipc::parse_precompile_payload(&precompile_payload(1, "p", code)).unwrap();
        let hash = pre.hash;
        engine
            .prepare(
                pre.id,
                pre.code,
                pre.filename,
                pre.heap,
                pre.globals,
                pre.imports,
                pre.hash,
            )
            .expect("stored");
        let new = admit(2);

        conns.revoke(old.id, &engine, "p", &hash);
        assert_eq!(engine.list_prefixes().len(), 1);
        assert!(conns.drain(old.id, &engine).is_none());
        assert!(!conns.is_drained());
        conns.revoke(new.id, &engine, "p", &hash);
        assert!(engine.list_prefixes().is_empty());
        assert_eq!(
            conns.drain(new.id, &engine),
            Some(ipc::DrainStatus::Drained)
        );
    }

    #[test]
    fn the_exit_waits_for_every_drained_answer_and_the_last_node_connection() {
        let engine = iso4_core::testing::engine(0, 0);
        for node_ends_last in [false, true] {
            let conns = Arc::new(Connections::default());
            let admit = |role| {
                conns
                    .admit(role, None, None)
                    .unwrap_or_else(|_| panic!("admitted"))
            };
            let (a, b) = (
                admit(ipc::PeerRole::Supervisor),
                admit(ipc::PeerRole::Supervisor),
            );
            let node = admit(ipc::PeerRole::Node);
            let due = || conns.table.lock().unwrap().exit_due();
            for id in [a.id, b.id] {
                assert_eq!(conns.drain(id, &engine), Some(ipc::DrainStatus::Drained));
            }
            conns.drain_answered();
            if node_ends_last {
                conns.drain_answered();
                assert!(!due(), "the Node connection is open");
                drop(node);
            } else {
                drop(node);
                assert!(!due(), "the other answer is not out");
                conns.drain_answered();
            }
            assert!(due());
        }
    }

    #[test]
    fn a_drained_answer_not_written_yet_holds_the_exit() {
        const BEFORE: u32 = 3;
        let conns = Arc::new(Connections::default());
        let (mut sup, status, ended) = supervisor_on(&conns, None);
        assert_eq!(status, ipc::HelloStatus::Ok as u8);
        next_push(&mut sup);
        let writer = hold_writer(&conns, 0);
        let (sent, _) = writer.counts();
        for _ in 0..BEFORE {
            send(&mut sup, ipc::TsToRustMessageType::Stats, &[]);
        }
        send(
            &mut sup,
            ipc::TsToRustMessageType::Drain,
            &7u32.to_be_bytes(),
        );

        writer.until_awaited(sent + u64::from(BEFORE) + 1);
        assert_eq!(writer.counts(), (sent + u64::from(BEFORE) + 1, sent));
        assert!(conns.is_drained());
        {
            let table = conns.table.lock().unwrap();
            assert_eq!((table.exit_armed, table.drain_answers), (false, 1));
        }

        drop(writer);
        for _ in 0..BEFORE {
            let stats = ipc::read_rust_to_ts_frame(&mut sup).expect("a StatsResult");
            assert_eq!(stats.message_type, ipc::RustToTsMessageType::StatsResult);
        }
        let answer = ipc::read_rust_to_ts_frame(&mut sup).expect("the answer");
        assert_eq!(answer.message_type, ipc::RustToTsMessageType::DrainResult);
        assert_eq!(
            ipc::parse_drain_result_payload(&answer.payload).unwrap(),
            (7, ipc::DrainStatus::Drained)
        );
        // The session arms the exit before it reads the end of its connection.
        drop(sup);
        ended
            .recv_timeout(FRAME_DEADLINE)
            .expect("the session ends");
        let table = conns.table.lock().unwrap();
        assert_eq!((table.exit_armed, table.drain_answers), (true, 0));
    }

    fn until_exit_due(conns: &Connections) {
        let deadline = Instant::now() + FRAME_DEADLINE;
        while !conns.table.lock().unwrap().exit_due() {
            assert!(Instant::now() < deadline, "the exit is still held");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_result_not_queued_yet_at_its_connections_end_holds_the_exit_until_it_is_out() {
        for prefix in [false, true] {
            let conns = Arc::new(Connections::default());
            let engine = Arc::new(iso4_core::testing::engine(0, 0));
            let open = |role| {
                let (mut host, runtime) = greeted_pair(&authenticate_as(role, host_probe()));
                let (engine, conns) = (Arc::clone(&engine), Arc::clone(&conns));
                let session = std::thread::spawn(move || {
                    handle_client(runtime, engine, facts(None), conns, ONE_PUSH);
                });
                read_frame(&mut host).expect("a Hello frame");
                (host, session)
            };
            let (mut node, session) = open(ipc::PeerRole::Node);
            let results = on_outbox(&conns, 0, crate::outbox::Watch::hold_results);
            let (mut sup, sup_session) = open(ipc::PeerRole::Supervisor);
            next_push(&mut sup);
            if prefix {
                let pre = precompile_payload(1, "p", "export const f = () => 1");
                let run = prefix_run_payload(1, "p", hash_of(&pre));
                ask(&mut node, ipc::TsToRustMessageType::Precompile, pre);
                send(&mut node, ipc::TsToRustMessageType::PrefixRun, &run);
            } else {
                let run = run_payload(1, "export default 1", 60_000);
                send(&mut node, ipc::TsToRustMessageType::Run, &run);
            }
            results.until_one_waits();

            let writer = hold_writer(&conns, 0);
            let (sent, _) = writer.counts();
            send(&mut node, ipc::TsToRustMessageType::Stats, &[]);
            node.shutdown(std::net::Shutdown::Write).unwrap();
            results.until_missed();
            assert_eq!(writer.counts(), (sent + 1, sent), "the StatsResult only");
            assert_eq!(drain(&mut sup, 7), ipc::DrainStatus::Drained);
            assert!(!conns.table.lock().unwrap().exit_due());

            drop(results);
            writer.until_awaited(sent + 2);
            writer.write_one();
            assert!(!session.is_finished(), "the Result is not out");
            assert!(!conns.table.lock().unwrap().exit_due());

            drop(writer);
            let stats = next_frame(&mut node).expect("a StatsResult");
            assert_eq!(stats.message_type, ipc::RustToTsMessageType::StatsResult);
            let (run_id, ok, text) = read_result(&mut node);
            assert_eq!((run_id, ok), (1, true), "{text}");
            join_soon(session);
            until_exit_due(&conns);
            drop(sup);
            join_soon(sup_session);
        }
    }

    #[test]
    fn a_run_that_never_answers_does_not_hold_the_exit_for_ever() {
        let conns = Arc::new(Connections::default());
        let (mut node, runtime) = greeted_pair(&authenticate_as(ipc::PeerRole::Node, host_probe()));
        let ended = serve(runtime, None, Arc::clone(&conns));
        read_frame(&mut node).expect("a Hello frame");
        let run = on_outbox(&conns, 0, crate::outbox::Watch::stuck_run);
        let (mut sup, _, _) = supervisor_on(&conns, None);
        next_push(&mut sup);
        node.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(drain(&mut sup, 7), ipc::DrainStatus::Drained);
        assert_eq!(
            run.end_reason(),
            "timed out waiting for a run's end after the drain"
        );
        ended
            .recv_timeout(FRAME_DEADLINE)
            .expect("the session ends");
        until_exit_due(&conns);
        let end = std::io::Read::read(&mut node, &mut [0]).expect("no error");
        assert_eq!(end, 0, "closed, not left half open");
    }

    #[test]
    fn a_revoke_drops_the_prefix_and_its_instance_only_with_its_hash() {
        let engine = Arc::new(iso4_core::testing::engine(0, 0));
        let mut host = pushing_supervisor(Arc::clone(&engine), ONE_PUSH);
        next_push(&mut host);
        let pre = precompile_payload(1, "p", "export const f = () => 1");
        let hash = hash_of(&pre);
        ask(&mut host, ipc::TsToRustMessageType::Precompile, pre);
        send(
            &mut host,
            ipc::TsToRustMessageType::PrefixRun,
            &prefix_run_payload(1, "p", hash),
        );
        assert_eq!(read_success_result(&mut host).0, 1);

        let mut revoke = |hash: &[u8; 16]| {
            send(
                &mut host,
                ipc::TsToRustMessageType::Revoke,
                &ipc::encode_revoke_payload("p", hash),
            );
            // Frames are handled in order, so the list shows the revoke done.
            (list_prefixes(&mut host, 2).len(), engine.stats().warm_idle)
        };
        for at in 0..hash.len() {
            let mut other = hash;
            other[at] ^= 1;
            assert_eq!(revoke(&other), (1, 1), "byte {at} differs");
        }
        assert_eq!(revoke(&hash), (0, 0));

        send(
            &mut host,
            ipc::TsToRustMessageType::PrefixRun,
            &prefix_run_payload(2, "p", hash),
        );
        let (run_id, ok, text) = read_result(&mut host);
        assert_eq!((run_id, ok), (2, false));
        assert!(text.contains("ERR_PREFIX_UNKNOWN"), "{text}");
    }

    #[test]
    fn a_node_peers_revoke_is_ignored() {
        let (mut host, _done) = open_session();
        let pre = precompile_payload(1, "p", "export const f = () => 1");
        let hash = hash_of(&pre);
        ask(&mut host, ipc::TsToRustMessageType::Precompile, pre);
        send(
            &mut host,
            ipc::TsToRustMessageType::Revoke,
            &ipc::encode_revoke_payload("p", &hash),
        );
        send(
            &mut host,
            ipc::TsToRustMessageType::PrefixRun,
            &prefix_run_payload(1, "p", hash),
        );
        assert_eq!(read_success_result(&mut host).0, 1);
    }

    #[test]
    fn a_supervisors_dispose_reports_the_runs_still_finishing() {
        // One core loop: the second call is taken up only once the first one waits.
        let engine = iso4_core::testing::engine_on_cores(0, 0, 1, 16);
        let mut host = pushing_supervisor(Arc::new(engine), ONE_PUSH);
        next_push(&mut host);
        let code =
            "let n = 0; export const f = async () => { const i = ++n; await tool(); return i }";
        let pre = precompile_with_tool(1, "p", code);
        let hash = hash_of(&pre);
        let stored = ask(&mut host, ipc::TsToRustMessageType::Precompile, pre);
        assert_eq!(stored.payload, [0, 0, 0, 1, 1, 0]);
        let call = |host: &mut UnixStream, run_id| {
            let payload = prefix_run_with_tool(run_id, "p", hash);
            send(host, ipc::TsToRustMessageType::PrefixRun, &payload);
        };
        let dispose = |host: &mut UnixStream, request_id| {
            let answer = ask(
                host,
                ipc::TsToRustMessageType::DisposePrefix,
                dispose_payload(request_id, "p"),
            );
            let kind = ipc::RustToTsMessageType::DisposePrefixResult;
            assert_eq!(answer.message_type, kind);
            ipc::parse_supervisor_dispose_result(&answer.payload).unwrap()
        };
        // So it joins the instance the first one waits on.
        let mut calls = Vec::new();
        for run_id in [1, 2] {
            call(&mut host, run_id);
            let (from, call_id) = read_bridge_call(&mut host);
            assert_eq!(from, run_id);
            calls.push(call_id);
        }
        assert_eq!(dispose(&mut host, 5), (5, Some((1, 2))));
        call(&mut host, 3);
        let (run_id, ok, text) = read_result(&mut host);
        assert_eq!((run_id, ok), (3, false), "disposed though busy");
        assert!(text.contains("ERR_PREFIX_UNKNOWN"), "{text}");

        // Both calls go on, and both counted on the same instance.
        let first = answer_and_finish(&mut host, 1, calls[0]);
        assert_eq!(first, TestValue::Number(1.0));
        assert_eq!(dispose(&mut host, 6), (6, Some((1, 1))));
        let second = answer_and_finish(&mut host, 2, calls[1]);
        assert_eq!(second, TestValue::Number(2.0));
        assert_eq!(dispose(&mut host, 7), (7, None));
    }

    // ── StatsPush ───────────────────────────────────────────────────────────

    /// A supervisor session on `engine` pushing every `tick`; returns the host end.
    fn pushing_supervisor(engine: Arc<Engine>, tick: Duration) -> UnixStream {
        ticking_session(ipc::PeerRole::Supervisor, engine, tick)
    }

    /// A session for a peer of `role` with that `tick`, after its Hello.
    fn ticking_session(role: ipc::PeerRole, engine: Arc<Engine>, tick: Duration) -> UnixStream {
        let (mut host, runtime) = greeted_pair(&authenticate_as(role, host_probe()));
        std::thread::spawn(move || {
            handle_client(runtime, engine, facts(None), Arc::default(), tick)
        });
        host.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let hello = next_frame(&mut host).expect("a Hello frame");
        assert_eq!(hello.message_type, ipc::RustToTsMessageType::Hello);
        host
    }

    fn next_push(host: &mut UnixStream) -> ipc::StatsPush {
        let frame = next_frame(host).expect("a StatsPush within the timeout");
        assert_eq!(frame.message_type, ipc::RustToTsMessageType::StatsPush);
        ipc::parse_stats_push_payload(&frame.payload).expect("a valid StatsPush")
    }

    #[test]
    fn a_supervisor_gets_a_push_after_hello_then_every_tick() {
        let engine = Arc::new(iso4_core::testing::engine(0, 0));
        let tick = Duration::from_millis(200);
        // Taken before the first push, so a slow reader never shortens the time.
        let start = Instant::now();
        let mut host = pushing_supervisor(engine, tick);
        for _ in 0..4 {
            let push = next_push(&mut host);
            assert!(push.rss_bytes > 1024 * 1024, "{push:?}");
            let idle = ipc::StatsPush {
                rss_bytes: push.rss_bytes,
                status: "ok".to_string(),
                ..Default::default()
            };
            assert_eq!(push, idle, "nothing runs and nothing is held");
        }
        assert!(start.elapsed() >= 3 * tick, "the pushes came as a burst");
    }

    #[test]
    fn a_push_says_that_the_child_is_draining() {
        let engine = Arc::new(iso4_core::testing::engine(0, 0));
        let mut host = pushing_supervisor(engine, Duration::from_millis(20));
        assert_eq!(next_push(&mut host).status, "ok");
        send(
            &mut host,
            ipc::TsToRustMessageType::Drain,
            &1u32.to_be_bytes(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut answered, mut draining) = (false, false);
        while !(answered && draining) {
            assert!(Instant::now() < deadline, "{answered} {draining}");
            let frame = next_frame(&mut host).expect("a frame");
            if frame.message_type == ipc::RustToTsMessageType::DrainResult {
                assert!(!answered, "one answer");
                let answer = ipc::parse_drain_result_payload(&frame.payload).unwrap();
                assert_eq!(answer, (1, ipc::DrainStatus::Drained));
                answered = true;
                continue;
            }
            assert_eq!(frame.message_type, ipc::RustToTsMessageType::StatsPush);
            let push = ipc::parse_stats_push_payload(&frame.payload).unwrap();
            assert!(["ok", "draining"].contains(&&*push.status), "{push:?}");
            draining |= push.status == "draining";
        }
    }

    #[test]
    fn a_push_reports_an_idle_warm_instance() {
        let engine = Arc::new(iso4_core::testing::engine(0, 0));
        let mut host = pushing_supervisor(Arc::clone(&engine), Duration::from_millis(20));
        let pre = precompile_payload(1, "p", "export const f = () => 1");
        let hash = hash_of(&pre);
        send(&mut host, ipc::TsToRustMessageType::Precompile, &pre);
        let run = prefix_run_payload(1, "p", hash);
        send(&mut host, ipc::TsToRustMessageType::PrefixRun, &run);
        let deadline = Instant::now() + Duration::from_secs(5);
        let push = loop {
            assert!(Instant::now() < deadline, "no push shows the idle instance");
            let frame = next_frame(&mut host).expect("a frame");
            if frame.message_type != ipc::RustToTsMessageType::StatsPush {
                continue;
            }
            let push = ipc::parse_stats_push_payload(&frame.payload).unwrap();
            if push.idle_bytes > 0 && push.turns.is_empty() {
                break push;
            }
        };
        assert_eq!((push.instances, push.running), (1, 0));
        let stats = engine.stats();
        assert_eq!(push.idle_bytes, stats.idle_memory_bytes);
        let heap = engine.list_prefixes()[0].heap;
        assert_eq!(
            push.max_cap_bytes,
            u64::from(heap.hard_memory_mb) * 1024 * 1024
        );
    }

    #[test]
    fn a_push_names_memory_pressure() {
        // A budget of one byte: over it from the first run on.
        let engine = Arc::new(iso4_core::testing::engine(1, 0));
        let mut host = pushing_supervisor(engine, Duration::from_millis(20));
        assert_eq!(next_push(&mut host).status, "ok");
        let run = run_payload(1, "export default 7", 10_000);
        send(&mut host, ipc::TsToRustMessageType::Run, &run);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "no push names the pressure");
            let frame = ipc::read_rust_to_ts_frame(&mut host).expect("a frame");
            if frame.message_type == ipc::RustToTsMessageType::StatsPush {
                let push = ipc::parse_stats_push_payload(&frame.payload).unwrap();
                if push.status == "under memory pressure" {
                    break;
                }
            }
        }
    }

    #[test]
    fn a_node_peer_gets_no_push() {
        let engine = Arc::new(iso4_core::testing::engine(0, 0));
        let tick = Duration::from_millis(20);
        let mut host = ticking_session(ipc::PeerRole::Node, engine, tick);
        host.set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let err = ipc::read_rust_to_ts_frame(&mut host).unwrap_err();
        assert!(matches!(
            err.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ));
    }

    #[test]
    fn pushes_keep_coming_and_carry_the_turns_while_every_loop_thread_is_busy() {
        let engine = Arc::new(iso4_core::testing::engine_on_cores(0, 0, 1, 4));
        let mut hog = None;
        let (link, _results) = iso4_core::testing::channel_link();
        let caller = Caller {
            link,
            observer: Arc::new(NoopObserver),
            call_ids: Arc::new(AtomicU32::new(0)),
            brand_key: String::new(),
        };
        engine
            .run(
                types::RunRequest {
                    run_id: 1,
                    code: "for (;;) {}".to_string(),
                    filename: None,
                    heap: types::HeapLimits {
                        hard_memory_mb: 96,
                        ..Default::default()
                    },
                    limits: types::RunLimits {
                        cpu_time_ms: 30_000,
                        wall_time_ms: 30_000,
                        ..Default::default()
                    },
                    globals: Vec::new(),
                    imports: Vec::new(),
                    call: None,
                },
                &caller,
                &mut |h| hog = Some(h),
            )
            .expect("the hog is admitted");
        let mut host = pushing_supervisor(Arc::clone(&engine), Duration::from_millis(20));
        let deadline = Instant::now() + Duration::from_secs(5);
        let push = loop {
            let push = next_push(&mut host);
            // A turn takes the hang floor until its deadline is armed.
            if push.turns.first().is_some_and(|t| t.wall_cap_ms > 10_000)
                || Instant::now() > deadline
            {
                break push;
            }
        };
        assert_eq!((push.instances, push.running), (1, 1));
        assert_eq!(push.max_cap_bytes, 96 * 1024 * 1024);
        assert_eq!(push.idle_bytes, 0);
        let busy = push.turns;
        assert_eq!(busy.len(), 1, "the one loop thread is in the hog's turn");
        // The run's 30 s wall deadline starts a little after its turn does.
        assert!((25_000..=35_000).contains(&busy[0].wall_cap_ms), "{busy:?}");
        // The thread stays busy; the pushes still arrive, the turn older each time.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let later = next_push(&mut host).turns;
            assert_eq!(later.len(), 1);
            assert!(later[0].age_ms >= busy[0].age_ms);
            if later[0].age_ms >= busy[0].age_ms + 20 {
                break;
            }
            assert!(Instant::now() < deadline, "the turn's age stands still");
        }
        hog.expect("the hog registered")
            .deliver(Inbound::Terminate {
                mode: types::TerminateMode::Hard,
            });
    }

    // ── Pieces ──────────────────────────────────────────────────────────────

    use ipc::TsToRustMessageType::{BridgeResponse, PrefixRun, Run, StreamCancel, StreamEnd};

    const MIB: usize = 1024 * 1024;
    const TOOL_LENGTH: &str = "export default (await tool()).length";

    /// `payload` as the frames of its pieces.
    fn pieces_of(kind: ipc::TsToRustMessageType, payload: &[u8]) -> Vec<Vec<u8>> {
        let mut body = vec![kind as u8];
        body.extend_from_slice(payload);
        let run_id = peek_run_id(payload).unwrap();
        let mut left = body.len();
        body.chunks(PIECE_MAX_DATA)
            .map(|data| {
                let mut frame = piece_header(run_id, left, data.len());
                frame.extend_from_slice(data);
                left -= data.len();
                frame
            })
            .collect()
    }

    fn piece_header(run_id: u32, left: usize, len: usize) -> Vec<u8> {
        let piece = ipc::TsToRustMessageType::Piece as u8;
        encode_piece_header(piece, run_id, left as u32, len).to_vec()
    }

    /// The piece that drops `run_id`'s value.
    fn empty_piece(run_id: u32) -> Vec<u8> {
        piece_header(run_id, 0, 0)
    }

    /// A one-off with `len` bytes of comment that returns its run id.
    fn large_run(run_id: u32, len: usize) -> Vec<u8> {
        let code = format!("export default {run_id} /*{}*/", "x".repeat(len));
        run_payload(run_id, &code, 10_000)
    }

    /// An answer whose value is a string of `len` characters.
    fn large_answer(run_id: u32, call_id: u32, len: usize) -> Vec<u8> {
        let mut p = run_id.to_be_bytes().to_vec();
        p.extend_from_slice(&call_id.to_be_bytes());
        p.extend_from_slice(&[1, 1]); // ok, value present
        let blob = testval::to_blob(&TestValue::String("y".repeat(len)));
        p.extend_from_slice(&(blob.len() as u32).to_be_bytes());
        p.extend_from_slice(&blob);
        p
    }

    /// The host leaves, and the session ends without a panic.
    fn ends_well(host: UnixStream, done: &crossbeam_channel::Receiver<()>) {
        drop(host);
        done.recv_timeout(FRAME_DEADLINE)
            .expect("the session ends without a panic");
    }

    /// Run a small one-off to its end: the connection still works.
    fn assert_usable(host: &mut UnixStream, run_id: u32) {
        send(host, Run, &run_payload(run_id, "export default 7", 10_000));
        assert_eq!(read_success_result(host).0, run_id);
    }

    #[test]
    fn a_run_in_pieces_runs_beside_small_runs_sent_between_them() {
        let (mut host, done) = open_session();
        let pieces = pieces_of(Run, &large_run(1, 2 * MIB));
        for (i, piece) in pieces.iter().enumerate() {
            host.write_all(piece).unwrap();
            if i == 3 {
                assert_usable(&mut host, 2);
            }
        }
        let (run_id, exports) = read_success_result(&mut host);
        assert_eq!((run_id, default_of(exports)), (1, TestValue::Number(1.0)));
        ends_well(host, &done);
    }

    #[test]
    fn a_prefix_run_in_pieces_runs() {
        let (mut host, done) = open_session();
        let pre = precompile_payload(1, "p", "export const f = (s) => s.length");
        let hash = hash_of(&pre);
        ask(&mut host, ipc::TsToRustMessageType::Precompile, pre);
        let mut call = prefix_run_payload(1, "p", hash);
        // The call's args blob is the payload's last field.
        let none = testval::to_blob(&TestValue::Array(Vec::new()));
        assert!(call.ends_with(&none), "{call:?}");
        call.truncate(call.len() - none.len() - 4);
        let args = testval::to_blob(&TestValue::Array(vec![TestValue::String("z".repeat(MIB))]));
        call.extend_from_slice(&(args.len() as u32).to_be_bytes());
        call.extend_from_slice(&args);
        for piece in pieces_of(PrefixRun, &call) {
            host.write_all(&piece).unwrap();
        }
        let (_, exports) = read_success_result(&mut host);
        assert_eq!(exports, TestValue::Number(MIB as f64));
        ends_well(host, &done);
    }

    #[test]
    fn an_answer_in_pieces_reaches_the_guest() {
        let (mut host, done) = open_session();
        send(&mut host, Run, &run_payload(1, TOOL_LENGTH, 10_000));
        let (_, call_id) = read_bridge_call(&mut host);
        for piece in pieces_of(BridgeResponse, &large_answer(1, call_id, 3 * MIB)) {
            host.write_all(&piece).unwrap();
        }
        let (_, exports) = read_success_result(&mut host);
        assert_eq!(default_of(exports), TestValue::Number((3 * MIB) as f64));
        ends_well(host, &done);
    }

    #[test]
    fn an_answer_over_the_runs_allowance_fails_that_run_at_its_first_piece() {
        let (mut host, done) = open_session();
        // 8 MB of memory: 8 MiB of inbound allowance.
        let small = run_payload_full(1, TOOL_LENGTH, Some(8), None, 10_000);
        send(&mut host, Run, &small);
        send(&mut host, Run, &run_payload(2, TOOL_LENGTH, 10_000));
        let calls = HashMap::from([read_bridge_call(&mut host), read_bridge_call(&mut host)]);
        let pieces = pieces_of(BridgeResponse, &large_answer(1, calls[&1], 9 * MIB));
        host.write_all(&pieces[0]).unwrap();
        let (run_id, ok, text) = read_result(&mut host);
        assert_eq!((run_id, ok), (1, false));
        assert!(text.contains("exceeds max frame length 8388608"), "{text}");
        // The rest is thrown away, and the other run goes on.
        for piece in &pieces[1..] {
            host.write_all(piece).unwrap();
        }
        for piece in pieces_of(BridgeResponse, &large_answer(2, calls[&2], MIB)) {
            host.write_all(&piece).unwrap();
        }
        assert_eq!(read_success_result(&mut host).0, 2);
        ends_well(host, &done);
    }

    #[test]
    fn a_dropped_answer_of_exactly_the_runs_allowance_leaves_the_run_waiting() {
        const ALLOWANCE: usize = 8 * MIB;
        let (mut host, done) = open_session();
        send(
            &mut host,
            Run,
            &run_payload_full(1, TOOL_LENGTH, Some(8), None, 10_000),
        );
        let (_, call_id) = read_bridge_call(&mut host);
        let around = large_answer(1, call_id, ALLOWANCE).len() - ALLOWANCE;
        // The type byte counts.
        let answer = large_answer(1, call_id, ALLOWANCE - around - 1);
        assert_eq!(answer.len() + 1, ALLOWANCE);
        host.write_all(&pieces_of(BridgeResponse, &answer)[0])
            .unwrap();
        // Dropped again: the run still waits for its answer.
        host.write_all(&empty_piece(1)).unwrap();
        send(&mut host, BridgeResponse, &large_answer(1, call_id, 3));
        let (_, exports) = read_success_result(&mut host);
        assert_eq!(default_of(exports), TestValue::Number(3.0));
        ends_well(host, &done);
    }

    #[test]
    fn a_half_run_keeps_the_child_busy_until_it_is_dropped() {
        let (mut host, done) = open_session_as(ipc::PeerRole::Supervisor, None);
        for (kind, run_id) in [(Run, 1), (PrefixRun, 2)] {
            let half = &pieces_of(kind, &large_run(run_id, MIB))[0];
            host.write_all(half).unwrap();
            assert_eq!(drain_next(&mut host, run_id), ipc::DrainStatus::Busy);
            host.write_all(&empty_piece(run_id)).unwrap();
        }
        // Nothing for either: the next frame is the answer.
        assert_eq!(drain_next(&mut host, 3), ipc::DrainStatus::Drained);
        ends_well(host, &done);
    }

    #[test]
    fn a_half_run_keeps_the_child_busy_until_its_connection_ends() {
        let conns = Arc::new(Connections::default());
        let (mut node, runtime) = greeted_pair(&authenticate_as(ipc::PeerRole::Node, host_probe()));
        let done = serve(runtime, None, Arc::clone(&conns));
        next_frame(&mut node).expect("a Hello frame");
        let (mut sup, _, sup_done) = supervisor_on(&conns, None);
        next_frame(&mut sup).expect("the first StatsPush");
        node.write_all(&pieces_of(Run, &large_run(1, MIB))[0])
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while conns.arriving.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "never counted");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(drain(&mut sup, 1), ipc::DrainStatus::Busy);
        drop(node);
        done.recv_timeout(Duration::from_secs(5))
            .expect("the session ends");
        assert_eq!(drain(&mut sup, 2), ipc::DrainStatus::Drained);
        ends_well(sup, &sup_done);
    }

    #[test]
    fn a_run_that_was_in_pieces_is_counted_once_after_its_start() {
        let engine = Arc::new(iso4_core::testing::engine(0, 0));
        let conns = Arc::new(Connections::default());
        let (mut host, runtime) = greeted_pair(&authenticate_as(ipc::PeerRole::Node, host_probe()));
        let (served, counted) = (Arc::clone(&engine), Arc::clone(&conns));
        let (done_tx, done) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            handle_client(runtime, served, facts(None), counted, ONE_PUSH);
            let _ = done_tx.send(());
        });
        let hello = read_frame(&mut host).expect("a Hello frame");
        assert_eq!(hello.message_type, ipc::RustToTsMessageType::Hello);
        let counts = || (conns.arriving.load(Ordering::SeqCst), engine.running());
        let code = format!("{TOOL} /*{}*/", "x".repeat(MIB));
        let pieces = pieces_of(Run, &run_payload(1, &code, 60_000));
        host.write_all(&pieces[0]).unwrap();
        let deadline = Instant::now() + FRAME_DEADLINE;
        while counts() != (1, 0) {
            assert!(Instant::now() < deadline, "{:?}", counts());
            std::thread::sleep(Duration::from_millis(1));
        }
        for piece in &pieces[1..] {
            host.write_all(piece).unwrap();
        }
        let (run_id, call_id) = read_bridge_call(&mut host);
        assert_eq!(run_id, 1);
        // The demux drops its count behind the start.
        while counts() != (0, 1) {
            assert!(Instant::now() < deadline, "{:?}", counts());
            std::thread::sleep(Duration::from_millis(1));
        }
        let exports = answer_and_finish(&mut host, 1, call_id);
        assert_eq!(default_of(exports), TestValue::Number(11.0));
        while counts() != (0, 0) {
            assert!(Instant::now() < deadline, "{:?}", counts());
            std::thread::sleep(Duration::from_millis(1));
        }
        ends_well(host, &done);
    }

    #[test]
    fn a_run_in_pieces_that_ends_on_a_drained_child_is_refused() {
        let (mut host, done) = open_session_as(ipc::PeerRole::Supervisor, None);
        assert_eq!(drain(&mut host, 1), ipc::DrainStatus::Drained);
        for piece in pieces_of(Run, &large_run(1, MIB)) {
            host.write_all(&piece).unwrap();
        }
        // The very next frame: no Started before it.
        let refusal = read_frame(&mut host).expect("the refusal");
        let (run_id, ok, text) = result_of(&refusal);
        assert_eq!((run_id, ok), (1, false));
        assert!(
            text.contains("ERR_CAPACITY_CPU") && text.contains("draining"),
            "{text}"
        );
        ends_well(host, &done);
    }

    fn wait_for_running(host: &mut UnixStream, running: u32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let now = next_push(host).running;
            if now == running {
                return;
            }
            assert!(now <= 1, "one run counts as {now}");
            assert!(Instant::now() < deadline, "never {running}");
        }
    }

    #[test]
    fn a_half_run_shows_as_running_in_the_push() {
        let engine = Arc::new(iso4_core::testing::engine(0, 0));
        let mut host = pushing_supervisor(engine, Duration::from_millis(20));
        assert_eq!(next_push(&mut host).running, 0);
        host.write_all(&pieces_of(Run, &large_run(1, MIB))[0])
            .unwrap();
        wait_for_running(&mut host, 1);
        host.write_all(&empty_piece(1)).unwrap();
        wait_for_running(&mut host, 0);
    }

    #[test]
    fn a_dropped_half_run_leaves_room_and_its_id_to_the_next() {
        let (mut host, done) = open_session();
        // It waits while 60 MiB are made: the limit is only for a hang.
        send(&mut host, Run, &run_payload(9, TOOL_LENGTH, 60_000));
        let (_, call_id) = read_bridge_call(&mut host);
        // Two that were not forgotten would announce more than 64 MiB.
        let half = &pieces_of(Run, &large_run(1, 60 * MIB))[0];
        for _ in 0..3 {
            host.write_all(half).unwrap();
            host.write_all(&empty_piece(1)).unwrap();
        }
        // No Result for run 1, and run 9 goes on.
        assert_usable(&mut host, 1);
        send(&mut host, BridgeResponse, &large_answer(9, call_id, 5));
        assert_eq!(read_success_result(&mut host).0, 9);
        ends_well(host, &done);
    }

    #[test]
    fn pieces_for_a_run_that_is_gone_are_thrown_away() {
        let (mut host, done) = open_session();
        assert_usable(&mut host, 1);
        let mut end = ipc::encode_stream_end_payload(1, 1, Some(&"e".repeat(MIB)));
        for (kind, payload) in [
            (BridgeResponse, large_answer(1, 1, MIB)),
            (StreamEnd, std::mem::take(&mut end)),
            (
                StreamCancel,
                ipc::encode_stream_cancel_payload(1, 1, &"c".repeat(MIB)),
            ),
        ] {
            for piece in pieces_of(kind, &payload) {
                host.write_all(&piece).unwrap();
            }
        }
        assert_usable(&mut host, 2);
        ends_well(host, &done);
    }

    /// A run that waits for its answer, whose pieces the test hands in itself.
    struct Fed {
        host: UnixStream,
        runs: ConnRuns,
        pieces: Arc<Mutex<Assembler>>,
        call_id: u32,
        _link: Arc<ConnLink>,
    }

    impl Fed {
        fn new(memory_mb: Option<u32>) -> Fed {
            let engine = Arc::new(iso4_core::testing::engine(0, 0));
            let conns = Arc::new(Connections::default());
            let (mut host, runtime) = session_pair();
            let outbox = Outbox::spawn(&runtime).unwrap();
            let runs = ConnRuns::default();
            let pieces = Arc::new(Mutex::new(Assembler::new(TS_TO_RUST_SPLIT)));
            let link = Arc::new(ConnLink {
                outbox: outbox.clone(),
                runs: Arc::clone(&runs),
                pieces: Arc::downgrade(&pieces),
                engine: Arc::clone(&engine),
            });
            let caller = Caller {
                link: Arc::clone(&link) as Arc<dyn HostLink>,
                observer: Arc::new(NoopObserver),
                call_ids: Arc::new(AtomicU32::new(0)),
                brand_key: String::new(),
            };
            let run = run_payload_full(1, TOOL_LENGTH, memory_mb, None, 60_000);
            let (_, run) = ipc::parse_run_payload(&run).unwrap();
            start_run(&engine, &conns, &runs, &caller, 1, |register| {
                engine.run(run, &caller, &mut |handle| {
                    outbox.run_began();
                    register(handle);
                })
            });
            let (_, call_id) = read_bridge_call(&mut host);
            Fed {
                host,
                runs,
                pieces,
                call_id,
                _link: link,
            }
        }

        /// Hand in one frame that [`pieces_of`] made.
        fn feed(&self, frame: &[u8]) -> Arrival {
            take_piece(&self.pieces, &self.runs, &frame[5..], &mut 0).unwrap()
        }

        fn held(&self) -> usize {
            self.pieces.lock().unwrap().held_bytes()
        }

        /// Ends run 1, which waits for its answer.
        fn abort_run(&mut self) {
            let mut stop = 1u32.to_be_bytes().to_vec();
            stop.push(types::TerminateMode::Hard as u8);
            let stop = ipc::TypedFrame {
                message_type: ipc::TsToRustMessageType::Terminate,
                payload: stop,
            };
            route_terminate(&self.runs, stop).unwrap();
            let (_, ok, text) = read_result(&mut self.host);
            assert!(!ok && text.contains("ERR_ABORTED"), "{text}");
        }
    }

    /// The rest of a value nobody wants: followed to its end, never kept.
    fn assert_thrown_away(fed: &Fed, rest: &[Vec<u8>], run_id: u32) {
        let (last, middle) = rest.split_last().unwrap();
        for piece in middle {
            assert_eq!((fed.feed(piece), fed.held()), (Arrival::More, 0));
        }
        assert_eq!((fed.feed(last), fed.held()), (Arrival::Gone { run_id }, 0));
    }

    #[test]
    fn a_run_that_ends_frees_its_half_answer_at_once() {
        let mut fed = Fed::new(None);
        let answer = pieces_of(BridgeResponse, &large_answer(1, fed.call_id, MIB));
        fed.feed(&answer[0]);
        fed.feed(&answer[1]);
        assert!(fed.held() > PIECE_MAX_DATA);
        fed.abort_run();
        assert_eq!(fed.held(), 0);
        assert_thrown_away(&fed, &answer[2..], 1);
    }

    #[test]
    fn no_piece_for_a_run_that_is_gone_is_kept() {
        let mut fed = Fed::new(None);
        // Run 2 is not there; run 1 is, and does not count.
        for (kind, payload) in [
            (BridgeResponse, large_answer(2, 1, MIB)),
            (
                StreamEnd,
                ipc::encode_stream_end_payload(2, 1, Some(&"e".repeat(MIB))),
            ),
            (
                StreamCancel,
                ipc::encode_stream_cancel_payload(2, 1, &"c".repeat(MIB)),
            ),
        ] {
            let pieces = pieces_of(kind, &payload);
            let first = fed.feed(&pieces[0]);
            assert!(
                matches!(first, Arrival::Begun { run_id: 2, .. }),
                "{kind:?}"
            );
            assert_eq!(fed.held(), 0, "{kind:?}");
            assert_thrown_away(&fed, &pieces[1..], 2);
        }
        fed.abort_run();
    }

    #[test]
    fn an_answer_is_joined_up_to_the_runs_allowance_and_no_byte_further() {
        const ALLOWANCE: usize = 8 * MIB;
        let mut fed = Fed::new(Some(8));
        let around = large_answer(1, fed.call_id, ALLOWANCE).len() - ALLOWANCE;
        // The type byte counts.
        let exact = large_answer(1, fed.call_id, ALLOWANCE - around - 1);
        assert_eq!(exact.len() + 1, ALLOWANCE);
        let pieces = pieces_of(BridgeResponse, &exact);
        let (last, before) = pieces.split_last().unwrap();
        for piece in before {
            let arrival = fed.feed(piece);
            assert!(matches!(arrival, Arrival::Begun { .. } | Arrival::More));
        }
        let Arrival::Whole { run_id, frame } = fed.feed(last) else {
            panic!("the value is not whole");
        };
        assert_eq!((run_id, frame.message_type), (1, BridgeResponse as u8));
        assert!(frame.payload == exact, "the answer changed");
        assert!(fed.runs.lock().unwrap().contains_key(&1), "the run goes on");

        let over = pieces_of(
            BridgeResponse,
            &large_answer(1, fed.call_id, ALLOWANCE - around),
        );
        fed.feed(&over[0]);
        assert_eq!(fed.held(), 0);
        let (run_id, ok, text) = read_result(&mut fed.host);
        assert_eq!((run_id, ok), (1, false));
        assert!(
            text.contains("frame length 8388609 exceeds max frame length 8388608"),
            "{text}"
        );
        assert_thrown_away(&fed, &over[1..], 1);
    }

    #[test]
    fn a_half_run_outlives_the_end_of_an_earlier_run_with_its_id() {
        let (mut host, done) = open_session();
        send(&mut host, Run, &run_payload(1, TOOL_LENGTH, 10_000));
        read_bridge_call(&mut host);
        let pieces = pieces_of(Run, &large_run(1, MIB));
        host.write_all(&pieces[0]).unwrap();
        terminate_hard(&mut host, 1);
        let (run_id, ok, text) = read_result(&mut host);
        assert_eq!((run_id, ok), (1, false));
        assert!(text.contains("ERR_ABORTED"), "{text}");
        for piece in &pieces[1..] {
            host.write_all(piece).unwrap();
        }
        assert_eq!(read_success_result(&mut host).0, 1);
        ends_well(host, &done);
    }

    /// Write to a session that may close before it has read all of it.
    fn write_or_closed(host: &mut UnixStream, bytes: &[u8]) {
        if let Err(e) = host.write_all(bytes) {
            let closed = [
                std::io::ErrorKind::BrokenPipe,
                std::io::ErrorKind::ConnectionReset,
            ];
            assert!(closed.contains(&e.kind()), "{e}");
        }
    }

    #[test]
    fn a_corrupt_piece_closes_the_connection() {
        let first = &pieces_of(Run, &large_run(1, MIB))[0];
        let wrong_left = [first.clone(), first.clone()].concat();
        let other_id = [first.clone(), empty_piece(2)].concat();
        let precompile = pieces_of(
            ipc::TsToRustMessageType::Precompile,
            &precompile_payload(1, "p", &"x".repeat(MIB)),
        );
        for bytes in [&wrong_left, &empty_piece(1), &other_id, &precompile[0]] {
            let (mut host, done) = open_session();
            write_or_closed(&mut host, bytes);
            done.recv_timeout(Duration::from_secs(5))
                .expect("the session ends");
        }
    }

    /// The first piece of a value that announces `total` bytes: a `Run`, or
    /// an answer to a run that is not there, which is thrown away.
    fn first_piece(kind: ipc::TsToRustMessageType, total: u32) -> Vec<u8> {
        let payload = match kind {
            Run => large_run(1, MIB),
            _ => large_answer(1, 1, MIB),
        };
        let mut piece = pieces_of(kind, &payload).swap_remove(0);
        piece[9..13].copy_from_slice(&total.to_be_bytes());
        piece
    }

    #[test]
    fn a_whole_frame_that_breaks_the_sum_closes_the_connection_at_its_length() {
        let precompile = ipc::TsToRustMessageType::Precompile;
        let empty = precompile_payload(1, "p", "").len() + 1;
        for kind in [Run, BridgeResponse] {
            let (mut host, done) = open_session();
            let begun = ipc::DEFAULT_MAX_FRAME_LENGTH - 200_000;
            host.write_all(&first_piece(kind, begun)).unwrap();
            // Exactly what is left is served.
            let code = "x".repeat(200_000 - empty);
            send(&mut host, precompile, &precompile_payload(1, "p", &code));
            let frame = next_frame(&mut host).expect("an answer");
            assert_eq!(
                frame.message_type,
                ipc::RustToTsMessageType::PrecompileResult
            );
            // One byte more is refused at its length, so nothing follows it.
            host.write_all(&200_001u32.to_be_bytes()).unwrap();
            done.recv_timeout(Duration::from_secs(5))
                .expect("the session ends");
        }
    }

    #[test]
    fn a_full_stream_chunk_is_taken_while_the_begun_values_fill_the_sum() {
        let (mut host, done) = open_session();
        host.write_all(&first_piece(Run, ipc::DEFAULT_MAX_FRAME_LENGTH))
            .unwrap();
        let mut chunk = 2u32.to_be_bytes().to_vec();
        chunk.extend_from_slice(&1u32.to_be_bytes());
        chunk.extend_from_slice(&types::STREAM_CHUNK_MAX_BYTES.to_be_bytes());
        chunk.resize(chunk.len() + types::STREAM_CHUNK_MAX_BYTES as usize, 7);
        assert_eq!(chunk.len() + 1, STREAM_CHUNK_MAX_FRAME as usize);
        send(&mut host, ipc::TsToRustMessageType::StreamChunk, &chunk);
        assert_usable(&mut host, 3);
        // Nothing longer is: refused at its length, so nothing follows it.
        host.write_all(&(STREAM_CHUNK_MAX_FRAME + 1).to_be_bytes())
            .unwrap();
        done.recv_timeout(Duration::from_secs(5))
            .expect("the session ends");
    }

    #[test]
    fn a_whole_message_inside_its_runs_value_closes_the_connection() {
        let id = 1u32.to_be_bytes().to_vec();
        for (kind, payload) in [
            (Run, run_payload(1, "export default 1", 10_000)),
            (PrefixRun, prefix_run_payload(1, "p", [0; 16])),
            (BridgeResponse, id.clone()),
            (ipc::TsToRustMessageType::StreamChunk, id.clone()),
            (StreamEnd, id.clone()),
            (ipc::TsToRustMessageType::StreamPull, id.clone()),
            (StreamCancel, id),
        ] {
            let (mut host, done) = open_session();
            host.write_all(&pieces_of(Run, &large_run(1, MIB))[0])
                .unwrap();
            // Another run's message may go in between, and so may a Terminate.
            assert_usable(&mut host, 2);
            terminate_hard(&mut host, 1);
            assert_usable(&mut host, 3);
            send(&mut host, kind, &payload);
            done.recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("{kind:?} did not close the connection"));
        }
    }

    #[test]
    fn a_half_run_is_gone_while_the_last_flush_still_waits() {
        let conns = Arc::new(Connections::default());
        let (mut node, runtime) = greeted_pair(&authenticate_as(ipc::PeerRole::Node, host_probe()));
        let done = serve(runtime, None, Arc::clone(&conns));
        next_frame(&mut node).expect("a Hello frame");
        let (mut sup, _, sup_done) = supervisor_on(&conns, None);
        next_frame(&mut sup).expect("the first StatsPush");
        let big = "export default 'x'.repeat(4 * 1024 * 1024)";
        send(&mut node, Run, &run_payload(1, big, 10_000));
        // One piece read: the rest of the result fills the socket.
        let mut pieces = Assembler::new(RUST_TO_TS_SPLIT);
        let first = next_frame(&mut node).unwrap();
        assert_eq!(first.message_type, ipc::RustToTsMessageType::Piece);
        pieces.push(&first.payload).unwrap();
        node.write_all(&pieces_of(Run, &large_run(2, MIB))[0])
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while conns.arriving.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "never counted");
            std::thread::sleep(Duration::from_millis(1));
        }
        node.shutdown(std::net::Shutdown::Write).unwrap();
        drain_when_idle(&mut sup);
        assert!(done.try_recv().is_err(), "the flush still waits");
        assert!(result_of(&next_whole(&mut node, &mut pieces)).1);
        done.recv_timeout(Duration::from_secs(5))
            .expect("the session ends");
        ends_well(sup, &sup_done);
    }

    #[test]
    fn a_piece_as_the_first_message_closes_the_connection() {
        for frame in [
            pieces_of(Run, &large_run(1, MIB)).swap_remove(0),
            empty_piece(1),
        ] {
            let (mut host, done) = spawn_session();
            write_or_closed(&mut host, &frame);
            done.recv_timeout(Duration::from_secs(5))
                .expect("the session ends");
            assert!(read_frame(&mut host).is_err(), "closed without any frame");
        }
    }

    #[test]
    fn a_connection_cut_inside_a_value_ends_alone() {
        let conns = Arc::new(Connections::default());
        let open = || {
            let (mut host, runtime) =
                greeted_pair(&authenticate_as(ipc::PeerRole::Node, host_probe()));
            let done = serve(runtime, None, Arc::clone(&conns));
            next_frame(&mut host).expect("a Hello frame");
            (host, done)
        };
        let ((mut cut, cut_done), (mut other, other_done)) = (open(), open());
        let theirs = pieces_of(Run, &large_run(1, MIB));
        other.write_all(&theirs[0]).unwrap();
        // Inside its second piece. The two share the connections' state, not an engine.
        let pieces = pieces_of(Run, &large_run(1, MIB));
        cut.write_all(&pieces[0]).unwrap();
        cut.write_all(&pieces[1][..1000]).unwrap();
        drop(cut);
        cut_done
            .recv_timeout(Duration::from_secs(5))
            .expect("the session ends");
        for piece in &theirs[1..] {
            other.write_all(piece).unwrap();
        }
        assert_eq!(read_success_result(&mut other).0, 1);
        ends_well(other, &other_done);
    }

    #[test]
    fn both_directions_full_with_the_largest_values_finish() {
        let (mut host, done) = open_session();
        // Run 1 sends almost 64 MiB while run 2 is sent as much.
        let len = 63 * MIB;
        let out = format!("tool(new Uint8Array({len}).fill(5)); export default 1");
        let unlimited = |run_id, code: &str| {
            let mut p = run_payload_full(run_id, code, Some(0), None, 30_000);
            // `maxBridgeCallBytes`, absent: the grace, the call count and 19
            // bytes of globals, imports and call follow it.
            let at = p.len() - 19 - 3;
            p.splice(at..=at, [1, 0, 0, 0, 0]);
            p
        };
        send(&mut host, Run, &unlimited(2, TOOL_LENGTH));
        let (_, call_id) = read_bridge_call(&mut host);
        // Made before run 1 sends: nobody reads meanwhile, and that has a time limit.
        let answer = pieces_of(BridgeResponse, &large_answer(2, call_id, len));
        send(&mut host, Run, &unlimited(1, &out));
        // Nothing more is read until both directions are under way.
        let mut pieces = Assembler::new(RUST_TO_TS_SPLIT);
        let begun = next_frame(&mut host).expect("a frame");
        assert_eq!(begun.message_type, ipc::RustToTsMessageType::Piece);
        assert!(matches!(
            pieces.push(&begun.payload).unwrap(),
            Arrival::Begun { run_id: 1, .. }
        ));
        let mut writer = host.try_clone().unwrap();
        let (under_way, answering) = crossbeam_channel::bounded(1);
        let writing = std::thread::spawn(move || {
            for piece in answer {
                writer.write_all(&piece).unwrap();
                under_way.try_send(()).ok();
            }
        });
        answering
            .recv_timeout(FRAME_DEADLINE)
            .expect("the answer is under way");
        let mut results = Vec::new();
        let mut called = 0;
        while results.len() < 2 {
            let frame = next_whole(&mut host, &mut pieces);
            if frame.message_type == ipc::RustToTsMessageType::BridgeCall {
                called = frame.payload.len();
                continue;
            }
            let (run_id, ok, text) = result_of(&frame);
            assert!(ok, "run {run_id}: {}", &text[..text.len().min(300)]);
            results.push(run_id);
        }
        writing.join().unwrap();
        assert!(called > len);
        results.sort_unstable();
        assert_eq!(results, [1, 2]);
        ends_well(host, &done);
    }
}
