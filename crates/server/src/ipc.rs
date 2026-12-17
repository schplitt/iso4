//! IPC framing for the iso4 TypeScript host <-> Rust runtime protocol.
//!
//! Start here if you're learning the Rust side of the runtime. This module is
//! intentionally small and mechanical: it only knows how to read and write
//! binary frames, plus parse the simple `Authenticate` payload.
//!
//! The frame envelope is documented in `docs/protocol.md`:
//!
//! ```text
//! ┌─────────────────────┬──────────────────┬─────────────────────────┐
//! │  length  (4 bytes)  │  type  (1 byte)  │  payload  (N bytes)     │
//! │  uint32 big-endian  │  see tables      │  message-specific       │
//! └─────────────────────┴──────────────────┴─────────────────────────┘
//! ```
//!
//! `length` covers `type + payload`, so a frame with no payload has length 1.
//!
//! Keep this module focused on:
//! - reading the frame envelope from any `Read`
//! - writing the frame envelope to any `Write`
//! - parsing the easy non-V8 payloads first (`Authenticate`, later maybe
//!   `Terminate`, `Log`, `StdioChunk`)
//! - leaving V8-serialized payloads (`Run`, `Result`, `BridgeResponse`) as raw
//!   bytes until the runtime is ready to decode them.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;

use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use iso4_types::{
    resolve_heap_lines, BandPolicy, CallSpec, HeapLimits, HostGlobalDef, HostModuleNode,
    ImportBinding, ImportModule, ImportRebind, PrefixRunRequest, RunLimits, RunRequest,
    TerminateMode, DEFAULT_CPU_TIME_MS, DEFAULT_GRACE_MS, DEFAULT_MAX_BRIDGE_CALLS,
    DEFAULT_MAX_BRIDGE_CALL_BYTES, DEFAULT_MAX_EXPORT_BYTES, DEFAULT_MAX_STDERR_BYTES,
    DEFAULT_MAX_STDOUT_BYTES, DEFAULT_MEMORY_MB, DEFAULT_WALL_TIME_MS, MAX_HOST_MODULE_DEPTH,
    STREAM_CHUNK_MAX_BYTES,
};

/// The npm package version, baked in by `scripts/build-native.ts`; both
/// handshake sides must carry the same one.
pub const VERSION: &str = match option_env!("ISO4_VERSION") {
    Some(v) => v,
    None => "0.0.0-dev",
};

/// Default maximum frame length in bytes, including the 1-byte message type.
pub const DEFAULT_MAX_FRAME_LENGTH: u32 = 64 * 1024 * 1024;

/// Maximum frame length accepted for the `Authenticate` frame — the one frame
/// read from a peer that has not yet completed the handshake.
///
/// An `AuthenticatePayload` is a few dozen bytes; the run ceiling would let an
/// unproven peer make the child buffer far more.
pub const AUTH_MAX_FRAME_LENGTH: u32 = 4 * 1024;

/// Message types sent from the TypeScript host to Rust.
///
/// Byte values match `docs/protocol.md` §2.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TsToRustMessageType {
    /// First frame on a new connection.
    Authenticate = 0x01,
    /// Start a sandboxed execution.
    Run = 0x02,
    /// Compile a prefix into a V8 snapshot.
    Precompile = 0x03,
    /// Call an export of a stored prefix.
    PrefixRun = 0x04,
    /// Release a stored prefix. Idempotent; answered with `DisposePrefixResult`.
    DisposePrefix = 0x05,
    /// Reply to a `BridgeCall` sent by Rust.
    BridgeResponse = 0x06,
    /// Force-stop a running isolate.
    Terminate = 0x07,
    /// Request a capacity/usage snapshot. Empty payload; answered
    /// with a `StatsResult` frame.
    Stats = 0x08,
    /// One chunk of a streamed host-type body. Only legal inside the credit
    /// window the runtime granted for the stream.
    StreamChunk = 0x09,
    /// End of a streamed body: clean EOF, or a source failure carrying a
    /// message the pending sandbox read rejects with.
    StreamEnd = 0x0A,
    /// Credit grant for an OUTBOUND (sandbox → host) streamed body: the
    /// host consumed bytes, the runtime may send that many more (§5.5).
    StreamPull = 0x0B,
    /// The host cancelled an outbound streamed body (consumer cancel, idle
    /// deadline, dispose); the runtime cancels the guest source.
    StreamCancel = 0x0C,
    /// Orderly close: the host is done with this connection. Empty payload.
    Close = 0x0D,
    /// Ask for the stored prefixes; supervisor role only. Answered with
    /// `ListPrefixesResult`.
    ListPrefixes = 0x0E,
}

/// Message types sent from Rust to the TypeScript host.
///
/// Byte values match `docs/protocol.md` §2.2. There is no `StdioChunk` in the
/// real protocol — stdout/stderr are captured by Rust and included inside the
/// `Result` payload at the end of the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RustToTsMessageType {
    /// Sandbox called a configured host global/function or host import.
    BridgeCall = 0x01,
    /// Final run result. Payload is a `RunCompletionPayload`.
    Result = 0x02,
    /// Result of a `Precompile` request.
    PrecompileResult = 0x03,
    /// Internal runtime diagnostic log (not sandbox stdout/stderr). The
    /// server never emits it; the byte stays reserved.
    #[allow(
        dead_code,
        reason = "the byte stays reserved; the server never sends it"
    )]
    Log = 0x04,
    /// Handshake acknowledgement — the first frame sent on a new connection,
    /// answering `Authenticate`.
    Hello = 0x05,
    /// Capacity/usage snapshot answering a `Stats` request.
    StatsResult = 0x06,
    /// Final frame of a run whose Result reported pending background work:
    /// carries the `waitUntil` epilogue's outcome and telemetry, and
    /// releases the run's connection slot.
    RunComplete = 0x07,
    /// Grant of streaming-body credit: the sandbox consumed bytes off a
    /// streamed body, the host may have that many more bytes in flight.
    StreamPull = 0x08,
    /// The sandbox cancelled a streamed body (`reader.cancel()`, instance
    /// teardown); the host must stop pumping and release the source.
    StreamCancel = 0x09,
    /// One chunk of an OUTBOUND (sandbox → host) streamed body, inside the
    /// host-granted credit window (§5.5).
    StreamChunk = 0x0A,
    /// End of an outbound streamed body: clean EOF, or a guest source
    /// failure carrying a message the host's pending read rejects with.
    StreamEnd = 0x0B,
    /// Answer to a `DisposePrefix`, sent once the prefix is dropped.
    DisposePrefixResult = 0x0C,
    /// Answer to a `ListPrefixes`: the stored prefixes, or a refusal.
    ListPrefixesResult = 0x0D,
}

/// Handshake status reported on a `Hello` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum HelloStatus {
    /// Handshake accepted; the connection is live.
    Ok = 0,
    /// The peer carries a different [`VERSION`].
    VersionMismatch = 1,
    /// The host writes a V8 serialization format this binary cannot read.
    V8FormatMismatch = 2,
    /// A supervisor sent an incarnation below one this child already accepted.
    StaleIncarnation = 3,
}

/// Who `Authenticate` says is connecting; believed as claimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PeerRole {
    Node = 0,
    /// Skips the V8 probe comparison.
    Supervisor = 1,
}

/// The child's `--kind`; only reported on `Hello`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ChildKind {
    None = 0,
    Prefix = 1,
    Oneoff = 2,
    Quarantine = 3,
}

/// What every `Hello` reports about this child: `--id`, `--kind`, `--key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildFacts {
    pub id: u64,
    pub kind: ChildKind,
    pub key: Option<String>,
}

/// A raw wire frame after the outer envelope has been decoded.
///
/// At this layer we do not yet interpret most payloads. We just split the
/// frame into:
/// - the 1-byte message type
/// - the remaining payload bytes
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Raw type byte from the wire.
    pub message_type: u8,
    /// Message-specific bytes after the type byte.
    pub payload: Vec<u8>,
}

/// A frame whose message type has been validated against one direction table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypedFrame<MessageType> {
    pub message_type: MessageType,
    pub payload: Vec<u8>,
}

pub type TsToRustFrame = TypedFrame<TsToRustMessageType>;
#[cfg(test)]
pub type RustToTsFrame = TypedFrame<RustToTsMessageType>;

/// Parsed contents of an `Authenticate` payload.
///
/// Payload layout:
/// - `String` version (frozen front: never moves)
/// - `u8` role (0 node, 1 supervisor)
/// - `Optional<u64>` incarnation (supervisor only)
/// - `u32` probe length + probe bytes
/// - `u32` token length + token bytes (exactly 16)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatePayload {
    pub version: String,
    pub role: PeerRole,
    /// A supervisor's incarnation, for the fence; absent opts out of it.
    pub incarnation: Option<u64>,
    /// The host's V8 serialization probe — a serialized `null` whose second
    /// byte is the format version Node writes. Compared against this binary's
    /// own write version during the handshake.
    pub probe: Vec<u8>,
    /// Random per-sandbox descriptor token (`docs/protocol.md` §5.1). Host-
    /// emitted host-type descriptors are stamped with a brand key derived from
    /// it; the runtime rehydrates only descriptors carrying that key. Exactly
    /// [`iso4_core::wire::DESCRIPTOR_TOKEN_LEN`] bytes; the host sends the
    /// same token on every connection of one sandbox.
    pub descriptor_token: Vec<u8>,
}

/// Read a single raw frame from `reader` using the default frame-length cap.
#[cfg(test)]
pub fn read_frame(reader: &mut impl Read) -> io::Result<Frame> {
    read_frame_with_limit(reader, DEFAULT_MAX_FRAME_LENGTH)
}

/// Read a single raw frame from `reader` with an explicit frame-length cap.
/// EOF before the first byte is an orderly close (`UnexpectedEof`); EOF
/// mid-frame is `InvalidData`.
pub fn read_frame_with_limit(reader: &mut impl Read, max_frame_length: u32) -> io::Result<Frame> {
    let mut length_prefix = [0; 4];
    match read_until_eof(reader, &mut length_prefix)? {
        0 => {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed",
            ))
        }
        4 => {}
        got => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("truncated frame: got {got} of 4 length-prefix bytes"),
            ))
        }
    }
    let length = u32::from_be_bytes(length_prefix);
    if length == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame length cannot be zero",
        ));
    }
    if length > max_frame_length {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame length {length} exceeds max frame length {max_frame_length}"),
        ));
    }
    let mut buffer = vec![0; length as usize];
    let got = read_until_eof(reader, &mut buffer)?;
    if got < buffer.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("truncated frame: got {got} of {length} bytes"),
        ));
    }

    let type_byte = buffer[0];
    let payload = buffer[1..].to_vec();

    Ok(Frame {
        message_type: type_byte,
        payload,
    })
}

/// Fill `buf` like `read_exact`, but return the byte count on EOF instead of failing.
fn read_until_eof(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match reader.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

/// Read a single TS->Rust frame and validate its message type byte.
#[cfg(test)]
pub fn read_ts_to_rust_frame(reader: &mut impl Read) -> io::Result<TsToRustFrame> {
    let frame = read_frame(reader)?;
    Ok(TypedFrame {
        message_type: parse_ts_to_rust_message_type(frame.message_type)?,
        payload: frame.payload,
    })
}

/// Read a single Rust->TS frame and validate its message type byte.
#[cfg(test)]
pub fn read_rust_to_ts_frame(reader: &mut impl Read) -> io::Result<RustToTsFrame> {
    let frame = read_frame(reader)?;
    Ok(TypedFrame {
        message_type: parse_rust_to_ts_message_type(frame.message_type)?,
        payload: frame.payload,
    })
}

/// Read a single TS->Rust frame with an explicit frame-length cap.
/// Use this when per-run limits are available (e.g. when reading BridgeResponse
/// frames inside the poll loop where `memory_mb` and `max_bridge_response_bytes`
/// are known).
pub fn read_ts_to_rust_frame_with_limit(
    reader: &mut impl Read,
    max_frame_length: u32,
) -> io::Result<TsToRustFrame> {
    let frame = read_frame_with_limit(reader, max_frame_length)?;
    Ok(TypedFrame {
        message_type: parse_ts_to_rust_message_type(frame.message_type)?,
        payload: frame.payload,
    })
}

/// Write a single raw frame to `writer` using the default frame-length cap.
pub fn write_frame(writer: &mut impl Write, message_type: u8, payload: &[u8]) -> io::Result<()> {
    write_frame_with_limit(writer, message_type, payload, DEFAULT_MAX_FRAME_LENGTH)
}

/// Write a single raw frame to `writer` with an explicit frame-length cap.
pub fn write_frame_with_limit(
    writer: &mut impl Write,
    message_type: u8,
    payload: &[u8],
    max_frame_length: u32,
) -> io::Result<()> {
    let payload_length = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "payload too large"))?;
    let length = payload_length
        .checked_add(1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "payload too large"))?;
    if length > max_frame_length {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("frame length {length} exceeds max frame length {max_frame_length}"),
        ));
    }

    writer.write_all(&length.to_be_bytes())?;
    writer.write_all(&[message_type])?;
    writer.write_all(payload)?;
    Ok(())
}

/// Write a single TS->Rust frame using a validated message type.
#[cfg(test)]
pub fn write_ts_to_rust_frame(
    writer: &mut impl Write,
    message_type: TsToRustMessageType,
    payload: &[u8],
) -> io::Result<()> {
    write_frame(writer, message_type as u8, payload)
}

/// Write a single Rust->TS frame using a validated message type.
pub fn write_rust_to_ts_frame(
    writer: &mut impl Write,
    message_type: RustToTsMessageType,
    payload: &[u8],
) -> io::Result<()> {
    write_frame(writer, message_type as u8, payload)
}

// ── Outbound frame sink ──────────────────────────────────────────────────────

/// Byte budget of one connection's outbound queue. A single frame larger
/// than the budget is still admitted when the queue is empty, so a
/// legitimately large Result can never deadlock its own connection.
pub const OUTBOX_CAP_BYTES: usize = 16 * 1024 * 1024;

/// How long the outbox tolerates zero write progress — a producer waiting
/// for queue space, or the writer thread retrying a jammed socket — before
/// the connection is declared dead. The host drains its socket continuously
/// in normal operation; sitting at this bound means it stopped. Tests use a
/// short bound so the suite does not wait on it.
#[cfg(not(test))]
const OUTBOX_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(test)]
const OUTBOX_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);

/// Per-attempt socket write timeout (`SO_SNDTIMEO`, set once — it is a
/// socket option, shared by every clone of the fd). Bounds how long the
/// INLINE fast path can block a producer on first contact with a jammed
/// socket before handing the remainder to the writer thread; the writer
/// accumulates attempts up to [`OUTBOX_STALL_TIMEOUT`].
const OUTBOX_WRITE_ATTEMPT: std::time::Duration = std::time::Duration::from_millis(10);

