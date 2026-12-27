//! One connection's outbound frame queue and its writer thread.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};

use iso4_wire::frame::{RustToTsMessageType, DEFAULT_MAX_FRAME_LENGTH};
use iso4_wire::pieces::{
    encode_piece_header, PIECE_MAX_DATA, PIECE_MAX_FRAME, RUST_TO_TS_SPLIT, STREAM_CHUNK_MAX_FRAME,
};

/// Byte budget of one connection's outbound queue, for small messages and
/// for large ones apart. The oldest value begun in pieces is not counted, and
/// a large message enters whatever its size when no other large one is, so it
/// can never deadlock its own connection. [`OUTBOX_MAX_HELD`] bounds it all.
pub const OUTBOX_CAP_BYTES: usize = 16 * 1024 * 1024;

/// What the begun values, a large whole frame being written and everything
/// waiting add up to at most: one value under way and one waiting.
const OUTBOX_MAX_HELD: usize = 2 * DEFAULT_MAX_FRAME_LENGTH as usize;

/// Room in [`OUTBOX_MAX_HELD`] that large messages leave to small ones.
const SMALL_RESERVE: usize = 1024 * 1024;

/// How long the outbox tolerates zero write progress — a producer waiting
/// for queue space, or the writer thread retrying a jammed socket — before
/// the connection is declared dead. The host drains its socket continuously
/// in normal operation; sitting at this bound means it stopped. Tests use a
/// shorter bound, which still leaves a slow machine time to make a 60 MiB
/// payload while nobody reads.
#[cfg(not(test))]
const OUTBOX_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(test)]
const OUTBOX_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Per-attempt socket write timeout (`SO_SNDTIMEO`, set once — it is a
/// socket option, shared by every clone of the fd). Bounds how long the
/// INLINE fast path can block a producer on first contact with a jammed
/// socket before handing the remainder to the writer thread; the writer
/// accumulates attempts up to [`OUTBOX_STALL_TIMEOUT`].
const OUTBOX_WRITE_ATTEMPT: std::time::Duration = std::time::Duration::from_millis(10);

/// How long a `Started` waits for another thread's inline write, which takes
/// microseconds on a healthy socket, before it queues.
#[cfg(not(test))]
const INLINE_WAIT: std::time::Duration = std::time::Duration::from_micros(100);
#[cfg(test)]
const INLINE_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Called by the writer thread once a `Started` it took over is in the socket.
pub(crate) type OnOut = Box<dyn FnOnce() + Send>;

/// One queued outbound unit.
enum OutFrame {
    /// A whole frame: envelope fields plus the payload pieces, exactly as
    /// the producer handed them over (no concatenation copy).
    Frame {
        message_type: RustToTsMessageType,
        head: Vec<u8>,
        tail: Vec<u8>,
    },
    /// A run message too long for one frame: the writer thread sends it in
    /// pieces. `sent` counts its type byte and payload.
    Large {
        run_id: u32,
        message_type: RustToTsMessageType,
        head: Vec<u8>,
        tail: Vec<u8>,
        sent: usize,
        begun: bool,
    },
    /// The unwritten remainder of a frame whose INLINE write hit a jammed
    /// socket: raw bytes, mid-frame, no envelope. Always at the queue
    /// front, and must reach the socket before anything else — framing
    /// integrity depends on it.
    Remainder(Vec<u8>),
    /// A run's `Started`, of which `sent` bytes are out already. While none
    /// is, [`Outbox::withdraw_started`] can take it back.
    Started {
        run_id: u32,
        sent: usize,
        on_out: OnOut,
    },
}

impl OutFrame {
    fn len(&self) -> usize {
        match self {
            OutFrame::Frame { head, tail, .. } => head.len() + tail.len(),
            OutFrame::Large {
                head, tail, sent, ..
            } => 1 + head.len() + tail.len() - sent,
            OutFrame::Remainder(bytes) => bytes.len(),
            OutFrame::Started { .. } => 4,
        }
    }

    /// Whether it is a large message, one begun in pieces aside. What is
    /// left of a frame has no type: up to a `StreamChunk` it is small.
    fn counts_as_large(&self) -> bool {
        match self {
            OutFrame::Frame { message_type, .. } => is_large(*message_type, self.len() + 1),
            OutFrame::Large { begun, .. } => !begun,
            OutFrame::Remainder(bytes) => bytes.len() > 4 + STREAM_CHUNK_MAX_FRAME as usize,
            OutFrame::Started { .. } => false,
        }
    }

    /// The run a message belongs to. A `Remainder` needs none: it goes first.
    fn run_id(&self) -> Option<u32> {
        match self {
            OutFrame::Large { run_id, .. } | OutFrame::Started { run_id, .. } => Some(*run_id),
            OutFrame::Frame {
                message_type:
                    RustToTsMessageType::BridgeCall
                    | RustToTsMessageType::Result
                    | RustToTsMessageType::RunComplete
                    | RustToTsMessageType::StreamPull
                    | RustToTsMessageType::StreamCancel
                    | RustToTsMessageType::StreamChunk
                    | RustToTsMessageType::StreamEnd,
                head,
                ..
            } => leading_run_id(head),
            OutFrame::Frame { .. } | OutFrame::Remainder(_) => None,
        }
    }
}

/// A `StreamChunk` has a cap of its own and is small at any length.
fn is_large(message_type: RustToTsMessageType, frame_length: usize) -> bool {
    frame_length > PIECE_MAX_FRAME as usize && message_type != RustToTsMessageType::StreamChunk
}

fn leading_run_id(head: &[u8]) -> Option<u32> {
    head.first_chunk().map(|b| u32::from_be_bytes(*b))
}

/// A frame and its place in the count of accepted ones.
struct Queued {
    seq: u64,
    frame: OutFrame,
}

struct OutboxState {
    queue: VecDeque<Queued>,
    /// Per run with a value begun or in `blocked`: its later messages, which
    /// go back to the queue's front once the value is out.
    held: HashMap<u32, VecDeque<Queued>>,
    /// Values that cannot begin yet: with them, those begun would exceed
    /// the frame ceiling.
    blocked: VecDeque<Queued>,
    /// Run and total of each value begun and not finished, oldest first.
    begun: VecDeque<(u32, usize)>,
    /// Bytes of the small messages waiting, by [`OutFrame::len`].
    small_waiting: usize,
    /// The same for the large ones; a value moves to `begun` when it begins.
    large_waiting: usize,
    /// Size of the large whole frame being written, else 0.
    writing_large: usize,
    /// Tickets of the producers waiting with a large message, first come first.
    large_line: VecDeque<u64>,
    /// The last ticket given out.
    last_ticket: u64,
    /// Set once the connection can no longer carry frames (socket write
    /// failed or stalled, or a producer gave up waiting). Every later send
    /// fails with this reason.
    dead: Option<String>,
    /// Live [`Outbox`] handles. The writer drains and exits when this hits
    /// zero: the outbox lives exactly as long as something can still write
    /// — the demux, a run state, a release hook — so a run concluding
    /// AFTER the demux tore down still gets its final frame out.
    producers: usize,
    /// The socket token: exactly one party writes at a time — the writer
    /// thread, or a producer on the inline fast path. Guards byte-level
    /// framing integrity; queue order still decides frame order (inline is
    /// only taken when the queue is empty, so nothing is bypassed).
    writing: bool,
    /// The socket token is held on the inline fast path.
    inline: bool,
    /// Frames taken for writing so far.
    accepted: u64,
    /// The `seq` of the frame the holder of the socket token writes.
    writing_seq: Option<u64>,
    /// The run whose `Started` the writer thread is writing; `None` once
    /// withdrawn.
    writing_started: Option<u32>,
}

impl OutboxState {
    /// Whether a message may enter the queue now. `ticket`: its place in
    /// `large_line`, if it has one; small messages never look at the line.
    fn admits(&self, len: usize, large: bool, ticket: Option<u64>) -> bool {
        let held = self.held_bytes() + len;
        if !large {
            return held <= OUTBOX_MAX_HELD && self.small_waiting + len <= OUTBOX_CAP_BYTES;
        }
        let others = self.large_behind_oldest();
        self.is_first(ticket)
            && held <= OUTBOX_MAX_HELD - SMALL_RESERVE
            && (others == 0 || others + len <= OUTBOX_CAP_BYTES)
    }

    /// All that is bounded by [`OUTBOX_MAX_HELD`]. A begun value counts whole
    /// until its last piece is out: its memory stays as long.
    fn held_bytes(&self) -> usize {
        self.begun_total() + self.writing_large + self.large_waiting + self.small_waiting
    }

    /// The large messages waiting or begun, without the oldest begun one.
    fn large_behind_oldest(&self) -> usize {
        let oldest = self.begun.front().map_or(0, |(_, total)| *total);
        self.large_waiting + self.begun_total() - oldest
    }

    /// The counter a waiting message belongs to.
    fn waiting(&mut self, large: bool) -> &mut usize {
        if large {
            &mut self.large_waiting
        } else {
            &mut self.small_waiting
        }
    }

    /// No other large message came before the one with this ticket, or
    /// before one that has none yet.
    fn is_first(&self, ticket: Option<u64>) -> bool {
        self.large_line.front().copied() == ticket
    }

    fn begun_total(&self) -> usize {
        self.begun.iter().map(|(_, total)| total).sum()
    }

    /// The next frame to write from. Messages of a run whose value is not
    /// out, and values that cannot begin, are set aside on the way.
    fn next(&mut self) -> Option<Queued> {
        while let Some(mut next) = self.queue.pop_front() {
            if matches!(next.frame, OutFrame::Large { begun: true, .. }) {
                return Some(next);
            }
            if let Some(run_id) = next.frame.run_id() {
                if let Some(later) = self.held.get_mut(&run_id) {
                    later.push_back(next);
                    continue;
                }
                if matches!(next.frame, OutFrame::Large { .. }) {
                    self.held.insert(run_id, VecDeque::new());
                    // Behind one that waits for room, nothing begins.
                    if !self.blocked.is_empty() || !self.begin(&mut next.frame) {
                        self.blocked.push_back(next);
                        continue;
                    }
                    return Some(next);
                }
            }
            *self.waiting(next.frame.counts_as_large()) -= next.frame.len();
            return Some(next);
        }
        None
    }

    /// Begin a value, unless those begun would add up to more than the ceiling.
    fn begin(&mut self, value: &mut OutFrame) -> bool {
        let total = value.len();
        let OutFrame::Large { run_id, begun, .. } = value else {
            return false;
        };
        if self.begun_total() + total > DEFAULT_MAX_FRAME_LENGTH as usize {
            return false;
        }
        *begun = true;
        self.large_waiting -= total;
        self.begun.push_back((*run_id, total));
        true
    }

    /// `len` more bytes of `value` are out: it waits for its next turn, or
    /// ends and lets go what waited for it.
    fn piece_out(&mut self, mut value: Queued, len: usize) {
        let OutFrame::Large { run_id, sent, .. } = &mut value.frame else {
            return;
        };
        let run_id = *run_id;
        *sent += len;
        if value.frame.len() > 0 {
            self.queue.push_back(value);
            return;
        }
        self.begun.retain(|(run, _)| *run != run_id);
        for later in self.held.remove(&run_id).into_iter().flatten().rev() {
            self.queue.push_front(later);
        }
        while let Some(mut value) = self.blocked.pop_front() {
            if !self.begin(&mut value.frame) {
                self.blocked.push_front(value);
                break;
            }
            self.queue.push_back(value);
        }
    }
}

/// A whole `Started` frame.
fn started_bytes(run_id: u32) -> [u8; 9] {
    let mut bytes = [0u8; 9];
    bytes[..4].copy_from_slice(&5u32.to_be_bytes());
    bytes[4] = RustToTsMessageType::Started as u8;
    bytes[5..].copy_from_slice(&run_id.to_be_bytes());
    bytes
}

struct OutboxShared {
    state: Mutex<OutboxState>,
    not_full: std::sync::Condvar,
    /// The WRITER THREAD is this condvar's only waiter — several notify
    /// sites use `notify_one` on that assumption. A second waiter would
    /// silently break them; use `notify_all` everywhere if one is ever
    /// added.
    not_empty: std::sync::Condvar,
    /// An inline write ended.
    inline_done: std::sync::Condvar,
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
        state.large_line.clear();
        self.not_full.notify_all();
        self.not_empty.notify_all();
    }
}