/// One queued outbound unit.
enum OutFrame {
    /// A whole frame: envelope fields plus the payload pieces, exactly as
    /// the producer handed them over (no concatenation copy).
    Frame {
        message_type: RustToTsMessageType,
        head: Vec<u8>,
        tail: Vec<u8>,
    },
    /// The unwritten remainder of a frame whose INLINE write hit a jammed
    /// socket: raw bytes, mid-frame, no envelope. Always at the queue
    /// front, and must reach the socket before anything else — framing
    /// integrity depends on it.
    Remainder(Vec<u8>),
}

impl OutFrame {
    fn len(&self) -> usize {
        match self {
            OutFrame::Frame { head, tail, .. } => head.len() + tail.len(),
            OutFrame::Remainder(bytes) => bytes.len(),
        }
    }
}

struct OutboxState {
    queue: std::collections::VecDeque<OutFrame>,
    /// Bytes queued: payload bytes for whole frames (their 5 envelope bytes
    /// ignored), raw remaining bytes for a `Remainder` (which may include
    /// unwritten envelope bytes). Symmetric with `OutFrame::len`.
    bytes: usize,
    /// Set once the connection can no longer carry frames (socket write
    /// failed or stalled, or a producer gave up waiting). Every later send
    /// fails with this reason.
    dead: Option<String>,
    /// Live [`Outbox`] handles. The writer drains and exits when this hits
    /// zero: the outbox lives exactly as long as something can still write
    /// — the demux, a run state, a release hook — so a run concluding
    /// AFTER the demux tore down still gets its final frame out, the same
    /// lifetime the direct-write socket clone used to have.
    producers: usize,
    /// The socket token: exactly one party writes at a time — the writer
    /// thread, or a producer on the inline fast path. Guards byte-level
    /// framing integrity; queue order still decides frame order (inline is
    /// only taken when the queue is empty, so nothing is bypassed).
    writing: bool,
}

struct OutboxShared {
    state: Mutex<OutboxState>,
    not_full: std::sync::Condvar,
    /// The WRITER THREAD is this condvar's only waiter — several notify
    /// sites use `notify_one` on that assumption. A second waiter would
    /// silently break them; use `notify_all` everywhere if one is ever
    /// added.
    not_empty: std::sync::Condvar,
    /// For unblocking both socket halves when the outbox dies: the writer
    /// may be parked in `write_all` and the session demux in its read.
    stream: UnixStream,
}

impl OutboxShared {
    /// Mark the outbox dead and wake everything parked on it. Idempotent —
    /// the first reason wins.
    fn kill(&self, state: &mut OutboxState, reason: String) {
        if state.dead.is_none() {
            state.dead = Some(reason);
            self.stream.shutdown(std::net::Shutdown::Both).ok();
        }
        self.not_full.notify_all();
        self.not_empty.notify_all();
    }
}

/// One connection's outbound path: an inline fast path over a bounded queue
/// with a writer thread behind it.
///
/// Session runs share their connection, and a socket write blocks when the
/// peer stops draining — under the old direct-write lock that stalled the
/// writing instance mid-turn AND every other instance sharing the
/// connection, unboundedly. The queue + writer thread bound that: a stalled
/// peer parks the WRITER, producers fill the queue (bounded by
/// [`OUTBOX_CAP_BYTES`]), and whoever cannot make progress within
/// [`OUTBOX_STALL_TIMEOUT`] declares the connection dead — every run on it
/// then fails cleanly (no instance taint), the connection-death blast
/// radius the epic fixed (#124).
///
/// The fast path exists because the queue is empty and the socket free in
/// nearly every send: waking the writer thread costs ~4 µs per frame, a
/// measurable flat tax on short-call workloads (#127 bench). A producer
/// that finds the queue empty and nobody writing takes the socket token and
/// writes INLINE — no thread interaction at all. On first contact with a
/// jammed socket the inline attempt stops after at most
/// [`OUTBOX_WRITE_ATTEMPT`] and hands the frame's unwritten remainder to
/// the writer thread, which owns all patient retrying.
///
/// Frames from concurrent runs interleave on the stream but never
/// mid-frame: the socket token serializes bytes, and inline is only taken
/// when the queue is empty, so queue order is still write order.
pub struct Outbox {
    inner: Arc<OutboxShared>,
}

impl Clone for Outbox {
    fn clone(&self) -> Self {
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        state.producers += 1;
        drop(state);
        Outbox {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl Drop for Outbox {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        state.producers -= 1;
        if state.producers == 0 {
            // Wake the writer so it can observe the drained-and-done state.
            self.inner.not_empty.notify_all();
        }
    }
}

impl Outbox {
    /// Spawn the writer thread for `stream` and hand back the producer face.
    pub fn spawn(stream: &UnixStream) -> io::Result<Outbox> {
        let writer_stream = stream.try_clone()?;
        // Per-ATTEMPT write bound. SO_SNDTIMEO is a socket option shared by
        // every fd clone, so this also bounds the inline fast path's first
        // contact with a jammed socket. The writer accumulates attempts up
        // to OUTBOX_STALL_TIMEOUT; a slow-but-draining peer resets the
        // clock with real progress.
        writer_stream.set_write_timeout(Some(OUTBOX_WRITE_ATTEMPT))?;
        let inner = Arc::new(OutboxShared {
            state: Mutex::new(OutboxState {
                queue: std::collections::VecDeque::new(),
                bytes: 0,
                dead: None,
                producers: 1,
                writing: false,
            }),
            not_full: std::sync::Condvar::new(),
            not_empty: std::sync::Condvar::new(),
            stream: stream.try_clone()?,
        });
        let writer_inner = Arc::clone(&inner);
        std::thread::Builder::new()
            .name("iso4-conn-writer".to_string())
            .spawn(move || writer_loop(writer_stream, &writer_inner))?;
        Ok(Outbox { inner })
    }

    /// Enqueue one frame. Fails synchronously with `InvalidInput` when the
    /// frame exceeds the protocol ceiling (the caller's cue to substitute a
    /// smaller one), with `BrokenPipe` when the connection is dead, and
    /// with `TimedOut` when the queue stays full past the stall bound —
    /// which also declares the connection dead.
    pub(crate) fn send_frame(
        &self,
        message_type: RustToTsMessageType,
        head: Vec<u8>,
        tail: Vec<u8>,
    ) -> io::Result<()> {
        // The same ceiling check the direct writer does, kept synchronous so
        // callers can react (the link reports it as `TooLarge` and the
        // sender substitutes a minimal Result).
        let payload_len = head
            .len()
            .checked_add(tail.len())
            .and_then(|total| u32::try_from(total).ok())
            .and_then(|total| total.checked_add(1))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "payload too large"))?;
        if payload_len > DEFAULT_MAX_FRAME_LENGTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "frame length {payload_len} exceeds max frame length {DEFAULT_MAX_FRAME_LENGTH}"
                ),
            ));
        }

        let len = head.len() + tail.len();
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(reason) = &state.dead {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, reason.clone()));
            }

            // ── Inline fast path ──────────────────────────────────────
            // Queue empty, nobody writing: take the socket token and write
            // from this thread — the near-universal case, and it skips the
            // writer-thread wakeup entirely (a flat ~4 µs per frame that
            // dominates short calls; see the #127 bench).
            if state.queue.is_empty() && !state.writing {
                state.writing = true;
                drop(state);
                let mut envelope = [0u8; 5];
                envelope[..4].copy_from_slice(&payload_len.to_be_bytes());
                envelope[4] = message_type as u8;
                let mut progress = FrameProgress::new(&envelope, &head, &tail);
                // Bounded exposure: one attempt window in total. Worst case
                // mid-turn on a jammed or dripping socket is ~2× the attempt
                // timeout, once — later sends see the queue and skip inline.
                // (Revisit if even that pause matters: Jakob, 2026-09-02.)
                let deadline = std::time::Instant::now() + OUTBOX_WRITE_ATTEMPT;
                let outcome = progress.write_some(&mut &self.inner.stream, Some(deadline));
                let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
                state.writing = false;
                match outcome {
                    Ok(true) => {
                        // Done. Anything enqueued while we held the token
                        // is the writer thread's to drain.
                        if !state.queue.is_empty() {
                            self.inner.not_empty.notify_one();
                        }
                        return Ok(());
                    }
                    Ok(false) => {
                        // Jammed mid-frame: the unwritten remainder goes to
                        // the queue FRONT (framing integrity), and the
                        // writer thread takes over the patient retrying.
                        // The frame is accepted — same contract as enqueue.
                        let remainder = progress.remainder();
                        state.bytes += remainder.len();
                        state.queue.push_front(OutFrame::Remainder(remainder));
                        self.inner.not_empty.notify_one();
                        return Ok(());
                    }
                    Err(e) => {
                        let reason = format!("socket write failed: {e}");
                        self.inner.kill(&mut state, reason.clone());
                        return Err(io::Error::new(io::ErrorKind::BrokenPipe, reason));
                    }
                }
            }

            // ── Queue path ────────────────────────────────────────────
            // An empty queue admits any frame — a frame larger than the
            // whole budget must never deadlock waiting for space that
            // cannot exist.
            if state.queue.is_empty() || state.bytes + len <= OUTBOX_CAP_BYTES {
                state.queue.push_back(OutFrame::Frame {
                    message_type,
                    head,
                    tail,
                });
                state.bytes += len;
                self.inner.not_empty.notify_one();
                return Ok(());
            }
            let (guard, wait) = self
                .inner
                .not_full
                .wait_timeout(state, OUTBOX_STALL_TIMEOUT)
                .unwrap_or_else(|p| p.into_inner());
            state = guard;
            if wait.timed_out()
                && state.dead.is_none()
                && !state.queue.is_empty()
                && state.bytes + len > OUTBOX_CAP_BYTES
            {
                let reason = format!(
                    "outbound queue stalled for {OUTBOX_STALL_TIMEOUT:?} — the host \
                     stopped draining the connection"
                );
                self.inner.kill(&mut state, reason.clone());
                return Err(io::Error::new(io::ErrorKind::TimedOut, reason));
            }
        }
    }
}

/// Resumable vectored write of one frame (envelope + payload pieces),
/// tracking progress across bounded attempts so a jammed socket can hand
/// the remainder over mid-frame.
struct FrameProgress<'a> {
    parts: [&'a [u8]; 3],
    written: usize,
}

impl<'a> FrameProgress<'a> {
    fn new(envelope: &'a [u8], head: &'a [u8], tail: &'a [u8]) -> Self {
        Self {
            parts: [envelope, head, tail],
            written: 0,
        }
    }

    fn total(&self) -> usize {
        self.parts.iter().map(|p| p.len()).sum()
    }

    /// One bounded write pass: keeps writing while the socket accepts bytes,
    /// stops at the first attempt that makes no progress within the socket's
    /// `SO_SNDTIMEO` — or, when `deadline` is set, as soon as it has passed
    /// (checked between attempts; a slow-DRIPPING peer makes progress every
    /// attempt and would otherwise hold the caller for a whole frame). The
    /// clean path — everything accepted in one attempt — never reads the
    /// clock. `Ok(true)` = frame fully written, `Ok(false)` = stopped with a
    /// remainder left, `Err` = the socket is broken.
    fn write_some(
        &mut self,
        stream: &mut impl Write,
        deadline: Option<std::time::Instant>,
    ) -> io::Result<bool> {
        let mut attempted = false;
        while self.written < self.total() {
            if attempted {
                if let Some(deadline) = deadline {
                    if std::time::Instant::now() >= deadline {
                        return Ok(false);
                    }
                }
            }
            attempted = true;
            let mut offset = self.written;
            let mut bufs = Vec::with_capacity(3);
            for part in self.parts {
                if offset >= part.len() {
                    offset -= part.len();
                    continue;
                }
                bufs.push(io::IoSlice::new(&part[offset..]));
                offset = 0;
            }
            match stream.write_vectored(&bufs) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => self.written += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(false);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    /// The unwritten bytes, as one owned buffer (jam-only path).
    fn remainder(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.total() - self.written);
        let mut offset = self.written;
        for part in self.parts {
            if offset >= part.len() {
                offset -= part.len();
                continue;
            }
            out.extend_from_slice(&part[offset..]);
            offset = 0;
        }
        out
    }
}

/// The connection's writer thread: pop under the socket token, write with
/// patient bounded attempts, repeat. Only drains what the inline fast path
/// could not take — an empty queue parks it. Ends when the outbox dies
/// (socket error/stall) or the queue is drained and the last producer
/// handle has dropped.
fn writer_loop(mut stream: UnixStream, inner: &OutboxShared) {
    loop {
        let frame = {
            let mut state = inner.state.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                if state.dead.is_some() {
                    return;
                }
                // An inline producer holds the socket token: wait for it to
                // finish (it clears the flag and notifies) before touching
                // the socket — bytes from two writers must never interleave.
                if !state.writing {
                    if let Some(frame) = state.queue.pop_front() {
                        state.bytes -= frame.len();
                        state.writing = true;
                        inner.not_full.notify_all();
                        break frame;
                    }
                    if state.producers == 0 {
                        return;
                    }
                }
                state = inner
                    .not_empty
                    .wait(state)
                    .unwrap_or_else(|p| p.into_inner());
            }
        };

        let mut envelope = [0u8; 5];
        let (envelope_slice, head, tail): (&[u8], &[u8], &[u8]) = match &frame {
            OutFrame::Frame {
                message_type,
                head,
                tail,
            } => {
                let length = (head.len() + tail.len() + 1) as u32;
                envelope[..4].copy_from_slice(&length.to_be_bytes());
                envelope[4] = *message_type as u8;
                (&envelope, head, tail)
            }
            // Mid-frame remainder from a jammed inline write: raw bytes,
            // the envelope already went out.
            OutFrame::Remainder(bytes) => (&[], bytes, &[]),
        };
        let mut progress = FrameProgress::new(envelope_slice, head, tail);
        let mut last_progress = std::time::Instant::now();
        let result = loop {
            let before = progress.written;
            match progress.write_some(&mut stream, None) {
                Ok(true) => break Ok(()),
                Ok(false) => {
                    let now = std::time::Instant::now();
                    if progress.written > before {
                        last_progress = now;
                    } else if now.duration_since(last_progress) >= OUTBOX_STALL_TIMEOUT {
                        break Err(format!(
                            "socket write made no progress for {OUTBOX_STALL_TIMEOUT:?} — \
                             the host stopped draining the connection"
                        ));
                    }
                }
                Err(e) => break Err(format!("socket write failed: {e}")),
            }
        };

        let mut state = inner.state.lock().unwrap_or_else(|p| p.into_inner());
        state.writing = false;
        match result {
            Ok(()) => {
                // Wake an inline producer? None ever waits on the token —
                // they enqueue instead. Nothing to notify beyond capacity.
                drop(state);
            }
            Err(reason) => {
                inner.kill(&mut state, reason);
                return;
            }
        }
    }
}

/// Read only the version at the front of an `Authenticate` payload, so a peer
/// of another version is answered even when the rest of its layout differs.
pub fn parse_authenticate_version(payload: &[u8]) -> io::Result<String> {
    PayloadReader::new(payload)
        .read_string()
        .map_err(|e| invalid_unless_utf8(e, "payload too short for Authenticate"))
}

fn invalid_unless_utf8(e: io::Error, message: &str) -> io::Error {
    if e.kind() == io::ErrorKind::InvalidData {
        e
    } else {
        io::Error::new(io::ErrorKind::InvalidData, message.to_string())
    }
}

/// Parse the payload bytes of an `Authenticate` frame per
/// `docs/protocol.md` §5.1.
pub fn parse_authenticate_payload(payload: &[u8]) -> io::Result<AuthenticatePayload> {
    fn truncated(what: &'static str) -> impl Fn(io::Error) -> io::Error {
        move |e| invalid_unless_utf8(e, &format!("Authenticate payload truncated ({what})"))
    }
    let mut r = PayloadReader::new(payload);
    let version = r
        .read_string()
        .map_err(|e| invalid_unless_utf8(e, "payload too short for Authenticate"))?;
    let role = match r.read_u8().map_err(truncated("role"))? {
        0 => PeerRole::Node,
        1 => PeerRole::Supervisor,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown peer role {other}"),
            ))
        }
    };
    let incarnation = r.read_optional_u64().map_err(truncated("incarnation"))?;
    let probe_len = r.read_u32().map_err(truncated("probe"))? as usize;
    // The token's length must follow the probe.
    if probe_len.checked_add(4).is_none_or(|n| n > r.remaining()) {
        return Err(truncated("probe")(io::ErrorKind::UnexpectedEof.into()));
    }
    let probe = r.read_bytes(probe_len)?;

    let token_len = r.read_u32()? as usize;
    if token_len != iso4_core::wire::DESCRIPTOR_TOKEN_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "descriptor token must be exactly {} bytes, got {token_len}",
                iso4_core::wire::DESCRIPTOR_TOKEN_LEN
            ),
        ));
    }
    let descriptor_token = r
        .read_bytes(token_len)
        .map_err(truncated("descriptor token"))?;
    if r.remaining() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Authenticate payload has trailing bytes",
        ));
    }
    Ok(AuthenticatePayload {
        version,
        role,
        incarnation,
        probe,
        descriptor_token,
    })
}

/// Encode an `Authenticate` payload from structured fields — the inverse of
/// `parse_authenticate_payload`, used by tests.
#[cfg(test)]
pub fn encode_authenticate_payload(auth: &AuthenticatePayload) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&(auth.version.len() as u32).to_be_bytes());
    payload.extend_from_slice(auth.version.as_bytes());
    payload.push(auth.role as u8);
    match auth.incarnation {
        Some(n) => {
            payload.push(1);
            payload.extend_from_slice(&n.to_be_bytes());
        }
        None => payload.push(0),
    }
    payload.extend_from_slice(&(auth.probe.len() as u32).to_be_bytes());
    payload.extend_from_slice(&auth.probe);
    payload.extend_from_slice(&(auth.descriptor_token.len() as u32).to_be_bytes());
    payload.extend_from_slice(&auth.descriptor_token);
    payload
}

/// Encode a `Hello` payload — the handshake acknowledgement.
///
/// Layout: `u8 status`, `String version` (frozen front), `u64 childId`,
/// `u8 kind`, `Optional<String> key`, `u32 probeLength + probe bytes`,
/// `String message` (empty when `status = Ok`). See `docs/protocol.md` §5.1.
pub fn encode_hello_payload(
    status: HelloStatus,
    child: &ChildFacts,
    probe: &[u8],
    message: &str,
) -> Vec<u8> {
    let key_len = child.key.as_ref().map_or(0, |k| 4 + k.len());
    let mut payload = Vec::with_capacity(
        1 + 4 + VERSION.len() + 8 + 1 + 1 + key_len + 4 + probe.len() + 4 + message.len(),
    );
    payload.push(status as u8);
    payload.extend_from_slice(&(VERSION.len() as u32).to_be_bytes());
    payload.extend_from_slice(VERSION.as_bytes());
    payload.extend_from_slice(&child.id.to_be_bytes());
    payload.push(child.kind as u8);
    match &child.key {
        Some(key) => {
            payload.push(1);
            payload.extend_from_slice(&(key.len() as u32).to_be_bytes());
            payload.extend_from_slice(key.as_bytes());
        }
        None => payload.push(0),
    }
    payload.extend_from_slice(&(probe.len() as u32).to_be_bytes());
    payload.extend_from_slice(probe);
    payload.extend_from_slice(&(message.len() as u32).to_be_bytes());
    payload.extend_from_slice(message.as_bytes());
    payload
}

// ── Payload reader ────────────────────────────────────────────────────────────

/// Minimal cursor used for parsing fixed-format payloads.
/// Not exported — internal to this module.
struct PayloadReader<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> PayloadReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.offset
    }

    fn read_u8(&mut self) -> io::Result<u8> {
        if self.remaining() < 1 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "payload too short reading u8",
            ));
        }
        let b = self.data[self.offset];
        self.offset += 1;
        Ok(b)
    }

    fn read_u32(&mut self) -> io::Result<u32> {
        let Some(bytes) = self.data[self.offset..].first_chunk() else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "payload too short reading u32",
            ));
        };
        self.offset += 4;
        Ok(u32::from_be_bytes(*bytes))
    }

    /// Strict wire bool per §3: `0 = false`, `1 = true`, anything else is
    /// malformed.
    fn read_bool(&mut self) -> io::Result<bool> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid boolean byte: {other:#04x}"),
            )),
        }
    }

    /// Read the `u32` entry count that introduces a `List<…>` block and return
    /// it together with a vector already sized for that many entries.
    ///
    /// A count is a size, and a size read off the wire is a size the sender
    /// chose, so it gets two checks before any memory is asked for.
    ///
    /// First, it has to be a count this payload could actually back. Every
    /// list entry in this format costs at least one byte — a tag byte or a
    /// four-byte length prefix — so a count larger than `remaining()`
    /// describes a payload that cannot exist, and the sender is either broken
    /// or not speaking this protocol. That puts counts on the same footing as
    /// the length checks in `read_string` and `read_bytes` below, which have
    /// always validated before touching memory.
    ///
    /// Second, the reservation itself has to be allowed to fail. Sizing up
    /// front is the right shape — these lists are read once per run and one
    /// allocation beats growing through several — but `Vec::with_capacity`
    /// offers no way to decline: a request the allocator cannot serve reaches
    /// `handle_alloc_error`, which aborts, and `[profile.release]` sets
    /// `panic = "abort"`, so there is no unwinding to contain it either. A
    /// whole child process ending takes every run on every connection with
    /// it. `try_reserve_exact` is the same single allocation with an error
    /// path, so a count this machine cannot honour ends one connection with a
    /// log line instead.
    fn read_list<T>(&mut self, what: &str) -> io::Result<(usize, Vec<T>)> {
        let count = self.read_u32()? as usize;
        if count > self.remaining() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{what} count {count} exceeds the {} bytes remaining in the payload",
                    self.remaining()
                ),
            ));
        }
        let mut items = Vec::new();
        items.try_reserve_exact(count).map_err(|_| {
            io::Error::new(
                io::ErrorKind::OutOfMemory,
                format!("cannot reserve room for {count} {what} entries"),
            )
        })?;
        Ok((count, items))
    }

    fn read_string(&mut self) -> io::Result<String> {
        let len = self.read_u32()? as usize;
        if self.remaining() < len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "payload too short reading string body",
            ));
        }
        let bytes = &self.data[self.offset..self.offset + len];
        let s = String::from_utf8(bytes.to_vec()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "string payload is not valid UTF-8",
            )
        })?;
        self.offset += len;
        Ok(s)
    }

    fn read_bytes(&mut self, len: usize) -> io::Result<Vec<u8>> {
        if self.remaining() < len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "payload too short reading byte slice",
            ));
        }
        let out = self.data[self.offset..self.offset + len].to_vec();
        self.offset += len;
        Ok(out)
    }

    /// A prefix code hash: 16 raw bytes.
    #[expect(
        clippy::expect_used,
        reason = "read_bytes returns exactly the 16 bytes asked for"
    )]
    fn read_hash(&mut self) -> io::Result<[u8; 16]> {
        let bytes = self.read_bytes(16)?;
        Ok(bytes
            .try_into()
            .expect("read_bytes returns exactly 16 bytes"))
    }

    fn read_optional_string(&mut self) -> io::Result<Option<String>> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_string()?)),
            b => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid optional presence byte: {b:#04x}"),
            )),
        }
    }

    fn read_optional_u32(&mut self) -> io::Result<Option<u32>> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_u32()?)),
            b => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid optional presence byte: {b:#04x}"),
            )),
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "read_bytes returns exactly the 8 bytes asked for"
    )]
    fn read_optional_u64(&mut self) -> io::Result<Option<u64>> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => {
                let bytes = self.read_bytes(8)?;
                Ok(Some(u64::from_be_bytes(bytes.try_into().expect("8 bytes"))))
            }
            b => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid optional presence byte: {b:#04x}"),
            )),
        }
    }

    /// Read a `HeapLimits` block: `memoryMb`, `hardMemoryMb`, each
    /// `Optional<u32>`, resolved together so nothing downstream sees a
    /// half-decided cap. See `docs/protocol.md` §5.2.
    ///
    /// `band` is the caller's frame kind — see [`BandPolicy`].
    fn read_heap_limits(&mut self, band: BandPolicy) -> io::Result<HeapLimits> {
        let cap_mb = self.read_optional_u32()?.unwrap_or(DEFAULT_MEMORY_MB);
        let hard_override = self.read_optional_u32()?;
        let (soft_memory_mb, hard_memory_mb) = resolve_heap_lines(cap_mb, hard_override, band);
        Ok(HeapLimits {
            soft_memory_mb,
            hard_memory_mb,
        })
    }

    /// Read a `RunLimits` block: eight `Optional<u32>` fields, in wire
    /// order. Any field the client left absent is filled from the runtime
    /// default, so the returned struct is fully resolved. `cpuTimeMs` and
    /// `wallTimeMs` must be > 0; an explicit `0` in any other field disables
    /// that limit. See `docs/protocol.md` §5.2.
    fn read_run_limits(&mut self) -> io::Result<RunLimits> {
        let cpu_time_ms = self.read_optional_u32()?.unwrap_or(DEFAULT_CPU_TIME_MS);
        let wall_time_ms = self.read_optional_u32()?.unwrap_or(DEFAULT_WALL_TIME_MS);
        for (field, value) in [("cpuTimeMs", cpu_time_ms), ("wallTimeMs", wall_time_ms)] {
            if value == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("limits.{field} must be > 0"),
                ));
            }
        }
        let max_export_bytes = self
            .read_optional_u32()?
            .unwrap_or(DEFAULT_MAX_EXPORT_BYTES);
        let max_stdout_bytes = self
            .read_optional_u32()?
            .unwrap_or(DEFAULT_MAX_STDOUT_BYTES);
        let max_stderr_bytes = self
            .read_optional_u32()?
            .unwrap_or(DEFAULT_MAX_STDERR_BYTES);
        let max_bridge_call_bytes = self
            .read_optional_u32()?
            .unwrap_or(DEFAULT_MAX_BRIDGE_CALL_BYTES);
        let max_bridge_calls = self
            .read_optional_u32()?
            .unwrap_or(DEFAULT_MAX_BRIDGE_CALLS);
        let grace_ms = self.read_optional_u32()?.unwrap_or(DEFAULT_GRACE_MS);
        Ok(RunLimits {
            cpu_time_ms,
            wall_time_ms,
            max_export_bytes,
            max_stdout_bytes,
            max_stderr_bytes,
            max_bridge_call_bytes,
            max_bridge_calls,
            grace_ms,
        })
    }

    /// Read a value slot: `u32 byteLength` + V8 serialization blob. The bytes
    /// are carried as-is; materialising them needs an isolate, which this
    /// layer deliberately does not have (see `blob::deserialize_value`).
    fn read_value_blob(&mut self) -> io::Result<Vec<u8>> {
        let len = self.read_u32()? as usize;
        self.read_bytes(len)
    }

    /// Read the `List<GlobalDef>` block: a `u32` count followed by one tagged
    /// entry per global. Mirrors `writeGlobalDefs` in the TS codec (`ipc.ts`)
    /// and `docs/protocol.md` §5.2.
    fn read_global_defs(&mut self) -> io::Result<Vec<HostGlobalDef>> {
        let (count, mut defs) = self.read_list("global def")?;
        for _ in 0..count {
            let kind = self.read_u8()?;
            let name = self.read_string()?;
            let enumerable = self.read_bool()?;
            let def = match kind {
                0 => HostGlobalDef::Bridge { name, enumerable },
                1 => HostGlobalDef::StringExpr {
                    name,
                    expr: self.read_string()?,
                    enumerable,
                },
                2 => HostGlobalDef::Data {
                    name,
                    blob: self.read_value_blob()?,
                    enumerable,
                },
                3 => HostGlobalDef::Shim {
                    name,
                    shim: self.read_string()?,
                    handler_name: self.read_string()?,
                    enumerable,
                },
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unknown global def kind: {other:#04x}"),
                    ))
                }
            };
            defs.push(def);
        }
        Ok(defs)
    }

    /// Read one host-module shape node. Tags mirror `writeHostModuleNode` in
    /// the TS codec (`ipc.ts`) and `docs/protocol.md` §5.2:
    /// `0 = function`, `1 = data (value blob)`, `2 = object`.
    ///
    /// `depth` is the node's path length from the top-level export; the
    /// first node past `MAX_HOST_MODULE_DEPTH` is refused.
    fn read_host_module_node(&mut self, depth: usize) -> io::Result<HostModuleNode> {
        if depth > MAX_HOST_MODULE_DEPTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("host-module shape nests deeper than {MAX_HOST_MODULE_DEPTH} levels"),
            ));
        }
        match self.read_u8()? {
            0 => Ok(HostModuleNode::Function),
            1 => Ok(HostModuleNode::Data(self.read_value_blob()?)),
            2 => {
                let (count, mut entries) = self.read_list("host-module object entry")?;
                for _ in 0..count {
                    let key = self.read_string()?;
                    let node = self.read_host_module_node(depth + 1)?;
                    entries.push((key, node));
                }
                Ok(HostModuleNode::Object(entries))
            }
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown host-module node tag: {other:#04x}"),
            )),
        }
    }

    /// Read the `List<ImportBinding>` block of a `Run` / `Precompile` payload.
    fn read_import_bindings(&mut self) -> io::Result<Vec<ImportBinding>> {
        let (count, mut imports) = self.read_list("import binding")?;
        for _ in 0..count {
            let specifier = self.read_string()?;
            let module = match self.read_u8()? {
                0 => ImportModule::Source(self.read_string()?),
                1 => {
                    let (export_count, mut exports) = self.read_list("host-module export")?;
                    for _ in 0..export_count {
                        let name = self.read_string()?;
                        let node = self.read_host_module_node(1)?;
                        exports.push((name, node));
                    }
                    ImportModule::Host(exports)
                }
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unknown import binding kind: {other:#04x}"),
                    ))
                }
            };
            imports.push(ImportBinding { specifier, module });
        }
        Ok(imports)
    }

    /// Read the `List<ImportRebind>` block of a `PrefixRun` payload.
    fn read_import_rebinds(&mut self) -> io::Result<Vec<ImportRebind>> {
        let (count, mut rebinds) = self.read_list("import rebind")?;
        for _ in 0..count {
            let specifier = self.read_string()?;
            let (segments, mut path) = self.read_list("import rebind path segment")?;
            for _ in 0..segments {
                path.push(self.read_string()?);
            }
            rebinds.push(ImportRebind { specifier, path });
        }
        Ok(rebinds)
    }

    /// Read a `CallSpec`: `String exportPath` + a value blob holding the
    /// argument array.
    fn read_call(&mut self) -> io::Result<CallSpec> {
        Ok(CallSpec {
            export_path: self.read_string()?,
            args_blob: self.read_value_blob()?,
        })
    }

    /// `Optional<CallSpec>`: a presence byte, then a `CallSpec`.
    fn read_optional_call(&mut self) -> io::Result<Option<CallSpec>> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_call()?)),
            b => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid optional presence byte: {b:#04x}"),
            )),
        }
    }

    fn assert_done(&self) -> io::Result<()> {
        if self.remaining() != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} trailing bytes in payload", self.remaining()),
            ));
        }
        Ok(())
    }
}