/// One connection's outbound path: an inline fast path over a bounded queue
/// with a writer thread behind it.
///
/// Session runs share their connection, and a socket write blocks when the
/// peer stops draining — under a direct-write lock that would stall the
/// writing instance mid-turn AND every other instance sharing the
/// connection, unboundedly. The queue + writer thread bound that: a stalled
/// peer parks the WRITER, producers fill the queue (bounded by
/// [`OUTBOX_CAP_BYTES`]), and whoever cannot make progress within
/// [`OUTBOX_STALL_TIMEOUT`] declares the connection dead — every run on it
/// then fails cleanly (no instance taint), so the connection-death blast
/// radius stays one connection.
///
/// The fast path exists because the queue is empty and the socket free in
/// nearly every send: waking the writer thread costs ~4 µs per frame, a
/// measurable flat tax on short-call workloads. A producer
/// that finds the queue empty and nobody writing takes the socket token and
/// writes INLINE — no thread interaction at all. On first contact with a
/// jammed socket the inline attempt stops after at most
/// [`OUTBOX_WRITE_ATTEMPT`] and hands the frame's unwritten remainder to
/// the writer thread, which owns all patient retrying.
///
/// Frames from concurrent runs interleave on the stream but never
/// mid-frame: the socket token serializes bytes, and inline is only taken
/// when the queue is empty, so queue order is still write order. A run
/// message too long for one frame is never written inline: the writer thread
/// sends one piece of it per turn, and only its own run's messages wait.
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
                queue: VecDeque::new(),
                held: HashMap::new(),
                blocked: VecDeque::new(),
                begun: VecDeque::new(),
                small_waiting: 0,
                large_waiting: 0,
                writing_large: 0,
                large_line: VecDeque::new(),
                last_ticket: 0,
                dead: None,
                producers: 1,
                writing: false,
                inline: false,
                accepted: 0,
                writing_seq: None,
                writing_started: None,
            }),
            not_full: std::sync::Condvar::new(),
            not_empty: std::sync::Condvar::new(),
            inline_done: std::sync::Condvar::new(),
            stream: stream.try_clone()?,
        });
        let writer_inner = Arc::clone(&inner);
        std::thread::Builder::new()
            .name("iso4-conn-writer".to_string())
            .spawn(move || writer_loop(writer_stream, &writer_inner))?;
        Ok(Outbox { inner })
    }

    /// Wait until the frames accepted before this call are written or the
    /// connection is dead; the writer's stall bound ends a peer that stops reading.
    pub(crate) fn flush(&self) {
        let accepted = self.accepted();
        while !self.written(accepted) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    fn accepted(&self) -> u64 {
        let state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        state.accepted
    }

    /// The first `accepted` frames are out, or never will be.
    fn written(&self, accepted: u64) -> bool {
        let state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        let held = state.held.values().flatten();
        let mut waiting = state.queue.iter().chain(&state.blocked).chain(held);
        state.dead.is_some()
            || (state.writing_seq.is_none_or(|seq| seq > accepted)
                && waiting.all(|q| q.seq > accepted))
    }

    /// Write `run_id`'s `Started`: `true` when it is in the socket already.
    /// Else it stands in the queue, whatever the queue's size, and the writer
    /// calls `on_out` once it is out; never when the connection dies first.
    pub(crate) fn send_started(
        &self,
        run_id: u32,
        on_out: impl FnOnce() -> OnOut,
    ) -> io::Result<bool> {
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.inline {
            state = self
                .inner
                .inline_done
                .wait_timeout_while(state, INLINE_WAIT, |s| s.inline && s.queue.is_empty())
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        if let Some(reason) = &state.dead {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, reason.clone()));
        }
        state.accepted += 1;
        let seq = state.accepted;
        if !state.queue.is_empty() || state.writing {
            let on_out = on_out();
            let frame = OutFrame::Started {
                run_id,
                sent: 0,
                on_out,
            };
            state.small_waiting += frame.len();
            state.queue.push_back(Queued { seq, frame });
            self.inner.not_empty.notify_one();
            return Ok(false);
        }
        state.writing = true;
        state.inline = true;
        state.writing_seq = Some(seq);
        drop(state);
        let bytes = started_bytes(run_id);
        let mut progress = FrameProgress::new(&bytes, &[], &[]);
        // Never waits for the host: the caller is a core thread.
        let outcome = progress.write_some(&mut NoWait(&self.inner.stream), None);
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        state.writing = false;
        state.inline = false;
        state.writing_seq = None;
        self.inner.inline_done.notify_all();
        match outcome {
            Ok(true) => {
                if !state.queue.is_empty() {
                    self.inner.not_empty.notify_one();
                }
                Ok(true)
            }
            Ok(false) => {
                let frame = OutFrame::Started {
                    run_id,
                    sent: progress.written,
                    on_out: on_out(),
                };
                state.small_waiting += frame.len();
                state.queue.push_front(Queued { seq, frame });
                self.inner.not_empty.notify_one();
                Ok(false)
            }
            Err(e) => {
                let reason = format!("socket write failed: {e}");
                self.inner.kill(&mut state, reason.clone());
                Err(io::Error::new(io::ErrorKind::BrokenPipe, reason))
            }
        }
    }

    /// Take back `run_id`'s `Started` unless part of it is out: the run ends
    /// without running code. A write attempt under way may still put it out.
    pub(crate) fn withdraw_started(&self, run_id: u32) {
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.writing_started == Some(run_id) {
            state.writing_started = None;
        }
        let state = &mut *state;
        let held = state.held.values_mut().flatten();
        for Queued { frame, .. } in state.queue.iter_mut().chain(held) {
            if matches!(frame, OutFrame::Started { run_id: id, sent: 0, .. } if *id == run_id) {
                state.small_waiting -= frame.len();
                *frame = OutFrame::Remainder(Vec::new());
                self.inner.not_full.notify_all();
            }
        }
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

        let large_run = leading_run_id(&head).filter(|_| {
            payload_len > PIECE_MAX_FRAME && RUST_TO_TS_SPLIT.contains(&(message_type as u8))
        });
        let len = head.len() + tail.len() + usize::from(large_run.is_some());
        let large = is_large(message_type, payload_len as usize);
        let mut ticket = None;
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(reason) = &state.dead {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, reason.clone()));
            }

            // ── Inline fast path ──────────────────────────────────────
            // Queue empty, nobody writing: take the socket token and write
            // from this thread — the near-universal case, and it skips the
            // writer-thread wakeup entirely (a flat ~4 µs per frame that
            // dominates short calls).
            if state.queue.is_empty()
                && !state.writing
                && large_run.is_none()
                && (!large || state.is_first(ticket))
            {
                if ticket.is_some() {
                    state.large_line.pop_front();
                    self.inner.not_full.notify_all();
                }
                state.writing = true;
                state.inline = true;
                if large {
                    state.writing_large = len;
                }
                state.accepted += 1;
                let seq = state.accepted;
                state.writing_seq = Some(seq);
                drop(state);
                let mut envelope = [0u8; 5];
                envelope[..4].copy_from_slice(&payload_len.to_be_bytes());
                envelope[4] = message_type as u8;
                let mut progress = FrameProgress::new(&envelope, &head, &tail);
                // Bounded exposure: one attempt window in total. Worst case
                // mid-turn on a jammed or dripping socket is ~2× the attempt
                // timeout, once — later sends see the queue and skip inline.
                let deadline = std::time::Instant::now() + OUTBOX_WRITE_ATTEMPT;
                let outcome = progress.write_some(&mut &self.inner.stream, Some(deadline));
                let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
                state.writing = false;
                state.inline = false;
                state.writing_seq = None;
                if large {
                    state.writing_large = 0;
                    self.inner.not_full.notify_all();
                }
                self.inner.inline_done.notify_all();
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
                        let frame = OutFrame::Remainder(progress.remainder());
                        *state.waiting(frame.counts_as_large()) += frame.len();
                        state.queue.push_front(Queued { seq, frame });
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
            // With no other large one there a large frame only needs room in
            // the total, which fits the longest one — a frame larger than its
            // budget must never deadlock waiting for space that cannot exist.
            if state.admits(len, large, ticket) {
                if ticket.is_some() {
                    state.large_line.pop_front();
                    self.inner.not_full.notify_all();
                }
                let frame = match large_run {
                    Some(run_id) => OutFrame::Large {
                        run_id,
                        message_type,
                        head,
                        tail,
                        sent: 0,
                        begun: false,
                    },
                    None => OutFrame::Frame {
                        message_type,
                        head,
                        tail,
                    },
                };
                *state.waiting(large) += len;
                state.accepted += 1;
                let seq = state.accepted;
                state.queue.push_back(Queued { seq, frame });
                self.inner.not_empty.notify_one();
                return Ok(());
            }
            if large && ticket.is_none() {
                state.last_ticket += 1;
                let last = state.last_ticket;
                state.large_line.push_back(last);
                ticket = Some(last);
            }
            let (guard, wait) = self
                .inner
                .not_full
                .wait_timeout(state, OUTBOX_STALL_TIMEOUT)
                .unwrap_or_else(|p| p.into_inner());
            state = guard;
            // While a large frame is written, its writer judges the stall.
            if wait.timed_out()
                && state.dead.is_none()
                && state.writing_large == 0
                && !state.admits(len, large, ticket)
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

/// Writes what the socket takes right now, without `SO_SNDTIMEO`'s wait.
struct NoWait<'a>(&'a UnixStream);