// ── Payload parsers ──────────────────────────────────────────────────────────────

/// Parse the code + filename + heap fields that open a `RunRequest`.
fn parse_code_fields(
    r: &mut PayloadReader,
    band: BandPolicy,
) -> io::Result<(String, Option<String>, HeapLimits)> {
    let code = r.read_string()?;
    let filename = r.read_optional_string()?;
    let heap = r.read_heap_limits(band)?;
    Ok((code, filename, heap))
}

/// The longest key a frame or `--key` may carry, in UTF-8 bytes.
pub const MAX_KEY_BYTES: usize = 200;

/// Read an `Optional<String>` key; present means 1..=200 bytes.
fn read_key(r: &mut PayloadReader) -> io::Result<Option<String>> {
    let key = r.read_optional_string()?;
    if let Some(key) = &key {
        if key.is_empty() || key.len() > MAX_KEY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("key must be 1..={MAX_KEY_BYTES} bytes, got {}", key.len()),
            ));
        }
    }
    Ok(key)
}

/// Parse the payload bytes of a `Run` frame per `docs/protocol.md` §5.2:
/// the frame's key, then the request.
pub fn parse_run_payload(payload: &[u8]) -> io::Result<(Option<String>, RunRequest)> {
    let mut r = PayloadReader::new(payload);
    let run_id = r.read_u32()?;
    let key = read_key(&mut r)?;
    // A one-off gets a fresh isolate: strict cap, no band.
    let (code, filename, heap) = parse_code_fields(&mut r, BandPolicy::Strict)?;
    let limits = r.read_run_limits()?;
    let globals = r.read_global_defs()?;
    let imports = r.read_import_bindings()?;
    let call = r.read_optional_call()?;
    r.assert_done()?;
    Ok((
        key,
        RunRequest {
            run_id,
            code,
            filename,
            heap,
            limits,
            globals,
            imports,
            call,
        },
    ))
}

/// The prefix code hash: SHA-256 over the code + filename bytes, then the
/// globals + imports bytes, as encoded; the first 16 bytes. See `docs/protocol.md` §5.2.
pub fn prefix_hash(code_fields: &[u8], shape_fields: &[u8]) -> [u8; 16] {
    let digest = Sha256::new()
        .chain_update(code_fields)
        .chain_update(shape_fields)
        .finalize();
    let mut hash = [0; 16];
    hash.copy_from_slice(&digest[..16]);
    hash
}

/// The longest prefix id a `Precompile` may carry, in UTF-8 bytes.
pub const MAX_PREFIX_ID_BYTES: usize = 200;

/// Fully parsed `Precompile` frame payload per `docs/protocol.md` §5.2.
/// Same fields as `RunRequest` but without `run_id`.
#[derive(Debug)]
pub struct PrecompilePayload {
    /// Correlation id echoed on the `PrecompileResult` so the host matches
    /// replies by id, never by order (the run frames' leading-id pattern).
    pub request_id: u32,
    /// The host's code hash, checked against the bytes received.
    pub hash: [u8; 16],
    /// The host-chosen prefix id, 1..=200 bytes.
    pub id: String,
    /// Must equal the child's `--key`; not hashed.
    pub key: Option<String>,
    pub code: String,
    pub filename: Option<String>,
    /// The prefix's heap lines, applied to every run on it.
    pub heap: HeapLimits,
    pub globals: Vec<HostGlobalDef>,
    pub imports: Vec<ImportBinding>,
}

/// Parse the payload bytes of a `Precompile` frame per `docs/protocol.md` §5.2.
pub fn parse_precompile_payload(payload: &[u8]) -> io::Result<PrecompilePayload> {
    let mut r = PayloadReader::new(payload);
    let request_id = r.read_u32()?;
    let hash = r.read_hash()?;
    let id = r.read_string()?;
    if id.is_empty() || id.len() > MAX_PREFIX_ID_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "prefix id must be 1..={MAX_PREFIX_ID_BYTES} bytes, got {}",
                id.len()
            ),
        ));
    }
    let key = read_key(&mut r)?;
    let code_start = r.offset;
    let code = r.read_string()?;
    let filename = r.read_optional_string()?;
    let code_end = r.offset;
    // Managed: the prefix's instances are reused.
    let heap = r.read_heap_limits(BandPolicy::Managed)?;
    let shape_start = r.offset;
    let globals = r.read_global_defs()?;
    let imports = r.read_import_bindings()?;
    r.assert_done()?;
    if prefix_hash(&payload[code_start..code_end], &payload[shape_start..]) != hash {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "code hash does not match the payload",
        ));
    }
    Ok(PrecompilePayload {
        request_id,
        hash,
        id,
        key,
        code,
        filename,
        heap,
        globals,
        imports,
    })
}

/// Parse the payload bytes of a `PrefixRun` frame per `docs/protocol.md` §5.2.
pub fn parse_prefix_run_payload(payload: &[u8]) -> io::Result<PrefixRunRequest> {
    let mut r = PayloadReader::new(payload);
    let run_id = r.read_u32()?;
    let prefix_id = r.read_string()?;
    let hash = r.read_hash()?;
    let limits = r.read_run_limits()?;
    let globals = r.read_global_defs()?;
    let import_rebinds = r.read_import_rebinds()?;
    let call = r.read_call()?;
    r.assert_done()?;
    Ok(PrefixRunRequest {
        run_id,
        prefix_id,
        hash,
        limits,
        globals,
        import_rebinds,
        call,
    })
}

/// Parse the payload bytes of a `DisposePrefix` frame: `u32 requestId`,
/// then the `PrefixId`.
pub fn parse_dispose_prefix_payload(payload: &[u8]) -> io::Result<(u32, String)> {
    let mut r = PayloadReader::new(payload);
    let request_id = r.read_u32()?;
    let id = r.read_string()?;
    r.assert_done()?;
    Ok((request_id, id))
}

/// Parse the payload bytes of a `ListPrefixes` frame: `u32 requestId` only.
pub fn parse_list_prefixes_payload(payload: &[u8]) -> io::Result<u32> {
    let mut r = PayloadReader::new(payload);
    let request_id = r.read_u32()?;
    r.assert_done()?;
    Ok(request_id)
}

/// Parse the payload bytes of a `Terminate` frame:
/// `u32 runId, u8 mode` (`0` = soft — abandon at the run's next turn
/// boundary; `1` = hard — interrupt executing JS immediately, tainting the
/// instance when it lands mid-turn).
pub fn parse_terminate_payload(payload: &[u8]) -> io::Result<(u32, TerminateMode)> {
    let mut r = PayloadReader::new(payload);
    let run_id = r.read_u32()?;
    let mode = match r.read_u8()? {
        0 => TerminateMode::Soft,
        1 => TerminateMode::Hard,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown Terminate mode {other}"),
            ));
        }
    };
    r.assert_done()?;
    Ok((run_id, mode))
}

/// Convert a raw type byte into a known TS->Rust message type.
///
/// You can use this after `read_frame()` when reading from a host connection.
/// Unknown bytes should return `InvalidData`.
/// Parsed `StreamChunk` payload: `u32 runId, u32 streamId, Bytes data`.
pub struct StreamChunkPayload<'a> {
    pub stream_id: u32,
    pub data: &'a [u8],
}

/// Parse a `StreamChunk` frame payload (borrowing the chunk bytes).
pub fn parse_stream_chunk_payload(payload: &[u8]) -> io::Result<StreamChunkPayload<'_>> {
    let Some((head, data)) = payload.split_first_chunk::<12>() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "payload too short for StreamChunk",
        ));
    };
    // Bytes 0..4 are the run id, routed from the raw frame.
    let [_, _, _, _, s0, s1, s2, s3, l0, l1, l2, l3] = *head;
    let stream_id = u32::from_be_bytes([s0, s1, s2, s3]);
    let len = u32::from_be_bytes([l0, l1, l2, l3]);
    if len > STREAM_CHUNK_MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("stream chunk of {len} bytes exceeds the {STREAM_CHUNK_MAX_BYTES} cap"),
        ));
    }
    if data.len() != len as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "StreamChunk payload length mismatch",
        ));
    }
    Ok(StreamChunkPayload { stream_id, data })
}

/// Parsed `StreamEnd` payload: `u32 runId, u32 streamId, bool ok,
/// Optional<String> error` (present when `ok = false`).
pub struct StreamEndPayload {
    pub stream_id: u32,
    pub ok: bool,
    pub error: Option<String>,
}

/// Parse a `StreamEnd` frame payload.
pub fn parse_stream_end_payload(payload: &[u8]) -> io::Result<StreamEndPayload> {
    let mut r = PayloadReader::new(payload);
    r.read_u32()?; // run id, routed from the raw frame
    let stream_id = r.read_u32()?;
    let ok = r.read_bool()?;
    let error = if ok {
        None
    } else {
        match r.read_u8()? {
            0 => None,
            1 => Some(r.read_string()?),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid optional presence byte: {other:#04x}"),
                ))
            }
        }
    };
    r.assert_done()?;
    Ok(StreamEndPayload {
        stream_id,
        ok,
        error,
    })
}

/// Encode a `StreamPull` payload: `u32 runId, u32 streamId, u32 credit`.
pub fn encode_stream_pull_payload(run_id: u32, stream_id: u32, credit: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    out.extend_from_slice(&run_id.to_be_bytes());
    out.extend_from_slice(&stream_id.to_be_bytes());
    out.extend_from_slice(&credit.to_be_bytes());
    out
}

/// Encode a `StreamCancel` payload: `u32 runId, u32 streamId, String reason`.
pub fn encode_stream_cancel_payload(run_id: u32, stream_id: u32, reason: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + reason.len());
    out.extend_from_slice(&run_id.to_be_bytes());
    out.extend_from_slice(&stream_id.to_be_bytes());
    out.extend_from_slice(&(reason.len() as u32).to_be_bytes());
    out.extend_from_slice(reason.as_bytes());
    out
}

/// Encode a `StreamEnd` payload for an outbound stream:
/// `u32 runId, u32 streamId, bool ok, Optional<String> error`.
pub fn encode_stream_end_payload(run_id: u32, stream_id: u32, error: Option<&str>) -> Vec<u8> {
    let mut out = Vec::with_capacity(10 + error.map_or(0, |e| 5 + e.len()));
    out.extend_from_slice(&run_id.to_be_bytes());
    out.extend_from_slice(&stream_id.to_be_bytes());
    match error {
        None => out.push(1), // ok = true; no optional follows
        Some(message) => {
            out.push(0); // ok = false
            out.push(1); // optional present
            out.extend_from_slice(&(message.len() as u32).to_be_bytes());
            out.extend_from_slice(message.as_bytes());
        }
    }
    out
}

/// Parsed `StreamPull` payload (host-granted outbound credit):
/// `u32 runId, u32 streamId, u32 credit`.
pub struct StreamPullPayload {
    pub stream_id: u32,
    pub credit: u32,
}

/// Parse a `StreamPull` frame payload.
pub fn parse_stream_pull_payload(payload: &[u8]) -> io::Result<StreamPullPayload> {
    let mut r = PayloadReader::new(payload);
    r.read_u32()?; // run id, routed from the raw frame
    let stream_id = r.read_u32()?;
    let credit = r.read_u32()?;
    r.assert_done()?;
    Ok(StreamPullPayload { stream_id, credit })
}

/// Parsed `StreamCancel` payload (host cancelled an outbound stream):
/// `u32 runId, u32 streamId, String reason`.
pub struct StreamCancelPayload {
    pub stream_id: u32,
    pub reason: String,
}

/// Parse a `StreamCancel` frame payload.
pub fn parse_stream_cancel_payload(payload: &[u8]) -> io::Result<StreamCancelPayload> {
    let mut r = PayloadReader::new(payload);
    r.read_u32()?; // run id, routed from the raw frame
    let stream_id = r.read_u32()?;
    let reason = r.read_string()?;
    r.assert_done()?;
    Ok(StreamCancelPayload { stream_id, reason })
}

pub fn parse_ts_to_rust_message_type(byte: u8) -> io::Result<TsToRustMessageType> {
    match byte {
        0x01 => Ok(TsToRustMessageType::Authenticate),
        0x02 => Ok(TsToRustMessageType::Run),
        0x03 => Ok(TsToRustMessageType::Precompile),
        0x04 => Ok(TsToRustMessageType::PrefixRun),
        0x05 => Ok(TsToRustMessageType::DisposePrefix),
        0x06 => Ok(TsToRustMessageType::BridgeResponse),
        0x07 => Ok(TsToRustMessageType::Terminate),
        0x08 => Ok(TsToRustMessageType::Stats),
        0x09 => Ok(TsToRustMessageType::StreamChunk),
        0x0A => Ok(TsToRustMessageType::StreamEnd),
        0x0B => Ok(TsToRustMessageType::StreamPull),
        0x0C => Ok(TsToRustMessageType::StreamCancel),
        0x0D => Ok(TsToRustMessageType::Close),
        0x0E => Ok(TsToRustMessageType::ListPrefixes),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown TS->Rust message type: {byte:#04x}"),
        )),
    }
}

/// Convert a raw type byte into a known Rust->TS message type.
///
/// This is mainly useful in tests and when validating outbound message tables.
#[cfg(test)]
pub fn parse_rust_to_ts_message_type(byte: u8) -> io::Result<RustToTsMessageType> {
    match byte {
        0x01 => Ok(RustToTsMessageType::BridgeCall),
        0x02 => Ok(RustToTsMessageType::Result),
        0x03 => Ok(RustToTsMessageType::PrecompileResult),
        0x04 => Ok(RustToTsMessageType::Log),
        0x05 => Ok(RustToTsMessageType::Hello),
        0x06 => Ok(RustToTsMessageType::StatsResult),
        0x07 => Ok(RustToTsMessageType::RunComplete),
        0x08 => Ok(RustToTsMessageType::StreamPull),
        0x09 => Ok(RustToTsMessageType::StreamCancel),
        0x0A => Ok(RustToTsMessageType::StreamChunk),
        0x0B => Ok(RustToTsMessageType::StreamEnd),
        0x0C => Ok(RustToTsMessageType::DisposePrefixResult),
        0x0D => Ok(RustToTsMessageType::ListPrefixesResult),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown Rust->TS message type: {byte:#04x}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip_preserves_type_and_payload() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, 0x02, b"hello").unwrap();

        let frame = read_frame(&mut bytes.as_slice()).unwrap();

        assert_eq!(
            frame,
            Frame {
                message_type: 0x02,
                payload: b"hello".to_vec(),
            }
        );
    }

    #[test]
    fn authenticate_payload_roundtrip_preserves_version_probe_and_token() {
        let auth = AuthenticatePayload {
            version: VERSION.to_string(),
            role: PeerRole::Node,
            incarnation: None,
            probe: vec![0xff, 0x0f, 0x30],
            descriptor_token: vec![0xab; iso4_core::wire::DESCRIPTOR_TOKEN_LEN],
        };

        let payload = encode_authenticate_payload(&auth);
        let parsed = parse_authenticate_payload(&payload).unwrap();

        assert_eq!(parsed, auth);
    }

    #[test]
    fn authenticate_payload_rejects_trailing_bytes() {
        let auth = AuthenticatePayload {
            version: VERSION.to_string(),
            role: PeerRole::Node,
            incarnation: None,
            probe: vec![0xff, 0x0f, 0x30],
            descriptor_token: vec![0xab; iso4_core::wire::DESCRIPTOR_TOKEN_LEN],
        };
        let mut v = encode_authenticate_payload(&auth);
        v.extend_from_slice(b"extra");

        let err = parse_authenticate_payload(&v).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "Authenticate payload has trailing bytes");
    }

    #[test]
    fn authenticate_payload_rejects_truncated_probe() {
        // version, role, incarnation + a probe length that runs past the payload end.
        let mut v = Vec::new();
        push_string(&mut v, VERSION);
        v.push(PeerRole::Node as u8);
        v.push(0);
        push_u32(&mut v, 99);
        v.extend_from_slice(&[0xff, 0x0f]);

        let err = parse_authenticate_payload(&v).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "Authenticate payload truncated (probe)");
    }

    #[test]
    fn stream_chunk_payload_roundtrips_and_caps() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&7u32.to_be_bytes());
        payload.extend_from_slice(&3u32.to_be_bytes());
        payload.extend_from_slice(&4u32.to_be_bytes());
        payload.extend_from_slice(&[1, 2, 3, 4]);
        let chunk = parse_stream_chunk_payload(&payload).unwrap();
        assert_eq!((chunk.stream_id, chunk.data), (3, &[1u8, 2, 3, 4][..]));

        // Oversized chunk claim → malformed, before any allocation.
        let mut oversized = Vec::new();
        oversized.extend_from_slice(&7u32.to_be_bytes());
        oversized.extend_from_slice(&3u32.to_be_bytes());
        oversized.extend_from_slice(&(STREAM_CHUNK_MAX_BYTES + 1).to_be_bytes());
        assert!(parse_stream_chunk_payload(&oversized).is_err());

        // Length mismatch → malformed.
        let mut short = payload.clone();
        short.pop();
        assert!(parse_stream_chunk_payload(&short).is_err());
    }

    #[test]
    fn stream_end_payload_carries_the_error_only_on_failure() {
        let mut ok = Vec::new();
        ok.extend_from_slice(&7u32.to_be_bytes());
        ok.extend_from_slice(&3u32.to_be_bytes());
        ok.push(1); // ok
        let end = parse_stream_end_payload(&ok).unwrap();
        assert!(end.ok && end.error.is_none());

        let mut failed = Vec::new();
        failed.extend_from_slice(&7u32.to_be_bytes());
        failed.extend_from_slice(&3u32.to_be_bytes());
        failed.push(0); // ok = false
        failed.push(1); // error present
        push_string(&mut failed, "disk on fire");
        let end = parse_stream_end_payload(&failed).unwrap();
        assert_eq!(
            (end.ok, end.error.as_deref()),
            (false, Some("disk on fire"))
        );
    }

    #[test]
    fn stream_pull_and_cancel_encoders_match_the_documented_layout() {
        let pull = encode_stream_pull_payload(7, 3, 65536);
        assert_eq!(&pull[0..4], &7u32.to_be_bytes());
        assert_eq!(&pull[4..8], &3u32.to_be_bytes());
        assert_eq!(&pull[8..12], &65536u32.to_be_bytes());

        let cancel = encode_stream_cancel_payload(7, 3, "done");
        assert_eq!(&cancel[0..8], &pull[0..8]);
        assert_eq!(&cancel[8..12], &4u32.to_be_bytes());
        assert_eq!(&cancel[12..], b"done");
    }

    #[test]
    fn authenticate_payload_rejects_a_wrong_size_descriptor_token() {
        for wrong_len in [0usize, 8, 15, 17, 32] {
            let auth = AuthenticatePayload {
                version: VERSION.to_string(),
                role: PeerRole::Node,
                incarnation: None,
                probe: vec![0xff, 0x0f, 0x30],
                descriptor_token: vec![0xab; wrong_len],
            };
            let err = parse_authenticate_payload(&encode_authenticate_payload(&auth)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "len {wrong_len}");
            assert!(
                err.to_string().contains("descriptor token must be exactly"),
                "len {wrong_len}: {err}"
            );
        }
    }

    #[test]
    fn authenticate_payload_rejects_a_missing_descriptor_token() {
        // version, role, incarnation + probe, nothing after: the token is required.
        let mut v = Vec::new();
        push_string(&mut v, VERSION);
        v.push(PeerRole::Node as u8);
        v.push(0);
        push_u32(&mut v, 3);
        v.extend_from_slice(&[0xff, 0x0f, 0x30]);

        let err = parse_authenticate_payload(&v).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "Authenticate payload truncated (probe)");
    }

    #[test]
    fn authenticate_payload_roundtrips_the_supervisor_role() {
        let auth = AuthenticatePayload {
            version: VERSION.to_string(),
            role: PeerRole::Supervisor,
            incarnation: None,
            probe: vec![0x01],
            descriptor_token: vec![0xab; iso4_core::wire::DESCRIPTOR_TOKEN_LEN],
        };
        let payload = encode_authenticate_payload(&auth);
        let role_at = 4 + VERSION.len();
        assert_eq!(payload[role_at], 1, "role sits right after the version");
        assert_eq!(payload[role_at + 1], 0, "incarnation absent");
        assert_eq!(parse_authenticate_payload(&payload).unwrap(), auth);
    }

    #[test]
    fn authenticate_payload_roundtrips_an_incarnation_behind_the_role() {
        let auth = AuthenticatePayload {
            version: "1.2.3-next.4".to_string(),
            role: PeerRole::Supervisor,
            incarnation: Some(0x0102_0304_0506_0708),
            probe: vec![0x01],
            descriptor_token: vec![0xab; iso4_core::wire::DESCRIPTOR_TOKEN_LEN],
        };
        let payload = encode_authenticate_payload(&auth);
        assert_eq!(&payload[0..4], &12u32.to_be_bytes());
        assert_eq!(&payload[4..16], b"1.2.3-next.4");
        assert_eq!(payload[16], 1, "role");
        assert_eq!(payload[17], 1, "incarnation present");
        assert_eq!(&payload[18..26], &0x0102_0304_0506_0708u64.to_be_bytes());
        assert_eq!(parse_authenticate_payload(&payload).unwrap(), auth);
        assert_eq!(
            parse_authenticate_version(&payload).unwrap(),
            "1.2.3-next.4"
        );
    }

    #[test]
    fn authenticate_payload_rejects_a_bad_incarnation_presence_byte() {
        let mut v = Vec::new();
        push_string(&mut v, VERSION);
        v.push(PeerRole::Supervisor as u8);
        v.push(2);
        let err = parse_authenticate_payload(&v).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("presence byte"), "{err}");
    }

    #[test]
    fn authenticate_version_reads_only_the_front() {
        let mut v = Vec::new();
        push_string(&mut v, "9.9.9");
        v.extend_from_slice(&[0xee; 3]);
        assert_eq!(parse_authenticate_version(&v).unwrap(), "9.9.9");
        assert!(parse_authenticate_payload(&v).is_err());
    }

    #[test]
    fn authenticate_payload_rejects_an_unknown_role() {
        let mut v = encode_authenticate_payload(&AuthenticatePayload {
            version: VERSION.to_string(),
            role: PeerRole::Node,
            incarnation: None,
            probe: vec![0xff, 0x0f, 0x30],
            descriptor_token: vec![0xab; iso4_core::wire::DESCRIPTOR_TOKEN_LEN],
        });
        v[4 + VERSION.len()] = 2;
        let err = parse_authenticate_payload(&v).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "unknown peer role 2");
    }

    #[test]
    fn hello_payload_encodes_status_facts_probe_and_message() {
        let child = ChildFacts {
            id: 0x0102_0304_0506_0708,
            kind: ChildKind::Quarantine,
            key: Some("k1".to_string()),
        };
        let payload = encode_hello_payload(
            HelloStatus::V8FormatMismatch,
            &child,
            &[0xff, 0x0f, 0x30],
            "no",
        );
        assert_eq!(payload[0], HelloStatus::V8FormatMismatch as u8);
        assert_eq!(&payload[1..5], &(VERSION.len() as u32).to_be_bytes());
        assert_eq!(&payload[5..5 + VERSION.len()], VERSION.as_bytes());
        let payload = &payload[4 + VERSION.len()..];
        assert_eq!(&payload[1..9], &0x0102_0304_0506_0708u64.to_be_bytes());
        assert_eq!(payload[9], 3);
        assert_eq!(payload[10], 1);
        assert_eq!(&payload[11..15], &2u32.to_be_bytes());
        assert_eq!(&payload[15..17], b"k1");
        assert_eq!(&payload[17..21], &3u32.to_be_bytes());
        assert_eq!(&payload[21..24], &[0xff, 0x0f, 0x30]);
        assert_eq!(&payload[24..28], &2u32.to_be_bytes());
        assert_eq!(&payload[28..], b"no");
    }

    #[test]
    fn hello_payload_without_a_key_has_one_absent_byte() {
        let child = ChildFacts {
            id: 7,
            kind: ChildKind::None,
            key: None,
        };
        let payload = encode_hello_payload(HelloStatus::Ok, &child, &[0xff], "");
        assert_eq!(payload[0], 0);
        let payload = &payload[4 + VERSION.len()..];
        assert_eq!(&payload[1..9], &7u64.to_be_bytes());
        assert_eq!(&payload[9..11], &[0, 0], "kind none, key absent");
        assert_eq!(&payload[11..15], &1u32.to_be_bytes());
        assert_eq!(payload[15], 0xff);
        assert_eq!(&payload[16..], &0u32.to_be_bytes());
    }

    #[test]
    fn hello_byte_matches_protocol_spec() {
        assert_eq!(RustToTsMessageType::Hello as u8, 0x05);
        assert_eq!(
            parse_rust_to_ts_message_type(0x05).unwrap(),
            RustToTsMessageType::Hello
        );
    }

    #[test]
    fn read_frame_rejects_zero_length_body() {
        let err = read_frame(&mut [0, 0, 0, 0].as_slice()).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "frame length cannot be zero");
    }

    #[test]
    fn parse_authenticate_payload_rejects_short_payload() {
        let err = parse_authenticate_payload(&[0x00]).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "payload too short for Authenticate");
    }

    #[test]
    fn read_frame_rejects_frame_larger_than_limit() {
        let err = read_frame_with_limit(&mut [0, 0, 0, 2, 0x01, 0x02].as_slice(), 1).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "frame length 2 exceeds max frame length 1");
    }

    #[test]
    fn write_frame_rejects_frame_larger_than_limit() {
        let mut bytes = Vec::new();
        let err = write_frame_with_limit(&mut bytes, 0x01, &[0x02], 1).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(err.to_string(), "frame length 2 exceeds max frame length 1");
    }

    #[test]
    fn read_frame_reports_eof_between_frames_as_clean_close() {
        let err = read_frame(&mut [].as_slice()).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(err.to_string(), "connection closed");
    }

    #[test]
    fn read_frame_rejects_truncated_length_prefix() {
        let err = read_frame(&mut [0, 0].as_slice()).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            err.to_string(),
            "truncated frame: got 2 of 4 length-prefix bytes"
        );
    }

    #[test]
    fn read_frame_rejects_truncated_body() {
        let err = read_frame(&mut [0, 0, 0, 3, 0x01, 0x02].as_slice()).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "truncated frame: got 2 of 3 bytes");
    }

    #[test]
    fn read_ts_to_rust_frame_casts_to_typed_frame() {
        let mut bytes = Vec::new();
        write_ts_to_rust_frame(&mut bytes, TsToRustMessageType::Run, b"payload").unwrap();

        let frame = read_ts_to_rust_frame(&mut bytes.as_slice()).unwrap();

        assert_eq!(
            frame,
            TypedFrame {
                message_type: TsToRustMessageType::Run,
                payload: b"payload".to_vec(),
            }
        );
    }

    #[test]
    fn read_rust_to_ts_frame_casts_to_typed_frame() {
        let mut bytes = Vec::new();
        write_rust_to_ts_frame(&mut bytes, RustToTsMessageType::Result, b"payload").unwrap();

        let frame = read_rust_to_ts_frame(&mut bytes.as_slice()).unwrap();

        assert_eq!(
            frame,
            TypedFrame {
                message_type: RustToTsMessageType::Result,
                payload: b"payload".to_vec(),
            }
        );
    }

    #[test]
    fn read_ts_to_rust_frame_rejects_unknown_message_type() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, 0xff, b"payload").unwrap();

        let err = read_ts_to_rust_frame(&mut bytes.as_slice()).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "unknown TS->Rust message type: 0xff");
    }

    #[test]
    fn read_rust_to_ts_frame_rejects_unknown_message_type() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, 0xff, b"payload").unwrap();

        let err = read_rust_to_ts_frame(&mut bytes.as_slice()).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "unknown Rust->TS message type: 0xff");
    }

    #[test]
    fn result_byte_matches_protocol_spec() {
        // docs/protocol.md §2.2: Result = 0x02
        assert_eq!(RustToTsMessageType::Result as u8, 0x02);
    }

    #[test]
    fn precompile_result_byte_matches_protocol_spec() {
        assert_eq!(RustToTsMessageType::PrecompileResult as u8, 0x03);
    }

    #[test]
    fn dispose_prefix_result_byte_matches_protocol_spec() {
        assert_eq!(RustToTsMessageType::DisposePrefixResult as u8, 0x0C);
        assert_eq!(
            parse_rust_to_ts_message_type(0x0C).unwrap(),
            RustToTsMessageType::DisposePrefixResult
        );
    }

    #[test]
    fn parse_dispose_prefix_payload_reads_the_request_id_then_the_id() {
        let mut v = Vec::new();
        push_u32(&mut v, 7);
        push_string(&mut v, "p");
        assert_eq!(
            parse_dispose_prefix_payload(&v).unwrap(),
            (7, "p".to_string())
        );
        // The pre-answer layout (a bare id) no longer parses.
        let mut bare = Vec::new();
        push_string(&mut bare, "p");
        assert!(parse_dispose_prefix_payload(&bare).is_err());
    }

    #[test]
    fn list_prefixes_bytes_match_protocol_spec() {
        assert_eq!(TsToRustMessageType::ListPrefixes as u8, 0x0E);
        assert_eq!(
            parse_ts_to_rust_message_type(0x0E).unwrap(),
            TsToRustMessageType::ListPrefixes
        );
        assert_eq!(RustToTsMessageType::ListPrefixesResult as u8, 0x0D);
        assert_eq!(
            parse_rust_to_ts_message_type(0x0D).unwrap(),
            RustToTsMessageType::ListPrefixesResult
        );
    }

    #[test]
    fn parse_list_prefixes_payload_takes_the_request_id_only() {
        assert_eq!(parse_list_prefixes_payload(&[0, 0, 0, 7]).unwrap(), 7);
        assert!(parse_list_prefixes_payload(&[0, 0, 0, 7, 0]).is_err());
        assert!(parse_list_prefixes_payload(&[0, 0, 7]).is_err());
        assert!(parse_list_prefixes_payload(&[]).is_err());
    }

    #[test]
    fn log_byte_matches_protocol_spec() {
        assert_eq!(RustToTsMessageType::Log as u8, 0x04);
    }

    #[test]
    fn stats_bytes_match_protocol_spec() {
        // docs/protocol.md §2.1: Stats = 0x08; §2.2: StatsResult = 0x06
        assert_eq!(TsToRustMessageType::Stats as u8, 0x08);
        assert_eq!(RustToTsMessageType::StatsResult as u8, 0x06);
        assert!(matches!(
            parse_ts_to_rust_message_type(0x08),
            Ok(TsToRustMessageType::Stats)
        ));
        assert!(matches!(
            parse_rust_to_ts_message_type(0x06),
            Ok(RustToTsMessageType::StatsResult)
        ));
    }

    #[test]
    fn close_byte_matches_protocol_spec() {
        assert_eq!(TsToRustMessageType::Close as u8, 0x0D);
        assert!(matches!(
            parse_ts_to_rust_message_type(0x0D),
            Ok(TsToRustMessageType::Close)
        ));
    }

    // ── parse_run_payload ──────────────────────────────────────────────

    /// Build a minimal valid Run payload byte vector.
    fn encode_run_payload(run_id: u32, code: &str, filename: Option<&str>) -> Vec<u8> {
        let mut v = Vec::new();
        push_u32(&mut v, run_id);
        v.push(0); // key: absent
        push_string(&mut v, code);
        // filename: Optional<String>
        match filename {
            Some(f) => {
                v.push(1);
                push_string(&mut v, f);
            }
            None => {
                v.push(0);
            }
        }
        // HeapLimits + RunLimits, all absent → runtime defaults.
        push_absent_limits(&mut v);
        push_u32(&mut v, 0); // globals count
        push_u32(&mut v, 0); // imports count
        v.push(0); // call: absent
        v
    }

    fn push_u32(v: &mut Vec<u8>, n: u32) {
        v.extend_from_slice(&n.to_be_bytes());
    }

    fn push_optional_u32(v: &mut Vec<u8>, n: Option<u32>) {
        match n {
            Some(x) => {
                v.push(1);
                push_u32(v, x);
            }
            None => v.push(0),
        }
    }

    /// A `Run`'s absent `HeapLimits` (2) + `RunLimits` (8) fields.
    fn push_absent_limits(v: &mut Vec<u8>) {
        v.extend_from_slice(&[0u8; 10]);
    }

    /// A `PrefixRun`'s eight absent `RunLimits` fields.
    fn push_absent_run_limits(v: &mut Vec<u8>) {
        v.extend_from_slice(&[0u8; 8]);
    }

    fn push_string(v: &mut Vec<u8>, s: &str) {
        let b = s.as_bytes();
        push_u32(v, b.len() as u32);
        v.extend_from_slice(b);
    }

    #[test]
    fn parse_run_payload_minimal() {
        let bytes = encode_run_payload(1, "export default 42", None);
        let p = parse_run_payload(&bytes).unwrap().1;
        assert_eq!(p.run_id, 1);
        assert_eq!(p.code, "export default 42");
        assert!(p.filename.is_none());
        assert!(p.globals.is_empty());
        assert!(p.imports.is_empty());
    }

    #[test]
    fn parse_run_payload_with_filename() {
        let bytes = encode_run_payload(7, "export default 1", Some("agent.js"));
        let p = parse_run_payload(&bytes).unwrap().1;
        assert_eq!(p.run_id, 7);
        assert_eq!(p.filename.as_deref(), Some("agent.js"));
    }

    #[test]
    fn parse_run_payload_with_limits() {
        let mut v = Vec::new();
        push_u32(&mut v, 42); // run_id
        v.push(0); // key: absent
        push_string(&mut v, "code"); // code
        v.push(0); // no filename
        push_optional_u32(&mut v, Some(128)); // memory_mb
        push_optional_u32(&mut v, Some(192)); // hard_memory_mb: explicit
        push_optional_u32(&mut v, Some(5000)); // cpu_time_ms
        push_optional_u32(&mut v, Some(10000)); // wall_time_ms
        push_optional_u32(&mut v, Some(1024 * 1024)); // max_export_bytes
        push_optional_u32(&mut v, Some(512 * 1024)); // max_stdout_bytes
        push_optional_u32(&mut v, Some(512 * 1024)); // max_stderr_bytes
        push_optional_u32(&mut v, Some(64 * 1024)); // max_bridge_call_bytes
        push_optional_u32(&mut v, Some(1_000)); // max_bridge_calls
        push_optional_u32(&mut v, Some(5_000)); // grace_ms
        push_u32(&mut v, 0); // globals count
        push_u32(&mut v, 0); // imports count
        v.push(0); // call: absent

        let p = parse_run_payload(&v).unwrap().1;
        assert_eq!(p.run_id, 42);
        assert_eq!(
            p.heap.soft_memory_mb, 0,
            "a one-off is never reused: no soft line"
        );
        assert_eq!(
            p.heap.hard_memory_mb, 192,
            "explicit hard line is taken as given"
        );
        assert_eq!(p.limits.cpu_time_ms, 5000);
        assert_eq!(p.limits.wall_time_ms, 10000);
        assert_eq!(p.limits.max_bridge_calls, 1_000);
    }

    #[test]
    fn parse_run_payload_absent_limits_resolve_to_defaults() {
        // Every limit field absent → the runtime fills each from its
        // DEFAULT_* constant. This is the whole point of the optional wire
        // encoding: the client no longer ships the default numbers.
        let bytes = encode_run_payload(1, "export default 1", None);
        let p = parse_run_payload(&bytes).unwrap().1;
        assert_eq!(p.heap.soft_memory_mb, 0, "one-off: no soft line");
        assert_eq!(
            p.heap.hard_memory_mb, DEFAULT_MEMORY_MB,
            "a one-off gets no band — the default cap is what it dies at",
        );
        assert_eq!(p.limits.cpu_time_ms, DEFAULT_CPU_TIME_MS);
        assert_eq!(p.limits.wall_time_ms, DEFAULT_WALL_TIME_MS);
        assert_eq!(p.limits.max_export_bytes, DEFAULT_MAX_EXPORT_BYTES);
        assert_eq!(p.limits.max_stdout_bytes, DEFAULT_MAX_STDOUT_BYTES);
        assert_eq!(p.limits.max_stderr_bytes, DEFAULT_MAX_STDERR_BYTES);
        assert_eq!(
            p.limits.max_bridge_call_bytes,
            DEFAULT_MAX_BRIDGE_CALL_BYTES
        );
        assert_eq!(p.limits.max_bridge_calls, DEFAULT_MAX_BRIDGE_CALLS);
    }

    /// Shared with `ipc.test.ts`: the same Precompile bytes, the same hash.
    const PRECOMPILE_VECTOR: &str = "000000019c0151069957142d7b202a45e999faaa000000017000000000106578706f72742064656661756c7420310100000004612e6a73010000004000000000010100000006616e737765720100000002343200000001000000056c69623a7800000000126578706f727420636f6e73742078203d2031";
    const PRECOMPILE_VECTOR_HASH: &str = "9c0151069957142d7b202a45e999faaa";

    fn from_hex(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn parse_precompile_payload_checks_the_shared_hash_vector() {
        let p = parse_precompile_payload(&from_hex(PRECOMPILE_VECTOR)).unwrap();
        assert_eq!(p.hash.to_vec(), from_hex(PRECOMPILE_VECTOR_HASH));
        assert_eq!(p.id, "p");
        assert_eq!(p.key, None);
        assert_eq!(p.code, "export default 1");
        assert_eq!(p.filename.as_deref(), Some("a.js"));
        assert_eq!(p.globals.len(), 1);
        assert_eq!(p.imports.len(), 1);
    }

    #[test]
    fn parse_precompile_payload_rejects_a_hash_mismatch() {
        let bytes = from_hex(PRECOMPILE_VECTOR);
        // Byte 4 is in the hash, 24 in the id, 30 in the code, 59 in the heap block.
        for (at, rejected) in [(4, true), (24, false), (30, true), (59, false)] {
            let mut v = bytes.clone();
            v[at] ^= 1;
            let result = parse_precompile_payload(&v);
            assert_eq!(result.is_err(), rejected, "byte {at}");
            if let Err(e) = result {
                assert_eq!(e.kind(), io::ErrorKind::InvalidData);
                assert!(e.to_string().contains("code hash"), "unexpected: {e}");
            }
        }
    }

    /// A `Precompile` of code "1" with no filename, heap or shape under `id`.
    fn precompile_with_id(id: &str) -> Vec<u8> {
        precompile_with_key(id, None)
    }

    /// As [`precompile_with_id`], with `key` as raw bytes after the id.
    fn precompile_with_key(id: &str, key: Option<&[u8]>) -> Vec<u8> {
        let mut code_fields = Vec::new();
        push_string(&mut code_fields, "1"); // code
        code_fields.push(0); // no filename
        let shape_fields = [0u8; 8]; // globals count, imports count
        let mut v = Vec::new();
        push_u32(&mut v, 1); // request_id
        v.extend_from_slice(&prefix_hash(&code_fields, &shape_fields));
        push_string(&mut v, id);
        push_raw_key(&mut v, key);
        v.extend_from_slice(&code_fields);
        v.extend_from_slice(&[0u8; 2]); // heap: memory_mb, hard_memory_mb absent
        v.extend_from_slice(&shape_fields);
        v
    }

    #[test]
    fn parse_precompile_payload_takes_ids_of_1_to_200_bytes() {
        for id in ["x", &"é".repeat(100), "line\nbreak"] {
            assert_eq!(
                parse_precompile_payload(&precompile_with_id(id))
                    .unwrap()
                    .id,
                id
            );
        }
        for id in ["", &"x".repeat(201), &"é".repeat(101)] {
            let e = parse_precompile_payload(&precompile_with_id(id)).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData);
            assert!(e.to_string().contains("prefix id"), "unexpected: {e}");
        }
    }

    /// An `Optional<String>` key written as raw bytes, so tests can send bad UTF-8.
    fn push_raw_key(v: &mut Vec<u8>, key: Option<&[u8]>) {
        match key {
            Some(k) => {
                v.push(1);
                push_u32(v, k.len() as u32);
                v.extend_from_slice(k);
            }
            None => v.push(0),
        }
    }

    /// A minimal `Run` with `key` right after the run id.
    fn run_with_key(key: Option<&[u8]>) -> Vec<u8> {
        let mut v = Vec::new();
        push_u32(&mut v, 5); // run_id
        push_raw_key(&mut v, key);
        push_string(&mut v, "1"); // code
        v.push(0); // no filename
        push_absent_limits(&mut v);
        push_u32(&mut v, 0); // globals count
        push_u32(&mut v, 0); // imports count
        v.push(0); // call: absent
        v
    }

    #[test]
    fn both_frames_take_an_absent_key_or_one_of_1_to_200_bytes() {
        let max = "k".repeat(MAX_KEY_BYTES);
        for key in [None, Some("a"), Some("a b\"c\n"), Some(max.as_str())] {
            let raw = key.map(str::as_bytes);
            let (run_key, run) = parse_run_payload(&run_with_key(raw)).unwrap();
            assert_eq!((run_key.as_deref(), run.run_id), (key, 5));
            let pre = parse_precompile_payload(&precompile_with_key("p", raw)).unwrap();
            assert_eq!((pre.key.as_deref(), pre.id.as_str()), (key, "p"));
        }
    }

    #[test]
    fn both_frames_reject_an_empty_long_or_non_utf8_key() {
        let long = "k".repeat(MAX_KEY_BYTES + 1);
        let bad: [(&[u8], &str); 3] = [
            (b"", "key must be"),
            (long.as_bytes(), "key must be"),
            (&[0x66, 0xff], "not valid UTF-8"),
        ];
        for (key, text) in bad {
            for e in [
                parse_run_payload(&run_with_key(Some(key))).unwrap_err(),
                parse_precompile_payload(&precompile_with_key("p", Some(key))).unwrap_err(),
            ] {
                assert_eq!(e.kind(), io::ErrorKind::InvalidData);
                assert!(e.to_string().contains(text), "unexpected: {e}");
            }
        }
    }

    #[test]
    fn a_prefix_gets_the_band_a_one_off_does_not() {
        // Same absent heap block on both frame kinds — only the frame kind
        // differs, and with it whether an absent hard override earns a band.
        let prefix = parse_precompile_payload(&precompile_with_id("p")).unwrap();
        assert_eq!(prefix.heap.soft_memory_mb, DEFAULT_MEMORY_MB);
        assert_eq!(
            prefix.heap.hard_memory_mb,
            DEFAULT_MEMORY_MB + iso4_types::heap_band_mb(DEFAULT_MEMORY_MB),
            "a reused instance is retired at the cap and terminates above it",
        );

        let oneoff = parse_run_payload(&encode_run_payload(1, "1", None))
            .unwrap()
            .1;
        assert_eq!(oneoff.heap.soft_memory_mb, 0);
        assert_eq!(
            oneoff.heap.hard_memory_mb, DEFAULT_MEMORY_MB,
            "a fresh isolate dies at the cap it was given",
        );
    }

    #[test]
    fn an_explicit_hard_line_is_taken_as_given_on_either_frame_kind() {
        for band in [BandPolicy::Managed, BandPolicy::Strict] {
            assert_eq!(
                resolve_heap_lines(0, Some(96), band),
                (0, 96),
                "hard-only cap: one line, no retirement"
            );
            assert_eq!(
                resolve_heap_lines(64, Some(0), band),
                (0, 0),
                "uncapped leaves no line to enforce"
            );
        }
        assert_eq!(
            resolve_heap_lines(64, Some(256), BandPolicy::Managed),
            (64, 256),
            "both lines as given"
        );
        assert_eq!(
            resolve_heap_lines(64, Some(256), BandPolicy::Strict),
            (0, 256),
            "a one-off keeps the ceiling and drops the inert soft line"
        );
    }

    #[test]
    fn parse_run_payload_explicit_zero_limit_disables_not_defaults() {
        // An explicit 0 must survive as 0 (limit disabled), NOT be replaced by
        // the default — the client uses 0 to opt out of a cap.
        let mut v = Vec::new();
        push_u32(&mut v, 1); // run_id
        v.push(0); // key: absent
        push_string(&mut v, "x"); // code
        v.push(0); // no filename
        push_optional_u32(&mut v, Some(0)); // memory_mb: explicitly unlimited
        push_optional_u32(&mut v, None); // hard_memory_mb: managed
        push_optional_u32(&mut v, None); // cpu_time_ms: default
        push_optional_u32(&mut v, None); // wall_time_ms
        push_optional_u32(&mut v, None); // max_export_bytes
        push_optional_u32(&mut v, None); // max_stdout_bytes
        push_optional_u32(&mut v, None); // max_stderr_bytes
        push_optional_u32(&mut v, None); // max_bridge_call_bytes
        push_optional_u32(&mut v, Some(0)); // max_bridge_calls: explicitly unlimited
        push_optional_u32(&mut v, Some(0)); // grace_ms: epilogue explicitly off
        push_u32(&mut v, 0); // globals count
        push_u32(&mut v, 0); // imports count
        v.push(0); // call: absent

        let p = parse_run_payload(&v).unwrap().1;
        assert_eq!(p.heap.soft_memory_mb, 0);
        assert_eq!(
            p.heap.hard_memory_mb, 0,
            "uncapped stays uncapped — no band"
        );
        assert_eq!(p.limits.max_bridge_calls, 0);
        // Untouched fields still resolve to their defaults.
        assert_eq!(p.limits.cpu_time_ms, DEFAULT_CPU_TIME_MS);
    }

    #[test]
    fn parse_run_payload_rejects_a_zero_cpu_or_wall_limit() {
        for (field, cpu, wall) in [("cpuTimeMs", Some(0), None), ("wallTimeMs", None, Some(0))] {
            let mut v = Vec::new();
            push_u32(&mut v, 1); // run_id
            v.push(0); // key: absent
            push_string(&mut v, "x"); // code
            v.push(0); // no filename
            push_optional_u32(&mut v, None); // memory_mb
            push_optional_u32(&mut v, None); // hard_memory_mb
            push_optional_u32(&mut v, cpu); // cpu_time_ms
            push_optional_u32(&mut v, wall); // wall_time_ms
            for _ in 0..6 {
                push_optional_u32(&mut v, None); // the other six limits
            }
            push_u32(&mut v, 0); // globals count
            push_u32(&mut v, 0); // imports count
            v.push(0); // call: absent

            let e = parse_run_payload(&v).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData);
            assert_eq!(e.to_string(), format!("limits.{field} must be > 0"));
        }
    }

    #[test]
    fn parse_run_payload_with_globals() {
        let mut v = Vec::new();
        push_u32(&mut v, 1); // run_id
        v.push(0); // key: absent
        push_string(&mut v, "x"); // code
        v.push(0); // no filename
        push_absent_limits(&mut v); // limits (all absent → defaults)
        push_u32(&mut v, 2); // 2 globals
        v.push(0); // kind: bridge
        push_string(&mut v, "fetch");
        v.push(1); // enumerable
        v.push(0); // kind: bridge
        push_string(&mut v, "myTool");
        v.push(1); // enumerable
        push_u32(&mut v, 0); // 0 imports
        v.push(0); // call: absent

        let p = parse_run_payload(&v).unwrap().1;
        assert_eq!(p.globals.len(), 2);
        assert_eq!(p.globals[0].bridge_stub_name(), Some("fetch"));
        assert_eq!(p.globals[1].bridge_stub_name(), Some("myTool"));
    }

    #[test]
    fn parse_run_payload_with_all_global_kinds() {
        let mut v = Vec::new();
        push_u32(&mut v, 1); // run_id
        v.push(0); // key: absent
        push_string(&mut v, "x"); // code
        v.push(0); // no filename
        push_absent_limits(&mut v); // limits
        push_u32(&mut v, 4); // 4 globals
                             // bridge (enumerable)
        v.push(0);
        push_string(&mut v, "fetch");
        v.push(1); // enumerable
                   // string expr (non-enumerable — the flag parses on every kind)
        v.push(1);
        push_string(&mut v, "PI");
        v.push(0); // enumerable = false
        push_string(&mut v, "3.14159");
        // data: a value slot — u32 length + V8 serialization blob. The parser
        // carries the bytes verbatim (materialising them needs an isolate).
        v.push(2);
        push_string(&mut v, "flag");
        v.push(1); // enumerable
        push_u32(&mut v, 3);
        v.extend_from_slice(&[0xff, 0x0f, 0x54]);
        // shim
        v.push(3);
        push_string(&mut v, "wrapped");
        v.push(1); // enumerable
        push_string(&mut v, "(r) => r");
        push_string(&mut v, "__iso4_wrapped_h");
        push_u32(&mut v, 0); // 0 imports
        v.push(0); // call: absent

        let p = parse_run_payload(&v).unwrap().1;
        assert_eq!(p.globals.len(), 4);
        assert!(matches!(&p.globals[0], HostGlobalDef::Bridge { name, .. } if name == "fetch"));
        assert!(
            matches!(&p.globals[1], HostGlobalDef::StringExpr { name, expr, .. } if name == "PI" && expr == "3.14159")
        );
        assert!(p.globals[0].enumerable());
        assert!(!p.globals[1].enumerable());
        assert!(
            matches!(&p.globals[2], HostGlobalDef::Data { name, blob, .. } if name == "flag" && blob == &[0xff, 0x0f, 0x54])
        );
        assert!(matches!(
            &p.globals[3],
            HostGlobalDef::Shim { name, shim, handler_name, .. }
                if name == "wrapped" && shim == "(r) => r" && handler_name == "__iso4_wrapped_h"
        ));
        // Only bridge + shim install a stub.
        assert_eq!(p.globals[0].bridge_stub_name(), Some("fetch"));
        assert_eq!(p.globals[1].bridge_stub_name(), None);
        assert_eq!(p.globals[2].bridge_stub_name(), None);
        assert_eq!(p.globals[3].bridge_stub_name(), Some("__iso4_wrapped_h"));
    }

    #[test]
    fn parse_run_payload_with_one_source_import() {
        let mut v = Vec::new();
        push_u32(&mut v, 1); // run_id
        v.push(0); // key: absent
        push_string(&mut v, "code"); // code
        v.push(0); // no filename
        push_absent_limits(&mut v); // limits
        push_u32(&mut v, 0); // globals count
        push_u32(&mut v, 1); // 1 import
        push_string(&mut v, "lib:math"); // specifier
        v.push(0); // kind: source
        push_string(&mut v, "export const add = (a, b) => a + b");
        v.push(0); // call: absent

        let p = parse_run_payload(&v).unwrap().1;
        assert_eq!(p.imports.len(), 1);
        assert_eq!(p.imports[0].specifier, "lib:math");
        assert!(matches!(
            &p.imports[0].module,
            ImportModule::Source(src) if src == "export const add = (a, b) => a + b"
        ));
    }

    #[test]
    fn parse_run_payload_with_multiple_source_imports() {
        let mut v = Vec::new();
        push_u32(&mut v, 1);
        v.push(0); // key: absent
        push_string(&mut v, "code");
        v.push(0); // no filename
        push_absent_limits(&mut v); // limits
        push_u32(&mut v, 0); // globals count
        push_u32(&mut v, 2); // 2 imports
        push_string(&mut v, "lib:a");
        v.push(0); // kind: source
        push_string(&mut v, "export const a = 1");
        push_string(&mut v, "lib:b");
        v.push(0); // kind: source
        push_string(&mut v, "export const b = 2");
        v.push(0); // call: absent

        let p = parse_run_payload(&v).unwrap().1;
        assert_eq!(p.imports.len(), 2);
        assert_eq!(p.imports[0].specifier, "lib:a");
        assert!(matches!(
            &p.imports[0].module,
            ImportModule::Source(src) if src == "export const a = 1"
        ));
        assert_eq!(p.imports[1].specifier, "lib:b");
        assert!(matches!(
            &p.imports[1].module,
            ImportModule::Source(src) if src == "export const b = 2"
        ));
    }

    #[test]
    fn parse_run_payload_with_host_import_tree() {
        let mut v = Vec::new();
        push_u32(&mut v, 1); // run_id
        v.push(0); // key: absent
        push_string(&mut v, "code");
        v.push(0); // no filename
        push_absent_limits(&mut v);
        push_u32(&mut v, 0); // globals count
        push_u32(&mut v, 1); // 1 import
        push_string(&mut v, "tools:search");
        v.push(1); // kind: host
        push_u32(&mut v, 3); // 3 top-level exports
                             // "query": function leaf
        push_string(&mut v, "query");
        v.push(0);
        // "config": data leaf — u32 length + V8 serialization blob.
        push_string(&mut v, "config");
        v.push(1);
        push_u32(&mut v, 3);
        v.extend_from_slice(&[0xff, 0x0f, 0x54]);
        // "nested": object with one function leaf "inner"
        push_string(&mut v, "nested");
        v.push(2);
        push_u32(&mut v, 1);
        push_string(&mut v, "inner");
        v.push(0);
        v.push(0); // call: absent

        let p = parse_run_payload(&v).unwrap().1;
        assert_eq!(p.imports.len(), 1);
        assert_eq!(p.imports[0].specifier, "tools:search");
        let ImportModule::Host(exports) = &p.imports[0].module else {
            panic!("expected host module");
        };
        assert_eq!(exports.len(), 3);
        assert_eq!(exports[0].0, "query");
        assert!(matches!(exports[0].1, HostModuleNode::Function));
        assert_eq!(exports[1].0, "config");
        assert!(matches!(&exports[1].1, HostModuleNode::Data(blob) if blob == &[0xff, 0x0f, 0x54]));
        assert_eq!(exports[2].0, "nested");
        let HostModuleNode::Object(entries) = &exports[2].1 else {
            panic!("expected object node");
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "inner");
        assert!(matches!(entries[0].1, HostModuleNode::Function));
    }

    /// `Run` payload with one host import whose single export chain nests a
    /// function leaf at path length `depth` (`c.c.….leaf`).
    fn run_payload_with_host_shape_of_depth(depth: usize) -> Vec<u8> {
        let mut v = Vec::new();
        push_u32(&mut v, 1); // run_id
        v.push(0); // key: absent
        push_string(&mut v, "code");
        v.push(0); // no filename
        push_absent_limits(&mut v);
        push_u32(&mut v, 0); // globals count
        push_u32(&mut v, 1); // 1 import
        push_string(&mut v, "host:deep");
        v.push(1); // kind: host
        push_u32(&mut v, 1); // 1 top-level export
        for _ in 1..depth {
            push_string(&mut v, "c");
            v.push(2); // object
            push_u32(&mut v, 1);
        }
        push_string(&mut v, "leaf");
        v.push(0); // function leaf
        v.push(0); // call: absent
        v
    }

    #[test]
    fn parse_run_payload_accepts_host_shape_at_the_depth_limit() {
        let p = parse_run_payload(&run_payload_with_host_shape_of_depth(MAX_HOST_MODULE_DEPTH))
            .unwrap()
            .1;
        let ImportModule::Host(exports) = &p.imports[0].module else {
            panic!("expected host module");
        };
        let mut node = &exports[0].1;
        let mut depth = 1;
        while let HostModuleNode::Object(entries) = node {
            node = &entries[0].1;
            depth += 1;
        }
        assert!(matches!(node, HostModuleNode::Function));
        assert_eq!(depth, MAX_HOST_MODULE_DEPTH);
    }

    #[test]
    fn parse_run_payload_rejects_host_shape_past_the_depth_limit() {
        let err = parse_run_payload(&run_payload_with_host_shape_of_depth(
            MAX_HOST_MODULE_DEPTH + 1,
        ))
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("nests deeper than 64 levels"),
            "{err}"
        );
    }

    #[test]
    fn parse_run_payload_rejects_a_host_shape_too_deep_for_the_stack() {
        // Would overflow the thread stack if decoded; must fail cleanly instead.
        let err = parse_run_payload(&run_payload_with_host_shape_of_depth(100_000)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn parse_run_payload_rejects_unknown_import_kind() {
        let mut v = Vec::new();
        push_u32(&mut v, 1);
        v.push(0); // key: absent
        push_string(&mut v, "code");
        v.push(0); // no filename
        push_absent_limits(&mut v);
        push_u32(&mut v, 0); // globals count
        push_u32(&mut v, 1); // 1 import
        push_string(&mut v, "lib:x");
        v.push(9); // bogus kind

        assert_eq!(
            parse_run_payload(&v).unwrap_err().kind(),
            io::ErrorKind::InvalidData,
        );
    }

    // ── List entry counts vs. the bytes actually present ───────────────
    //
    // A `List<…>` count is a size chosen by the sender, and the readers used
    // to hand it straight to `Vec::with_capacity`, which has no error path: a
    // request the allocator cannot serve aborts the process, and with
    // `panic = "abort"` in the release profile nothing contains that. These
    // cover the first of the two checks in `read_list` — a count is now
    // compared against the bytes left in the payload, so one that no payload
    // this size could back is rejected as malformed data before any memory is
    // asked for. Note the assertions are on
    // `InvalidData` specifically: an unchecked reader still fails these
    // payloads, but with `UnexpectedEof` from the middle of the entry loop,
    // which is the wrong answer for a length field that was wrong up front.

    #[test]
    fn parse_run_payload_rejects_global_def_count_past_payload_end() {
        let mut v = Vec::new();
        push_u32(&mut v, 1); // run_id
        v.push(0); // key: absent
        push_string(&mut v, "x"); // code
        v.push(0); // no filename
        push_absent_limits(&mut v);
        push_u32(&mut v, 1000); // claims 1000 globals, supplies none

        let err = parse_run_payload(&v).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("global def count 1000 exceeds"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn parse_run_payload_rejects_import_binding_count_past_payload_end() {
        let mut v = Vec::new();
        push_u32(&mut v, 1); // run_id
        v.push(0); // key: absent
        push_string(&mut v, "x"); // code
        v.push(0); // no filename
        push_absent_limits(&mut v);
        push_u32(&mut v, 0); // globals count
        push_u32(&mut v, u32::MAX); // claims every import there could be

        let err = parse_run_payload(&v).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("import binding count"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn parse_run_payload_rejects_host_module_export_count_past_payload_end() {
        let mut v = Vec::new();
        push_u32(&mut v, 1); // run_id
        v.push(0); // key: absent
        push_string(&mut v, "code");
        v.push(0); // no filename
        push_absent_limits(&mut v);
        push_u32(&mut v, 0); // globals count
        push_u32(&mut v, 1); // 1 import
        push_string(&mut v, "tools:search");
        v.push(1); // kind: host
        push_u32(&mut v, u32::MAX); // claims every export there could be

        let err = parse_run_payload(&v).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("host-module export count"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn parse_run_payload_rejects_host_module_object_entry_count_past_payload_end() {
        let mut v = Vec::new();
        push_u32(&mut v, 1); // run_id
        v.push(0); // key: absent
        push_string(&mut v, "code");
        v.push(0); // no filename
        push_absent_limits(&mut v);
        push_u32(&mut v, 0); // globals count
        push_u32(&mut v, 1); // 1 import
        push_string(&mut v, "tools:search");
        v.push(1); // kind: host
        push_u32(&mut v, 1); // 1 top-level export
        push_string(&mut v, "nested");
        v.push(2); // node: object
        push_u32(&mut v, 1000); // claims 1000 entries, supplies none

        let err = parse_run_payload(&v).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string()
                .contains("host-module object entry count 1000 exceeds"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn parse_prefix_run_payload_rejects_import_rebind_count_past_payload_end() {
        let mut v = Vec::new();
        push_u32(&mut v, 3); // run_id
        push_string(&mut v, "prefix-0"); // prefix_id
        v.extend_from_slice(&[7; 16]); // hash
        push_absent_run_limits(&mut v);
        push_u32(&mut v, 0); // globals count
        push_u32(&mut v, u32::MAX); // claims every rebind there could be

        let err = parse_prefix_run_payload(&v).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("import rebind count"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn parse_prefix_run_payload_reads_import_rebinds() {
        let mut v = Vec::new();
        push_u32(&mut v, 3); // run_id
        push_string(&mut v, "prefix-0"); // prefix_id
        v.extend_from_slice(&[7; 16]); // hash
        push_absent_run_limits(&mut v);
        push_u32(&mut v, 0); // globals count
        push_u32(&mut v, 2); // 2 rebinds
        push_string(&mut v, "tools:search");
        push_u32(&mut v, 1);
        push_string(&mut v, "query");
        push_string(&mut v, "tools:search");
        push_u32(&mut v, 2);
        push_string(&mut v, "a.b");
        push_string(&mut v, "inner");
        push_string(&mut v, "handler"); // call: export path
        push_u32(&mut v, 3); // argsBlob: value slot
        v.extend_from_slice(&[0xff, 0x0f, 0x41]);

        let p = parse_prefix_run_payload(&v).unwrap();
        assert_eq!(p.call.export_path, "handler");
        assert_eq!(p.import_rebinds.len(), 2);
        assert_eq!(p.import_rebinds[0].specifier, "tools:search");
        assert_eq!(p.import_rebinds[0].path, ["query"]);
        assert_eq!(p.import_rebinds[1].path, ["a.b", "inner"]);
    }

    #[test]
    fn parse_run_payload_with_call() {
        let mut v = encode_run_payload(9, "export default { fetch() {} }", None);
        v.pop(); // replace the absent-call byte
        v.push(1); // call: present
        push_string(&mut v, "default.fetch"); // exportPath
        push_u32(&mut v, 3); // argsBlob: value slot
        v.extend_from_slice(&[0xff, 0x0f, 0x41]);

        let p = parse_run_payload(&v).unwrap().1;
        let call = p.call.expect("call spec");
        assert_eq!(call.export_path, "default.fetch");
        assert_eq!(call.args_blob, vec![0xff, 0x0f, 0x41]);
    }

    /// Build a minimal valid PrefixRun payload calling `export_path`.
    fn encode_prefix_run_payload(export_path: &str) -> Vec<u8> {
        let mut v = Vec::new();
        push_u32(&mut v, 1); // run_id
        push_string(&mut v, "prefix-0"); // prefix_id
        v.extend_from_slice(&[7; 16]); // hash
        push_absent_run_limits(&mut v);
        push_u32(&mut v, 0); // globals count
        push_u32(&mut v, 0); // rebinds count
        push_string(&mut v, export_path); // call: export path
        push_u32(&mut v, 3); // argsBlob: value slot
        v.extend_from_slice(&[0xff, 0x0f, 0x41]);
        v
    }

    #[test]
    fn parse_prefix_run_payload_reads_the_call() {
        let p = parse_prefix_run_payload(&encode_prefix_run_payload("named")).unwrap();
        assert_eq!(p.run_id, 1);
        assert_eq!(p.prefix_id, "prefix-0");
        assert_eq!(p.hash, [7; 16]);
        assert_eq!(p.call.export_path, "named");
        assert_eq!(p.call.args_blob, vec![0xff, 0x0f, 0x41]);
    }

    #[test]
    fn parse_prefix_run_payload_rejects_a_missing_call() {
        let mut v = Vec::new();
        push_u32(&mut v, 1); // run_id
        push_string(&mut v, "prefix-0"); // prefix_id
        v.extend_from_slice(&[7; 16]); // hash
        push_absent_run_limits(&mut v);
        push_u32(&mut v, 0); // globals count
        push_u32(&mut v, 0); // rebinds count
        assert!(parse_prefix_run_payload(&v).is_err());
    }

    #[test]
    fn parse_prefix_run_payload_rejects_a_zero_cpu_or_wall_limit() {
        for (field, cpu, wall) in [("cpuTimeMs", Some(0), None), ("wallTimeMs", None, Some(0))] {
            let mut v = Vec::new();
            push_u32(&mut v, 1); // run_id
            push_string(&mut v, "prefix-0"); // prefix_id
            v.extend_from_slice(&[7; 16]); // hash
            push_optional_u32(&mut v, cpu); // cpu_time_ms
            push_optional_u32(&mut v, wall); // wall_time_ms
            for _ in 0..6 {
                push_optional_u32(&mut v, None); // the other six limits
            }
            push_u32(&mut v, 0); // globals count
            push_u32(&mut v, 0); // rebinds count
            push_string(&mut v, "default"); // call: export path
            push_u32(&mut v, 3); // argsBlob: value slot
            v.extend_from_slice(&[0xff, 0x0f, 0x41]);

            let e = parse_prefix_run_payload(&v).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData);
            assert_eq!(e.to_string(), format!("limits.{field} must be > 0"));
        }
    }

    #[test]
    fn parse_terminate_payload_reads_run_id_and_mode() {
        let mut payload = 42u32.to_be_bytes().to_vec();
        payload.push(0);
        assert_eq!(
            parse_terminate_payload(&payload).unwrap(),
            (42, TerminateMode::Soft)
        );
        let mut payload = 7u32.to_be_bytes().to_vec();
        payload.push(1);
        assert_eq!(
            parse_terminate_payload(&payload).unwrap(),
            (7, TerminateMode::Hard)
        );
    }

    #[test]
    fn parse_terminate_payload_rejects_missing_mode_unknown_mode_and_trailing_bytes() {
        // The bare-runId v0 shape is no longer valid.
        let payload = 1u32.to_be_bytes();
        assert_eq!(
            parse_terminate_payload(&payload).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof,
        );
        let mut payload = 1u32.to_be_bytes().to_vec();
        payload.push(2); // unknown mode
        assert_eq!(
            parse_terminate_payload(&payload).unwrap_err().kind(),
            io::ErrorKind::InvalidData,
        );
        let mut payload = 1u32.to_be_bytes().to_vec();
        payload.extend([0, 0xff]); // trailing byte
        assert_eq!(
            parse_terminate_payload(&payload).unwrap_err().kind(),
            io::ErrorKind::InvalidData,
        );
    }

    #[test]
    fn parse_run_payload_rejects_truncated() {
        // Only run_id, missing everything else
        let v = 1u32.to_be_bytes().to_vec();
        assert_eq!(
            parse_run_payload(&v).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof,
        );
    }

    #[test]
    fn parse_run_payload_rejects_trailing_bytes() {
        let mut bytes = encode_run_payload(1, "code", None);
        bytes.push(0xde);
        bytes.push(0xad);
        assert_eq!(
            parse_run_payload(&bytes).unwrap_err().kind(),
            io::ErrorKind::InvalidData,
        );
    }

    // ── Outbox ───────────────────────────────────────────────────────────

    #[test]
    fn outbox_writes_frames_in_queue_order_and_drains_on_last_drop() {
        let (mut host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        drop(runtime);
        for i in 0..100u8 {
            sink.send_frame(RustToTsMessageType::Log, vec![i], vec![i, i])
                .unwrap();
        }
        drop(sink);
        for i in 0..100u8 {
            let frame = read_rust_to_ts_frame(&mut host).expect("frame arrives in order");
            assert_eq!(frame.message_type, RustToTsMessageType::Log);
            assert_eq!(frame.payload, vec![i, i, i]);
        }
        // Last producer gone and queue drained: the writer exits and the
        // runtime side of the socket closes.
        assert!(read_rust_to_ts_frame(&mut host).is_err());
    }

    #[test]
    fn outbox_admits_one_frame_larger_than_its_byte_budget() {
        // A frame bigger than the whole queue budget must never deadlock
        // waiting for space that cannot exist: an empty queue admits it.
        let (mut host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        drop(runtime);
        let reader = std::thread::spawn(move || read_rust_to_ts_frame(&mut host).unwrap());
        sink.send_frame(
            RustToTsMessageType::Log,
            vec![7u8; OUTBOX_CAP_BYTES + 1024],
            Vec::new(),
        )
        .unwrap();
        drop(sink);
        let frame = reader.join().unwrap();
        assert_eq!(frame.payload.len(), OUTBOX_CAP_BYTES + 1024);
    }

    #[test]
    fn outbox_refuses_a_frame_over_the_protocol_ceiling_synchronously() {
        // The ceiling error must surface at the send (the substitute-frame
        // recovery in session.rs keys on it) and must not poison the
        // connection.
        let (_host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        let e = sink
            .send_frame(
                RustToTsMessageType::Result,
                vec![0u8; DEFAULT_MAX_FRAME_LENGTH as usize],
                Vec::new(),
            )
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        sink.send_frame(RustToTsMessageType::Log, vec![1], Vec::new())
            .unwrap();
    }

    #[test]
    fn outbox_declares_the_connection_dead_when_the_peer_stops_draining() {
        // Nobody reads `host`: the kernel buffer fills, the writer stalls,
        // the queue fills, and the next producer times out — which latches
        // the outbox dead and shuts the socket down.
        let (host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        drop(runtime);
        let chunk = vec![0u8; 1024 * 1024];
        let mut stall_error = None;
        for _ in 0..(OUTBOX_CAP_BYTES / chunk.len()) * 4 {
            if let Err(e) = sink.send_frame(RustToTsMessageType::Log, chunk.clone(), Vec::new()) {
                stall_error = Some(e);
                break;
            }
        }
        let e = stall_error.expect("a peer that stops draining must fail producers");
        assert!(
            matches!(
                e.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::BrokenPipe
            ),
            "unexpected error kind: {e}"
        );
        // Latched: the next write fails immediately, without waiting.
        let start = std::time::Instant::now();
        let e2 = sink
            .send_frame(RustToTsMessageType::Log, vec![0], Vec::new())
            .unwrap_err();
        assert_eq!(e2.kind(), io::ErrorKind::BrokenPipe);
        assert!(start.elapsed() < OUTBOX_STALL_TIMEOUT);
        drop(host);
    }

    #[test]
    fn outbox_stitches_a_frame_jammed_mid_inline_write() {
        // The inline fast path can hit a full kernel buffer partway through
        // a frame; the unwritten remainder is handed to the writer thread.
        // When the peer resumes draining, every frame must arrive intact
        // and in order — framing integrity across the handoff.
        let (mut host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        drop(runtime);

        // Nobody reads yet: pump patterned frames until the kernel buffer
        // jams an inline write mid-frame (64 KiB each, far past any UDS
        // buffer). Stay under the queue budget so no send blocks long.
        let frames = 64;
        for i in 0..frames {
            let mut head = vec![0u8; 4];
            head[..4].copy_from_slice(&(i as u32).to_be_bytes());
            let tail = vec![i as u8; 65536];
            sink.send_frame(RustToTsMessageType::Log, head, tail)
                .unwrap();
        }
        drop(sink);

        // Drain: every frame intact, in order, correctly framed.
        for i in 0..frames {
            let frame = read_rust_to_ts_frame(&mut host).expect("frame survives the handoff");
            assert_eq!(frame.message_type, RustToTsMessageType::Log);
            assert_eq!(frame.payload.len(), 4 + 65536);
            assert_eq!(
                u32::from_be_bytes(frame.payload[..4].try_into().unwrap()),
                i as u32
            );
            assert!(
                frame.payload[4..].iter().all(|b| *b == i as u8),
                "frame {i} payload corrupted across the inline/writer handoff"
            );
        }
        assert!(
            read_rust_to_ts_frame(&mut host).is_err(),
            "clean EOF after drain"
        );
    }

    #[test]
    fn outbox_keeps_framing_and_per_producer_order_under_contention() {
        // The socket token under fire: several producer threads race the
        // inline fast path against each other and the writer thread, with a
        // reader draining concurrently (so the path flips between inline
        // and queued as the kernel buffer fills and empties). Every frame
        // must arrive correctly framed, and each producer's own frames in
        // its send order — the invariants the token discipline exists for.
        const PRODUCERS: usize = 4;
        const FRAMES: u32 = 500;
        let (mut host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        drop(runtime);

        let reader = std::thread::spawn(move || {
            let mut next_per_producer = [0u32; PRODUCERS];
            for _ in 0..(PRODUCERS as u32 * FRAMES) {
                let frame = read_rust_to_ts_frame(&mut host).expect("well-framed under contention");
                assert_eq!(frame.message_type, RustToTsMessageType::Log);
                let producer = u32::from_be_bytes(frame.payload[..4].try_into().unwrap()) as usize;
                let seq = u32::from_be_bytes(frame.payload[4..8].try_into().unwrap());
                assert_eq!(
                    seq, next_per_producer[producer],
                    "producer {producer} frames reordered"
                );
                next_per_producer[producer] += 1;
                // Sizes vary per frame; check the fill byte end to end.
                assert!(
                    frame.payload[8..].iter().all(|b| *b == producer as u8),
                    "payload corrupted under contention"
                );
            }
            assert!(read_rust_to_ts_frame(&mut host).is_err(), "clean EOF");
        });

        let producers: Vec<_> = (0..PRODUCERS)
            .map(|p| {
                let sink = sink.clone();
                std::thread::spawn(move || {
                    for seq in 0..FRAMES {
                        let mut head = Vec::with_capacity(8);
                        head.extend_from_slice(&(p as u32).to_be_bytes());
                        head.extend_from_slice(&seq.to_be_bytes());
                        // Varying sizes cross the kernel-buffer boundary at
                        // varying offsets — mid-frame handoffs included.
                        let tail = vec![p as u8; 1 + ((seq as usize * 7919) % 8192)];
                        sink.send_frame(RustToTsMessageType::Log, head, tail)
                            .expect("send under contention");
                    }
                })
            })
            .collect();
        for t in producers {
            t.join().unwrap();
        }
        drop(sink);
        reader.join().unwrap();
    }

    #[test]
    fn outbox_fails_producers_after_the_peer_closes() {
        let (host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        drop(runtime);
        drop(host);
        // The writer hits EPIPE on its next write; the failure reaches
        // producers on the send after that at the latest.
        let mut failed = false;
        for _ in 0..50 {
            if sink
                .send_frame(RustToTsMessageType::Log, vec![0u8; 65536], Vec::new())
                .is_err()
            {
                failed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(failed, "writes must fail once the peer is gone");
    }
}