impl Write for NoWait<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        #[cfg(target_os = "macos")]
        if !takes_a_low_water_mark(self.0)? {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        // SAFETY: `buf` is valid for reads of `buf.len()` bytes for the whole
        // call, and the borrowed stream keeps the descriptor open.
        let sent = unsafe {
            libc::send(
                self.0.as_raw_fd(),
                buf.as_ptr().cast(),
                buf.len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        usize::try_from(sent).map_err(|_| io::Error::last_os_error())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// macOS ignores `MSG_DONTWAIT` on a full socket. Ready there means an error or
/// room for `SO_SNDLOWAT` bytes (2048): with one writer, `send` waits for neither.
#[cfg(target_os = "macos")]
fn takes_a_low_water_mark(stream: &UnixStream) -> io::Result<bool> {
    let mut fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: `fd` is one writable `pollfd`, as the count says, and the
    // borrowed stream keeps the descriptor open.
    match unsafe { libc::poll(&mut fd, 1, 0) } {
        -1 => Err(io::Error::last_os_error()),
        ready => Ok(ready > 0),
    }
}

/// The connection's writer thread: pop under the socket token, write with
/// patient bounded attempts, repeat. Only drains what the inline fast path
/// could not take — an empty queue parks it. Ends when the outbox dies
/// (socket error/stall) or the queue is drained and the last producer
/// handle has dropped.
fn writer_loop(mut stream: UnixStream, inner: &OutboxShared) {
    loop {
        let Queued { seq, frame } = {
            let mut state = inner.state.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                if state.dead.is_some() {
                    return;
                }
                // An inline producer holds the socket token: wait for it to
                // finish (it clears the flag and notifies) before touching
                // the socket — bytes from two writers must never interleave.
                if !state.writing {
                    if let Some(next) = state.next() {
                        state.writing = true;
                        state.writing_seq = Some(next.seq);
                        if next.frame.counts_as_large() {
                            state.writing_large = next.frame.len();
                        }
                        if let OutFrame::Started { run_id, .. } = &next.frame {
                            state.writing_started = Some(*run_id);
                        }
                        inner.not_full.notify_all();
                        break next;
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

        let started: [u8; 9];
        let mut envelope = [0u8; 5];
        // A piece's header, and on the first piece the message's type byte.
        let mut piece = [0u8; 14];
        let mut piece_len = 0;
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
            OutFrame::Large {
                run_id,
                message_type,
                head,
                tail,
                sent,
                ..
            } => {
                let left = frame.len();
                piece_len = left.min(PIECE_MAX_DATA);
                let header = encode_piece_header(
                    RustToTsMessageType::Piece as u8,
                    *run_id,
                    left as u32,
                    piece_len,
                );
                piece[..13].copy_from_slice(&header);
                piece[13] = *message_type as u8;
                let first = *sent == 0;
                // The piece's range within the payload.
                let from = sent.saturating_sub(1);
                let to = sent + piece_len - 1;
                let split = head.len();
                (
                    &piece[..13 + usize::from(first)],
                    &head[from.min(split)..to.min(split)],
                    &tail[from.saturating_sub(split)..to.saturating_sub(split)],
                )
            }
            // Mid-frame remainder from a jammed inline write: raw bytes,
            // the envelope already went out.
            OutFrame::Remainder(bytes) => (&[], bytes, &[]),
            OutFrame::Started { run_id, .. } => {
                started = started_bytes(*run_id);
                (&[], &started, &[])
            }
        };
        let mut progress = FrameProgress::new(envelope_slice, head, tail);
        if let OutFrame::Started { sent, .. } = &frame {
            progress.written = *sent;
        }
        let mut last_progress = std::time::Instant::now();
        let result = loop {
            let before = progress.written;
            match progress.write_some(&mut stream, None) {
                Ok(true) => break Ok(()),
                Ok(false) => {
                    if progress.written == 0 && matches!(frame, OutFrame::Started { .. }) {
                        let state = inner.state.lock().unwrap_or_else(|p| p.into_inner());
                        if state.writing_started.is_none() {
                            break Ok(());
                        }
                    }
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
        if state.writing_large > 0 {
            state.writing_large = 0;
            inner.not_full.notify_all();
        }
        match result {
            Ok(()) => {
                state.writing_seq = None;
                if let OutFrame::Large { .. } = frame {
                    state.piece_out(Queued { seq, frame }, piece_len);
                    state.writing = false;
                    inner.not_full.notify_all();
                    continue;
                }
                let wanted = state.writing_started.take().is_some();
                // Under the socket token: once the run's `Result` is out, the
                // host may reuse the run id this looks up.
                if let (true, OutFrame::Started { on_out, .. }) = (wanted, frame) {
                    drop(state);
                    on_out();
                    state = inner.state.lock().unwrap_or_else(|p| p.into_inner());
                }
                // No inline producer waits for the writer thread's token:
                // they enqueue instead.
                state.writing = false;
            }
            Err(reason) => {
                state.writing = false;
                inner.kill(&mut state, reason);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iso4_wire::frame::{read_rust_to_ts_frame, RustToTsMessageType as Kind};
    use iso4_wire::pieces::{Arrival, Assembler};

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
    fn a_flush_waits_for_the_frames_before_it_only() {
        let (mut host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        // Each frame overfills the socket buffer, so neither goes out unread.
        let big = vec![7u8; 4 * 1024 * 1024];
        sink.send_frame(RustToTsMessageType::Log, big.clone(), Vec::new())
            .unwrap();
        let before = sink.accepted();
        sink.send_frame(RustToTsMessageType::Log, big, Vec::new())
            .unwrap();
        let both = sink.accepted();
        assert!(!sink.written(before));
        read_rust_to_ts_frame(&mut host).expect("the first frame");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !sink.written(before) {
            assert!(std::time::Instant::now() < deadline, "the first is out");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(!sink.written(both), "the second still waits for the host");
        read_rust_to_ts_frame(&mut host).expect("the second frame");
        sink.flush();
        assert!(sink.written(both));
    }

    /// An outbox whose unread socket holds up the 4 MB frame before a
    /// `Started` for run 1, and what says that the `Started` is out.
    fn started_behind_a_big_frame() -> (UnixStream, Outbox, std::sync::mpsc::Receiver<()>) {
        let (host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        sink.send_frame(RustToTsMessageType::Log, vec![7u8; 4 << 20], Vec::new())
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let out = sink
            .send_started(1, || {
                Box::new(move || {
                    tx.send(()).ok();
                })
            })
            .unwrap();
        assert!(!out, "said to be out behind an unread frame");
        (host, sink, rx)
    }

    const SOON: std::time::Duration = std::time::Duration::from_secs(5);

    #[test]
    fn a_started_is_out_at_once_on_a_free_socket() {
        let (mut host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        assert!(sink.send_started(7, || unreachable!()).unwrap());
        let frame = read_rust_to_ts_frame(&mut host).unwrap();
        assert_eq!(frame.message_type, RustToTsMessageType::Started);
        assert_eq!(frame.payload, 7u32.to_be_bytes());
    }

    #[test]
    fn a_started_behind_a_short_inline_write_still_goes_out_at_once() {
        let (mut host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        let hold = |held: bool| {
            let mut state = sink.inner.state.lock().unwrap();
            state.writing = held;
            state.inline = held;
        };
        hold(true);
        std::thread::scope(|s| {
            let started = s.spawn(|| sink.send_started(1, || unreachable!()));
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(!started.is_finished());
            hold(false);
            sink.inner.inline_done.notify_all();
            assert!(started.join().unwrap().unwrap());
        });
        let frame = read_rust_to_ts_frame(&mut host).unwrap();
        assert_eq!(frame.message_type, RustToTsMessageType::Started);
    }

    /// Leaves no room at all in the socket.
    fn fill(mut stream: &UnixStream) {
        stream.set_nonblocking(true).unwrap();
        while stream.write(&[0]).is_ok() {}
        stream.set_nonblocking(false).unwrap();
    }

    #[test]
    fn a_started_never_waits_for_a_full_socket() {
        // Best of several: one scheduling pause must not fail the test.
        let quickest = (0..5)
            .map(|_| {
                let (_host, runtime) = UnixStream::pair().unwrap();
                let sink = Outbox::spawn(&runtime).unwrap();
                fill(&runtime);
                let from = std::time::Instant::now();
                assert!(!sink.send_started(1, || Box::new(|| {})).unwrap());
                from.elapsed()
            })
            .min()
            .unwrap();
        assert!(quickest < OUTBOX_WRITE_ATTEMPT / 2, "{quickest:?}");
    }

    #[test]
    fn a_draining_socket_takes_a_whole_started_without_a_wait() {
        let quickest = (0..5)
            .map(|_| {
                let (mut host, runtime) = UnixStream::pair().unwrap();
                host.set_read_timeout(Some(SOON)).unwrap();
                runtime.set_write_timeout(Some(SOON)).unwrap();
                fill(&runtime);
                let mut slowest = std::time::Duration::ZERO;
                loop {
                    let from = std::time::Instant::now();
                    let wrote = NoWait(&runtime).write(&started_bytes(1));
                    slowest = slowest.max(from.elapsed());
                    match wrote {
                        Ok(wrote) => break assert_eq!(wrote, started_bytes(1).len()),
                        Err(e) => assert_eq!(e.kind(), io::ErrorKind::WouldBlock),
                    }
                    io::Read::read(&mut host, &mut [0; 100]).unwrap();
                }
                slowest
            })
            .min()
            .unwrap();
        assert!(quickest < SOON / 2, "{quickest:?}");
    }

    #[test]
    fn no_frame_goes_out_before_the_run_is_told_its_started_is_out() {
        let (mut host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        sink.send_frame(RustToTsMessageType::Log, vec![7u8; 4 << 20], Vec::new())
            .unwrap();
        let (telling, told) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        sink.send_started(1, || {
            Box::new(move || {
                telling.send(()).ok();
                released.recv().ok();
            })
        })
        .unwrap();
        read_rust_to_ts_frame(&mut host).expect("the big frame");
        read_rust_to_ts_frame(&mut host).expect("the Started");
        told.recv_timeout(SOON).expect("the writer tells");
        sink.send_frame(RustToTsMessageType::Result, vec![1], Vec::new())
            .unwrap();
        host.set_read_timeout(Some(std::time::Duration::from_millis(100)))
            .unwrap();
        assert!(read_rust_to_ts_frame(&mut host).is_err());
        release.send(()).unwrap();
        host.set_read_timeout(Some(SOON)).unwrap();
        let frame = read_rust_to_ts_frame(&mut host).expect("the Result");
        assert_eq!(frame.message_type, RustToTsMessageType::Result);
    }

    #[test]
    fn a_queued_started_tells_once_the_host_can_read_it() {
        let (mut host, sink, out) = started_behind_a_big_frame();
        assert!(out
            .recv_timeout(std::time::Duration::from_millis(200))
            .is_err());
        read_rust_to_ts_frame(&mut host).expect("the big frame");
        out.recv_timeout(SOON).expect("told");
        let frame = read_rust_to_ts_frame(&mut host).expect("the Started");
        assert_eq!(frame.message_type, RustToTsMessageType::Started);
        sink.flush();
    }

    #[test]
    fn a_withdrawn_started_never_reaches_the_host() {
        let (mut host, sink, out) = started_behind_a_big_frame();
        sink.withdraw_started(1);
        sink.send_frame(RustToTsMessageType::Result, vec![1], Vec::new())
            .unwrap();
        read_rust_to_ts_frame(&mut host).expect("the big frame");
        let next = read_rust_to_ts_frame(&mut host).expect("the frame after");
        assert_eq!(next.message_type, RustToTsMessageType::Result);
        sink.flush();
        assert!(out.recv_timeout(SOON).is_err(), "told of a withdrawn one");
    }

    #[test]
    fn a_started_the_writer_already_holds_can_be_withdrawn() {
        let (mut host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        // Fill the socket itself, so that the Started is next to be written.
        runtime.set_nonblocking(true).unwrap();
        let filler = [0, 0, 0, 2, RustToTsMessageType::Log as u8, 0];
        let mut filled = 0;
        while (&runtime).write_all(&filler).is_ok() {
            filled += 1;
        }
        runtime.set_nonblocking(false).unwrap();
        assert!(!sink
            .send_started(1, || Box::new(|| panic!("told")))
            .unwrap());
        std::thread::sleep(std::time::Duration::from_millis(50));
        sink.withdraw_started(1);
        // The write attempt under way ends within `OUTBOX_WRITE_ATTEMPT`.
        std::thread::sleep(std::time::Duration::from_millis(100));
        sink.send_frame(RustToTsMessageType::Result, vec![1], Vec::new())
            .unwrap();
        for _ in 0..filled {
            let frame = read_rust_to_ts_frame(&mut host).unwrap();
            assert_eq!(frame.message_type, RustToTsMessageType::Log);
        }
        let next = read_rust_to_ts_frame(&mut host).unwrap();
        assert_eq!(next.message_type, RustToTsMessageType::Result);
        sink.flush();
    }

    #[test]
    fn a_started_on_a_dead_connection_fails_and_a_queued_one_is_never_told() {
        let (host, sink, out) = started_behind_a_big_frame();
        // The writer gives up on the unread socket.
        sink.flush();
        assert!(sink.send_started(2, || unreachable!()).is_err());
        drop(sink);
        assert_eq!(
            out.recv_timeout(SOON),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
        drop(host);
        let (host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        drop(host);
        assert!(sink.send_started(1, || unreachable!()).is_err());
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

    // ── Pieces ──────────────────────────────────────────────────────────────

    const MIB: usize = 1024 * 1024;

    /// A payload of `len` bytes for `run_id`, cut where the outbox cannot
    /// rely on it: the head ends inside the first piece or beyond it.
    fn send(sink: &Outbox, kind: Kind, run_id: u32, len: usize) -> io::Result<()> {
        let mut head = payload(run_id, len);
        let tail = head.split_off(len / 3 + 4);
        sink.send_frame(kind, head, tail)
    }

    fn payload(run_id: u32, len: usize) -> Vec<u8> {
        // The pattern repeats after 251 * 256 bytes; copying keeps the
        // largest ones well under the stall bound.
        let period = len.clamp(1, 251 * 256);
        let block: Vec<u8> = (0..period).map(|i| (i / 251) as u8 ^ i as u8).collect();
        let mut out = block.repeat(len.div_ceil(block.len()));
        out.truncate(len);
        out[..4].copy_from_slice(&run_id.to_be_bytes());
        out
    }

    /// The host end: joins pieces, and fails on whatever a receiver refuses.
    struct Host {
        stream: UnixStream,
        pieces: Assembler,
    }

    #[derive(Debug, PartialEq)]
    enum Read {
        /// A piece of this run's value, not its last.
        Piece(u32),
        /// A whole message; `true` when it came in pieces.
        Message(Kind, u32, bool),
    }

    impl Host {
        /// The next frame. A message's payload must be [`payload`]'s.
        fn read(&mut self) -> Read {
            let frame = read_rust_to_ts_frame(&mut self.stream).expect("a frame");
            let (kind, body, joined) = if frame.message_type == Kind::Piece {
                match self.pieces.push(&frame.payload).expect("a valid piece") {
                    Arrival::Begun { run_id, .. } => return Read::Piece(run_id),
                    Arrival::More => return Read::Piece(leading_run_id(&frame.payload).unwrap()),
                    Arrival::Whole { frame, .. } => {
                        let kind = iso4_wire::frame::parse_rust_to_ts_message_type;
                        (kind(frame.message_type).unwrap(), frame.payload, true)
                    }
                    Arrival::Gone { .. } => panic!("the runtime dropped a value"),
                }
            } else {
                (frame.message_type, frame.payload, false)
            };
            let run_id = leading_run_id(&body).unwrap();
            assert!(body == payload(run_id, body.len()), "the payload changed");
            Read::Message(kind, run_id, joined)
        }

        /// Read `run_id`'s pieces until a whole frame comes next. That one is
        /// being written then, if it is longer than the socket holds.
        fn read_up_to_a_whole_frame(&mut self, run_id: u32) {
            loop {
                let mut head = [0u8; 5];
                // SAFETY: `head` is valid for writes of its length for the
                // whole call, and `self.stream` keeps the descriptor open.
                let got = unsafe {
                    libc::recv(
                        self.stream.as_raw_fd(),
                        head.as_mut_ptr().cast(),
                        head.len(),
                        libc::MSG_PEEK | libc::MSG_WAITALL,
                    )
                };
                assert_eq!(got, 5, "a frame comes");
                if head[4] != Kind::Piece as u8 {
                    return;
                }
                assert_eq!(self.read(), Read::Piece(run_id));
            }
        }

        /// Read on to `n` whole messages.
        fn messages(&mut self, n: usize) -> Vec<(Kind, u32)> {
            let mut out = Vec::new();
            while out.len() < n {
                if let Read::Message(kind, run_id, _) = self.read() {
                    out.push((kind, run_id));
                }
            }
            out
        }
    }

    fn pair() -> (Host, Outbox) {
        let (stream, runtime) = UnixStream::pair().unwrap();
        stream.set_read_timeout(Some(SOON)).unwrap();
        let pieces = Assembler::new(RUST_TO_TS_SPLIT);
        (Host { stream, pieces }, Outbox::spawn(&runtime).unwrap())
    }

    fn wait_until(sink: &Outbox, what: &str, done: impl Fn(&OutboxState) -> bool) {
        let deadline = std::time::Instant::now() + SOON;
        while !done(&sink.inner.state.lock().unwrap()) {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// Everything is out and nothing is counted any more.
    fn assert_idle(sink: &Outbox) {
        sink.flush();
        let state = sink.inner.state.lock().unwrap();
        assert!(state.dead.is_none());
        assert_eq!(state.held_bytes(), 0);
        assert!(state.queue.is_empty() && state.held.is_empty());
        assert!(state.blocked.is_empty() && state.begun.is_empty());
    }

    #[test]
    fn a_run_message_goes_in_pieces_only_over_64_kib() {
        // Frame lengths, type byte included.
        for (length, in_pieces) in [
            (65535, false),
            (65536, false),
            (65537, true),
            (2 * PIECE_MAX_DATA, true),
            (DEFAULT_MAX_FRAME_LENGTH as usize, true),
        ] {
            let (mut host, sink) = pair();
            let sender = sink.clone();
            let sending =
                std::thread::spawn(move || send(&sender, Kind::Result, 7, length - 1).unwrap());
            let mut pieces = 0;
            let last = loop {
                match host.read() {
                    Read::Piece(7) => pieces += 1,
                    other => break other,
                }
            };
            assert_eq!(last, Read::Message(Kind::Result, 7, in_pieces));
            assert_eq!(
                pieces,
                (length - 1) / PIECE_MAX_DATA * usize::from(in_pieces)
            );
            sending.join().unwrap();
            assert_idle(&sink);
        }
    }

    #[test]
    fn a_long_message_that_is_no_run_message_stays_whole() {
        let (mut host, sink) = pair();
        for kind in [Kind::ListPrefixesResult, Kind::StreamChunk] {
            send(&sink, kind, 7, 65536 + 12).unwrap();
            assert_eq!(host.read(), Read::Message(kind, 7, false));
        }
    }

    #[test]
    fn small_messages_of_other_runs_go_out_between_the_pieces_and_never_wait() {
        let (mut host, sink) = pair();
        send(&sink, Kind::Result, 1, 16 * MIB).unwrap();
        // Nobody reads: a producer that waited would fail on the stall bound.
        for run_id in 2..102 {
            send(&sink, Kind::StreamPull, run_id, 12).unwrap();
        }
        let mut before = 0;
        while host.read() == Read::Piece(1) {
            before += 1;
        }
        // What the socket held, and the piece being written.
        assert!(
            before < 16,
            "{before} pieces before the first small message"
        );
        let rest = host.messages(100);
        assert_eq!(rest[99], (Kind::Result, 1), "the value ends last");
        assert_idle(&sink);
    }

    #[test]
    fn two_values_take_turns() {
        let (mut host, sink) = pair();
        send(&sink, Kind::Result, 1, 4 * MIB).unwrap();
        send(&sink, Kind::BridgeCall, 2, 4 * MIB).unwrap();
        while host.read() != Read::Piece(2) {}
        // Run 1 is ahead, so both still have at least this many.
        for _ in 0..40 {
            assert_eq!(host.read(), Read::Piece(1));
            assert_eq!(host.read(), Read::Piece(2));
        }
        assert_eq!(host.messages(2), [(Kind::Result, 1), (Kind::BridgeCall, 2)]);
        assert_idle(&sink);
    }

    #[test]
    fn the_messages_of_one_run_keep_their_order() {
        let (mut host, sink) = pair();
        send(&sink, Kind::BridgeCall, 1, 2 * MIB).unwrap();
        send(&sink, Kind::BridgeCall, 1, MIB).unwrap();
        send(&sink, Kind::StreamPull, 1, 12).unwrap();
        send(&sink, Kind::Result, 1, 2 * MIB).unwrap();
        send(&sink, Kind::StreamChunk, 1, 65536 + 12).unwrap();
        send(&sink, Kind::StreamEnd, 1, 9).unwrap();
        send(&sink, Kind::RunComplete, 1, 100).unwrap();
        send(&sink, Kind::Result, 2, 100).unwrap();
        assert_eq!(
            host.messages(8),
            [
                (Kind::Result, 2),
                (Kind::BridgeCall, 1),
                (Kind::BridgeCall, 1),
                (Kind::StreamPull, 1),
                (Kind::Result, 1),
                (Kind::StreamChunk, 1),
                (Kind::StreamEnd, 1),
                (Kind::RunComplete, 1),
            ]
        );
        assert_idle(&sink);
    }

    #[test]
    fn a_value_that_would_pass_64_mib_waits_while_everything_else_goes_on() {
        let (mut host, sink) = pair();
        send(&sink, Kind::Result, 1, 54 * MIB).unwrap();
        wait_until(&sink, "run 1 begins", |s| s.begun.len() == 1);
        send(&sink, Kind::Result, 2, 10 * MIB - 100_000).unwrap();
        send(&sink, Kind::BridgeCall, 3, MIB).unwrap();
        send(&sink, Kind::StreamPull, 3, 12).unwrap();
        send(&sink, Kind::Result, 4, 70_000).unwrap();
        send(&sink, Kind::Result, 5, 100).unwrap();
        let (mut done, mut begun) = (Vec::new(), Vec::new());
        while done.len() < 6 {
            match host.read() {
                Read::Piece(run_id) if !begun.contains(&run_id) => {
                    if run_id > 2 {
                        assert!(done.contains(&(Kind::Result, 2)), "{done:?}");
                    }
                    begun.push(run_id);
                }
                Read::Piece(_) => {}
                Read::Message(kind, run_id, _) => done.push((kind, run_id)),
            }
        }
        assert_eq!(begun, [1, 2, 3, 4], "none begins before one that waits");
        assert_eq!(
            done,
            [
                (Kind::Result, 5),
                (Kind::Result, 2),
                (Kind::Result, 4),
                (Kind::BridgeCall, 3),
                (Kind::StreamPull, 3),
                (Kind::Result, 1),
            ]
        );
        assert_idle(&sink);
    }

    #[test]
    fn a_started_waits_for_the_piece_being_written_not_for_the_value() {
        let (mut host, sink) = pair();
        send(&sink, Kind::Result, 1, 16 * MIB).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let (tx, out) = std::sync::mpsc::channel();
        let told = move || {
            tx.send(()).ok();
        };
        assert!(!sink.send_started(2, || Box::new(told)).unwrap());
        let mut read = 0;
        while out.try_recv().is_err() {
            assert!(read < 2, "not out after {read} pieces were read");
            assert_eq!(host.read(), Read::Piece(1));
            read += 1;
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    #[test]
    fn a_started_held_behind_its_own_runs_value_can_be_withdrawn() {
        let (mut host, sink) = pair();
        send(&sink, Kind::Result, 1, 2 * MIB).unwrap();
        let told = || panic!("told");
        assert!(!sink.send_started(1, || Box::new(told)).unwrap());
        while sink
            .inner
            .state
            .lock()
            .unwrap()
            .held
            .values()
            .all(|h| h.is_empty())
        {
            assert_eq!(host.read(), Read::Piece(1));
        }
        sink.withdraw_started(1);
        send(&sink, Kind::Result, 1, 10).unwrap();
        assert_eq!(host.messages(2), [(Kind::Result, 1); 2]);
        assert_idle(&sink);
    }

    #[test]
    fn a_flush_waits_for_a_value_before_it_and_for_no_later_one() {
        let (mut host, sink) = pair();
        send(&sink, Kind::Result, 1, 2 * MIB).unwrap();
        let before = sink.accepted();
        send(&sink, Kind::Result, 2, 100).unwrap();
        send(&sink, Kind::Result, 3, 8 * MIB).unwrap();
        let all = sink.accepted();
        assert_eq!(host.messages(1), [(Kind::Result, 2)]);
        assert!(!sink.written(before), "a later message counts for nothing");
        assert_eq!(host.messages(1), [(Kind::Result, 1)]);
        wait_until(&sink, "run 1 is out", |s| s.begun.len() == 1);
        assert!(sink.written(before));
        assert!(!sink.written(all));
        assert_eq!(host.messages(1), [(Kind::Result, 3)]);
        assert_idle(&sink);
    }

    #[test]
    fn all_but_the_oldest_begun_value_count_against_the_budget() {
        let (mut host, sink) = pair();
        send(&sink, Kind::Result, 1, 20 * MIB).unwrap();
        wait_until(&sink, "run 1 begins", |s| s.begun.len() == 1);
        send(&sink, Kind::Result, 2, 10 * MIB).unwrap();
        let behind = sink.inner.state.lock().unwrap().large_behind_oldest();
        assert_eq!(behind, 10 * MIB + 1);
        // 7 MiB more do not fit until run 2's value is out as a whole.
        let sender = sink.clone();
        let value = payload(3, 7 * MIB);
        let third = std::thread::spawn(move || sender.send_frame(Kind::Result, value, Vec::new()));
        wait_until(&sink, "run 3 waits", |s| s.large_line.len() == 1);
        for _ in 0..200 {
            assert!(matches!(host.read(), Read::Piece(_)));
        }
        assert!(!third.is_finished());
        assert_eq!(host.messages(1), [(Kind::Result, 2)]);
        third.join().unwrap().unwrap();
        assert_eq!(host.messages(2).len(), 2);
        assert_idle(&sink);
    }

    /// A producer in a thread of its own.
    fn sending(
        sink: &Outbox,
        kind: Kind,
        run_id: u32,
        len: usize,
    ) -> std::thread::JoinHandle<io::Result<()>> {
        let sink = sink.clone();
        std::thread::spawn(move || send(&sink, kind, run_id, len))
    }

    fn assert_within_bound(sink: &Outbox) {
        let state = sink.inner.state.lock().unwrap();
        let held = state.held_bytes();
        assert!(held <= OUTBOX_MAX_HELD, "{held} bytes are held");
    }

    #[test]
    fn a_value_that_waits_for_room_begins_before_every_later_one() {
        let (mut host, sink) = pair();
        send(&sink, Kind::Result, 1, 56 * MIB).unwrap();
        wait_until(&sink, "run 1 begins", |s| s.begun.len() == 1);
        send(&sink, Kind::Result, 2, 12 * MIB).unwrap();
        // One later value that would fit is always there, small ones too.
        let mut next = 3;
        send(&sink, Kind::Result, next, MIB).unwrap();
        send(&sink, Kind::StreamPull, 1000, 12).unwrap();
        let (mut begun, mut small) = (Vec::new(), 0);
        while !begun.contains(&2) {
            match host.read() {
                Read::Piece(run_id) if !begun.contains(&run_id) => begun.push(run_id),
                Read::Piece(_) => {}
                Read::Message(Kind::StreamPull, ..) => {
                    small += 1;
                    send(&sink, Kind::StreamPull, 1000, 12).unwrap();
                }
                Read::Message(_, 1, _) => {}
                Read::Message(..) => {
                    next += 1;
                    send(&sink, Kind::Result, next, MIB).unwrap();
                }
            }
        }
        assert_eq!(begun, [1, 2]);
        assert!(small > 100, "{small} small messages went in between");
    }

    #[test]
    fn a_large_message_goes_in_beside_one_value_and_small_messages() {
        let (_host, sink) = pair();
        send(&sink, Kind::Result, 1, 60 * MIB).unwrap();
        wait_until(&sink, "run 1 begins", |s| s.begun.len() == 1);
        for run_id in 10..30 {
            send(&sink, Kind::StreamPull, run_id, 60_000).unwrap();
        }
        // Nobody reads: a producer that waited would fail on the stall bound.
        send(&sink, Kind::Result, 2, 60 * MIB).unwrap();
        assert_within_bound(&sink);
    }

    #[test]
    fn small_messages_get_in_at_once_within_their_reserve() {
        const MAX_VALUE: usize = DEFAULT_MAX_FRAME_LENGTH as usize - 1;
        // As much as two large ones may add up to, their type bytes included.
        const HALF: usize = OUTBOX_MAX_HELD / 2 - MIB / 2 - 1;
        for (first, second, begun, small) in [
            // Only the first one is begun, the second one waits.
            (40 * MIB, 30 * MIB, 1, 10),
            (60 * MIB, 60 * MIB, 1, 10),
            (HALF, HALF, 1, 10),
            (MIB, MAX_VALUE, 1, 10),
            // Both are begun. Counting the second one twice would leave
            // room for 52 small messages.
            (MIB, 62 * MIB, 2, 100),
        ] {
            let (mut host, sink) = pair();
            send(&sink, Kind::Result, 1, first).unwrap();
            wait_until(&sink, "run 1 begins", |s| s.begun.len() == 1);
            send(&sink, Kind::Result, 2, second).unwrap();
            while sink.inner.state.lock().unwrap().begun.len() < begun {
                assert!(matches!(host.read(), Read::Piece(_)));
            }
            // Nobody reads: one that waited would fail on the stall bound.
            let from = std::time::Instant::now();
            for run_id in 3..3 + small {
                send(&sink, Kind::Result, run_id, 60_000)
                    .unwrap_or_else(|e| panic!("{first} {second}, run {run_id}: {e}"));
            }
            let took = from.elapsed();
            assert!(
                took < OUTBOX_STALL_TIMEOUT / 2,
                "{first} {second}: {took:?}"
            );
            let state = sink.inner.state.lock().unwrap();
            assert_eq!(state.begun.len(), begun);
            if begun == 2 {
                // Each value counts once, its type byte included.
                let values = (first + 1) + (second + 1);
                assert_eq!(state.held_bytes(), values + state.small_waiting);
            }
            drop(state);
            assert_within_bound(&sink);
            let done = host.messages(small as usize + 2);
            let expected: Vec<_> = (3..3 + small).map(|id| (Kind::Result, id)).collect();
            assert_eq!(done[..small as usize], expected, "{first} {second}");
            assert_idle(&sink);
        }
    }

    #[test]
    fn large_messages_leave_the_reserve_to_small_ones() {
        let (_host, sink) = pair();
        let half = (OUTBOX_MAX_HELD - SMALL_RESERVE) / 2 - 1;
        send(&sink, Kind::Result, 1, half).unwrap();
        wait_until(&sink, "run 1 begins", |s| s.begun.len() == 1);
        let second = sending(&sink, Kind::Result, 2, half + 1);
        wait_until(&sink, "run 2 waits", |s| s.large_line.len() == 1);
        assert!(!second.is_finished());
        send(&sink, Kind::StreamPull, 3, 60_000).unwrap();
        assert_within_bound(&sink);
    }

    /// Keeps the writer thread from taking frames until dropped. A failed
    /// check drops it too, or the thread would stay parked for good.
    struct WriterHeld<'a>(&'a OutboxShared);

    impl<'a> WriterHeld<'a> {
        fn new(sink: &'a Outbox) -> Self {
            sink.inner.state.lock().unwrap().writing = true;
            WriterHeld(&sink.inner)
        }
    }

    impl Drop for WriterHeld<'_> {
        fn drop(&mut self) {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            state.writing = false;
            self.0.not_empty.notify_one();
        }
    }

    #[test]
    fn small_messages_alone_stop_at_their_budget() {
        // Not `OUTBOX_CAP_BYTES`: a changed budget must fail here.
        const LEFT: usize = 16 * MIB - 279 * 60_000;
        let (mut host, sink) = pair();
        let writer = WriterHeld::new(&sink);
        send(&sink, Kind::Result, 1, 40 * MIB).unwrap();
        for run_id in 2..2 + 279 {
            send(&sink, Kind::StreamPull, run_id, 60_000).unwrap();
        }
        assert_within_bound(&sink);
        let state = sink.inner.state.lock().unwrap();
        assert!(state.admits(LEFT, false, None));
        assert!(!state.admits(LEFT + 1, false, None));
        drop(state);
        drop(writer);
        // The small ones go out between the value's pieces.
        let mut expected: Vec<_> = (2..2 + 279).map(|id| (Kind::StreamPull, id)).collect();
        expected.push((Kind::Result, 1));
        assert_eq!(host.messages(expected.len()), expected);
        assert_idle(&sink);
    }

    #[test]
    fn a_large_message_waits_behind_a_large_whole_frame() {
        let (_host, sink) = pair();
        send(&sink, Kind::Result, 1, 2 * MIB).unwrap();
        wait_until(&sink, "run 1 begins", |s| s.begun.len() == 1);
        // The writer may have taken one of them already.
        for run_id in [1000, 1001] {
            send(&sink, Kind::ListPrefixesResult, run_id, 6 * MIB).unwrap();
        }
        let waiting = sending(&sink, Kind::Result, 2, 12 * MIB);
        wait_until(&sink, "run 2 waits", |s| s.large_line.len() == 1);
        assert!(!waiting.is_finished());
    }

    #[test]
    fn a_large_whole_frame_counts_while_the_writer_thread_writes_it() {
        for small in [0, 1] {
            let (mut host, sink) = pair();
            send(&sink, Kind::Result, 1, 60 * MIB).unwrap();
            wait_until(&sink, "run 1 begins", |s| s.begun.len() == 1);
            send(&sink, Kind::ListPrefixesResult, 1000, 60 * MIB).unwrap();
            host.read_up_to_a_whole_frame(1);
            for _ in 0..small {
                send(&sink, Kind::StreamPull, 1001, 12).unwrap();
            }
            let third = sending(&sink, Kind::ListPrefixesResult, 1002, 60 * MIB);
            wait_until(&sink, "it waits", |s| s.large_line.len() == 1);
            assert_within_bound(&sink);
            let mut done = 0;
            while done < 3 + small {
                if let Read::Message(..) = host.read() {
                    done += 1;
                }
                assert_within_bound(&sink);
            }
            third.join().unwrap().unwrap();
            assert_idle(&sink);
        }
    }

    #[test]
    fn a_large_whole_frame_counts_while_it_is_written_inline() {
        let (mut host, sink) = pair();
        // The inline write lasts until the host reads.
        sink.inner.stream.set_write_timeout(None).unwrap();
        let first = sending(&sink, Kind::ListPrefixesResult, 1000, 60 * MIB);
        wait_until(&sink, "the inline write runs", |s| s.inline);
        for _ in 0..180 {
            send(&sink, Kind::StreamPull, 1001, 60_000).unwrap();
        }
        let second = sending(&sink, Kind::ListPrefixesResult, 1002, 60 * MIB);
        wait_until(&sink, "it waits", |s| s.large_line.len() == 1);
        assert!(sink.inner.state.lock().unwrap().inline);
        let mut done = 0;
        while done < 182 {
            assert_within_bound(&sink);
            assert!(matches!(host.read(), Read::Message(..)));
            done += 1;
        }
        first.join().unwrap().unwrap();
        second.join().unwrap().unwrap();
        assert_idle(&sink);
    }

    #[test]
    fn waiting_for_a_large_whole_frame_that_goes_out_slowly_is_no_stall() {
        let (mut host, sink) = pair();
        send(&sink, Kind::Result, 1, 60 * MIB).unwrap();
        wait_until(&sink, "run 1 begins", |s| s.begun.len() == 1);
        send(&sink, Kind::ListPrefixesResult, 1000, 60 * MIB).unwrap();
        host.read_up_to_a_whole_frame(1);
        let third = sending(&sink, Kind::Result, 2, 60 * MIB);
        wait_until(&sink, "it waits", |s| s.large_line.len() == 1);
        let from = std::time::Instant::now();
        let mut some = vec![0; MIB / 2];
        while from.elapsed() < OUTBOX_STALL_TIMEOUT * 3 / 2 {
            std::io::Read::read_exact(&mut host.stream, &mut some).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let state = sink.inner.state.lock().unwrap();
        assert!(state.writing_large > 0 && state.dead.is_none());
        assert!(!third.is_finished());
    }

    #[test]
    fn what_fits_the_queue_budget_also_keeps_to_the_bound() {
        let (mut host, sink) = pair();
        send(&sink, Kind::Result, 1, 60 * MIB).unwrap();
        wait_until(&sink, "run 1 begins", |s| s.begun.len() == 1);
        send(&sink, Kind::ListPrefixesResult, 1000, 60 * MIB).unwrap();
        host.read_up_to_a_whole_frame(1);
        // Nothing is read now, so 60 + 60 + 6 MiB stay in.
        send(&sink, Kind::Result, 2, 6 * MIB).unwrap();
        let mut run_id = 10;
        while sink.inner.state.lock().unwrap().admits(60_000, false, None) {
            send(&sink, Kind::StreamPull, run_id, 60_000).unwrap();
            run_id += 1;
        }
        assert_within_bound(&sink);
        let last = sending(&sink, Kind::StreamPull, run_id, 60_000);
        let mut done = 0;
        while done < run_id - 10 + 4 {
            if let Read::Message(..) = host.read() {
                done += 1;
            }
        }
        last.join().unwrap().unwrap();
        assert_idle(&sink);
    }

    #[test]
    fn a_large_message_that_would_pass_the_bound_waits_for_the_begun_value() {
        let (mut host, sink) = pair();
        let most = DEFAULT_MAX_FRAME_LENGTH as usize - 1;
        send(&sink, Kind::Result, 1, most).unwrap();
        wait_until(&sink, "run 1 begins", |s| s.begun.len() == 1);
        for run_id in 10..30 {
            send(&sink, Kind::StreamPull, run_id, 60_000).unwrap();
        }
        let second = sending(&sink, Kind::Result, 2, most);
        wait_until(&sink, "run 2 waits", |s| s.large_line.len() == 1);
        let mut done = 0;
        while done < 22 {
            if let Read::Message(..) = host.read() {
                done += 1;
            }
            assert_within_bound(&sink);
        }
        second.join().unwrap().unwrap();
        assert_idle(&sink);
    }

    #[test]
    fn large_producers_get_in_in_order_under_steady_small_and_large_traffic() {
        let (mut host, sink) = pair();
        send(&sink, Kind::Result, 1, MIB).unwrap();
        wait_until(&sink, "run 1 begins", |s| s.begun.len() == 1);
        send(&sink, Kind::Result, 2, 10 * MIB).unwrap();
        let mut producers = Vec::new();
        for (at, len) in [40, 5, 5, 5].into_iter().enumerate() {
            producers.push(sending(&sink, Kind::Result, 3 + at as u32, len * MIB));
            wait_until(&sink, "it waits", |s| s.large_line.len() == at + 1);
        }
        // A full `StreamChunk` does not join them, nor wait for them.
        send(&sink, Kind::StreamChunk, 1000, 65536 + 12).unwrap();
        assert_eq!(sink.inner.state.lock().unwrap().large_line.len(), 4);
        // More small messages than the socket holds are always waiting: one
        // follows for each that was read.
        let (more, wanted) = std::sync::mpsc::channel();
        for _ in 0..60 {
            more.send(()).unwrap();
        }
        let sender = sink.clone();
        let small = std::thread::spawn(move || {
            let value = payload(1000, 60_000);
            for () in wanted {
                sender
                    .send_frame(Kind::StreamPull, value.clone(), Vec::new())
                    .unwrap();
            }
        });
        let (mut begun, mut done, mut read) = (Vec::new(), 0, 0);
        while done < 6 {
            read += 1;
            let in_line = !producers[0].is_finished();
            assert!(read < 3000 || !in_line, "run 3 never gets in: {begun:?}");
            match host.read() {
                Read::Piece(run_id) if !begun.contains(&run_id) => begun.push(run_id),
                Read::Message(Kind::StreamPull, ..) if in_line => more.send(()).unwrap(),
                Read::Message(Kind::Result, ..) => done += 1,
                _ => {}
            }
            assert_within_bound(&sink);
        }
        drop(more);
        assert_eq!(begun, [1, 2, 3, 4, 5, 6]);
        small.join().unwrap();
        for producer in producers {
            producer.join().unwrap().unwrap();
        }
    }

    #[test]
    fn no_producer_stays_in_line_on_a_dead_connection() {
        let (_host, sink) = pair();
        send(&sink, Kind::Result, 1, 2 * MIB).unwrap();
        wait_until(&sink, "run 1 begins", |s| s.begun.len() == 1);
        send(&sink, Kind::Result, 2, 10 * MIB).unwrap();
        let waiting = [3, 4].map(|run_id| sending(&sink, Kind::Result, run_id, 10 * MIB));
        wait_until(&sink, "both wait", |s| s.large_line.len() == 2);
        // Nobody reads: the stall bound ends the connection for both.
        for producer in waiting {
            producer.join().unwrap().unwrap_err();
        }
        send(&sink, Kind::Result, 5, 10 * MIB).unwrap_err();
        assert!(sink.inner.state.lock().unwrap().large_line.is_empty());
    }

    #[test]
    fn a_peer_that_stops_reading_a_value_ends_the_connection() {
        let (_host, sink) = pair();
        send(&sink, Kind::Result, 1, 16 * MIB).unwrap();
        let from = std::time::Instant::now();
        sink.flush();
        assert!(from.elapsed() < 2 * OUTBOX_STALL_TIMEOUT);
        let e = send(&sink, Kind::Result, 2, 100).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe);
        assert!(e.to_string().contains("no progress"), "{e}");
    }
}
