//! One connection's outbound frame queue and its writer thread.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, Ordering};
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
/// waiting add up to at most: one value under way and one waiting, less room
/// for a small frame being written, which is not counted.
const OUTBOX_MAX_HELD: usize = 2 * (DEFAULT_MAX_FRAME_LENGTH - PIECE_MAX_FRAME) as usize;
const _: () = assert!(
    OUTBOX_MAX_HELD + STREAM_CHUNK_MAX_FRAME as usize <= 2 * DEFAULT_MAX_FRAME_LENGTH as usize
);

/// Room in [`OUTBOX_MAX_HELD`] that large messages leave to small ones.
const SMALL_RESERVE: usize = 1024 * 1024;

/// How long the outbox tolerates zero write progress — a producer waiting
/// for queue space, or the writer thread retrying a jammed socket — before
/// the connection is declared dead. The host's `STALL_LIMIT_MS` for its own
/// sending is the same: change both. The host drains its socket continuously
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
const INLINE_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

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

#[cfg_attr(test, derive(Default))]
struct OutboxState {
    queue: VecDeque<Queued>,
    /// Per run with a value begun or in `blocked`: its later messages, which
    /// go back to the queue's front once the value is out.
    held: HashMap<u32, VecDeque<Queued>>,
    /// Values that cannot begin yet: with them, those begun would exceed
    /// the frame ceiling, or one before them has no piece out.
    blocked: VecDeque<Queued>,
    /// Run and total of each value begun and not finished, oldest first.
    begun: VecDeque<(u32, usize)>,
    /// How many of `begun` have no piece out yet.
    unsent: usize,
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
    /// framing integrity; `next` decides the order of queued frames (inline
    /// is only taken when the queue is empty, so nothing is bypassed).
    writing: bool,
    /// The socket token is held on the inline fast path.
    inline: bool,
    /// Frames taken for writing so far.
    accepted: u64,
    /// The `seq` of the frame the holder of the socket token writes.
    writing_seq: Option<u64>,
    /// The `seq` of the newest `Result` the writer thread began. One written
    /// inline does not count: no older one waits then.
    newest_result: u64,
    /// Runs without their `run_answered` yet, which follows the completion.
    open_runs: usize,
    /// The run whose `Started` the writer thread is writing; `None` once
    /// withdrawn.
    writing_started: Option<u32>,
    /// The writer thread waits for a frame; a sender waits for an inline write.
    #[cfg(test)]
    writer_waits: bool,
    #[cfg(test)]
    sender_waits: bool,
    /// Nobody woke that sender: its wait ran out.
    #[cfg(test)]
    sender_timed_out: bool,
}

impl OutboxState {
    /// Nothing was left to write, and nothing was written, for
    /// [`OUTBOX_STALL_TIMEOUT`] since the drain. `idle` keeps the frames
    /// accepted, all of them out, when that began, and the time.
    fn idle_too_long(
        &self,
        idle: &mut Option<(u64, std::time::Instant)>,
        drained: bool,
        now: std::time::Instant,
    ) -> bool {
        if !drained || !self.is_out(self.accepted) {
            *idle = None;
            return false;
        }
        match *idle {
            Some((accepted, since)) if accepted == self.accepted => {
                now.duration_since(since) >= OUTBOX_STALL_TIMEOUT
            }
            _ => {
                *idle = Some((self.accepted, now));
                false
            }
        }
    }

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
                    // Its first piece stays behind those of all before it.
                    let behind = !self.blocked.is_empty() || self.unsent > 0;
                    if behind || !self.begin(&mut next.frame) {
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

    /// Before a frame's first write: a `Result` gives no opinion on the runs
    /// allowed when one queued after it began to go out before it.
    fn clear_old_allowance(&mut self, next: &mut Queued) {
        let (OutFrame::Frame {
            message_type: RustToTsMessageType::Result,
            head,
            ..
        }
        | OutFrame::Large {
            message_type: RustToTsMessageType::Result,
            head,
            sent: 0,
            ..
        }) = &mut next.frame
        else {
            return;
        };
        if next.seq > self.newest_result {
            self.newest_result = next.seq;
        } else if let Some(allowance) = head.get_mut(4..8) {
            allowance.fill(0);
        }
    }

    /// None of the first `accepted` frames is waiting or being written.
    fn is_out(&self, accepted: u64) -> bool {
        let held = self.held.values().flatten();
        let mut waiting = self.queue.iter().chain(&self.blocked).chain(held);
        self.writing_seq.is_none_or(|seq| seq > accepted) && waiting.all(|q| q.seq > accepted)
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
        self.unsent += 1;
        true
    }

    /// `len` more bytes of `value` are out: it waits for its next turn, or
    /// ends and lets go what waited for it.
    fn piece_out(&mut self, mut value: Queued, len: usize) {
        let OutFrame::Large { run_id, sent, .. } = &mut value.frame else {
            return;
        };
        let run_id = *run_id;
        if *sent == 0 {
            self.unsent -= 1;
        }
        *sent += len;
        if value.frame.len() > 0 {
            self.queue.push_back(value);
        } else {
            self.begun.retain(|(run, _)| *run != run_id);
            for later in self.held.remove(&run_id).into_iter().flatten().rev() {
                self.queue.push_front(later);
            }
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
    /// Bytes the socket took, whoever wrote them, also within a frame.
    bytes_out: AtomicU64,
    /// For unblocking both socket halves when the outbox dies: the writer
    /// may be parked in `write_all` and the session demux in its read.
    stream: UnixStream,
    /// The frame counts a thread found not written yet in
    /// [`Outbox::wait_written`].
    #[cfg(test)]
    waits: Mutex<std::collections::HashSet<u64>>,
    /// `flush_runs` found a run without its `run_answered`.
    #[cfg(test)]
    awaits_runs: std::sync::atomic::AtomicBool,
    /// The writer never gives up on a peer that reads nothing.
    #[cfg(test)]
    patient: std::sync::atomic::AtomicBool,
    /// While set, senders of a `Result` wait here; how many do.
    #[cfg(test)]
    results_held: Mutex<Option<usize>>,
}

impl OutboxShared {
    /// Mark the outbox dead and wake everything parked on it. Idempotent —
    /// the first reason wins.
    fn kill(&self, state: &mut OutboxState, reason: String) {
        if state.dead.is_none() {
            state.dead = Some(reason);
            // One by one: macOS refuses `Both` once the peer ended its sending side.
            for half in [std::net::Shutdown::Write, std::net::Shutdown::Read] {
                self.stream.shutdown(half).ok();
            }
        }
        state.large_line.clear();
        self.not_full.notify_all();
        self.not_empty.notify_all();
    }

    /// Give back the socket token after an inline write. What was queued
    /// meanwhile is the writer thread's to drain.
    fn end_inline(&self, state: &mut OutboxState) {
        state.writing = false;
        state.inline = false;
        state.writing_seq = None;
        self.inline_done.notify_all();
        if !state.queue.is_empty() {
            self.not_empty.notify_one();
        }
    }
}

/// One connection's outbound path: an inline fast path over a bounded queue
/// with a writer thread behind it.
///
/// Session runs share their connection, and a socket write blocks when the
/// peer stops draining — under a direct-write lock that would stall the
/// writing instance mid-turn AND every other instance sharing the
/// connection, unboundedly. The queue + writer thread bound that: a stalled
/// peer parks the WRITER, producers fill the queue (bounded as `admits`
/// says), and whoever cannot make progress within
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
/// when the queue is empty. A run message too long for one frame is never
/// written inline: the writer thread sends one piece of it per turn. Behind it
/// wait its own run's messages, and large ones for which there is no room yet.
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
                unsent: 0,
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
                newest_result: 0,
                open_runs: 0,
                writing_started: None,
                #[cfg(test)]
                writer_waits: false,
                #[cfg(test)]
                sender_waits: false,
                #[cfg(test)]
                sender_timed_out: false,
            }),
            not_full: std::sync::Condvar::new(),
            not_empty: std::sync::Condvar::new(),
            inline_done: std::sync::Condvar::new(),
            bytes_out: AtomicU64::new(0),
            stream: stream.try_clone()?,
            #[cfg(test)]
            waits: Mutex::default(),
            #[cfg(test)]
            awaits_runs: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            patient: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            results_held: Mutex::new(None),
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
        self.wait_written(self.accepted());
    }

    pub(crate) fn run_began(&self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        state.open_runs += 1;
    }

    /// The run's completion was sent, or could not be.
    pub(crate) fn run_answered(&self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        state.open_runs -= 1;
    }

    /// Wait for the `run_answered` of every run too, then `flush`. A
    /// `drained` child has no run in flight, only completions on their way
    /// here: if the wait goes on for [`OUTBOX_STALL_TIMEOUT`] with nothing
    /// left to write, the connection is ended.
    pub(crate) fn flush_runs(&self, drained: impl Fn() -> bool) {
        let mut idle = None;
        loop {
            let drained = drained();
            let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.open_runs == 0 || state.dead.is_some() {
                break;
            }
            if state.idle_too_long(&mut idle, drained, std::time::Instant::now()) {
                // Under the lock: a frame sent now fails, none is lost silently.
                let reason = "timed out waiting for a run's end after the drain".to_string();
                iso4_core::log!("[iso4-v8] {reason} — closing");
                self.inner.kill(&mut state, reason);
                break;
            }
            drop(state);
            #[cfg(test)]
            self.inner
                .awaits_runs
                .store(true, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        self.flush();
    }

    /// `send_frame`, then wait as `flush` does, but not for frames accepted
    /// after this one.
    pub(crate) fn send_and_wait(
        &self,
        message_type: RustToTsMessageType,
        head: Vec<u8>,
        tail: Vec<u8>,
    ) -> io::Result<()> {
        let accepted = self.enqueue(message_type, head, tail)?;
        self.wait_written(accepted);
        let state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.is_out(accepted) {
            return Ok(());
        }
        let reason = state.dead.clone().unwrap_or_default();
        Err(io::Error::new(io::ErrorKind::BrokenPipe, reason))
    }

    fn wait_written(&self, accepted: u64) {
        while !self.written(accepted) {
            #[cfg(test)]
            self.inner
                .waits
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(accepted);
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
        state.dead.is_some() || state.is_out(accepted)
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
            #[cfg(test)]
            {
                state.sender_waits = true;
            }
            let waited = self
                .inner
                .inline_done
                .wait_timeout_while(state, INLINE_WAIT, |s| s.inline && s.queue.is_empty())
                .unwrap_or_else(|p| p.into_inner());
            state = waited.0;
            #[cfg(test)]
            {
                state.sender_timed_out = waited.1.timed_out();
            }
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
        let mut progress = FrameProgress::new(&bytes, &[], &[], &self.inner.bytes_out);
        // Never waits for the host: the caller is a core thread.
        let outcome = progress.write_some(&mut NoWait(&self.inner.stream), None);
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        self.inner.end_inline(&mut state);
        match outcome {
            Ok(true) => Ok(true),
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
    /// with `TimedOut` when it waits for room and no byte goes out for the
    /// stall bound — which also declares the connection dead.
    pub(crate) fn send_frame(
        &self,
        message_type: RustToTsMessageType,
        head: Vec<u8>,
        tail: Vec<u8>,
    ) -> io::Result<()> {
        #[cfg(test)]
        if message_type == RustToTsMessageType::Result {
            self.inner.pass_result();
        }
        self.enqueue(message_type, head, tail).map(|_| ())
    }

    /// `send_frame`, returning the frame's place in the count of accepted ones.
    fn enqueue(
        &self,
        message_type: RustToTsMessageType,
        head: Vec<u8>,
        tail: Vec<u8>,
    ) -> io::Result<u64> {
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
        // `bytes_out` at the last look, and since when it has not changed.
        let mut seen = (0, None);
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
                let mut progress =
                    FrameProgress::new(&envelope, &head, &tail, &self.inner.bytes_out);
                // Bounded exposure: one attempt window in total. Worst case
                // mid-turn on a jammed or dripping socket is ~2× the attempt
                // timeout, once — later sends see the queue and skip inline.
                let deadline = Some(std::time::Instant::now() + OUTBOX_WRITE_ATTEMPT);
                #[cfg(test)]
                let deadline = deadline
                    .filter(|_| !self.inner.patient.load(std::sync::atomic::Ordering::SeqCst));
                let outcome = progress.write_some(&mut &self.inner.stream, deadline);
                let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
                if large {
                    state.writing_large = 0;
                    self.inner.not_full.notify_all();
                }
                self.inner.end_inline(&mut state);
                match outcome {
                    Ok(true) => return Ok(seq),
                    Ok(false) => {
                        // Jammed mid-frame: the unwritten remainder goes to
                        // the queue FRONT (framing integrity), and the
                        // writer thread takes over the patient retrying.
                        // The frame is accepted — same contract as enqueue.
                        let frame = OutFrame::Remainder(progress.remainder());
                        *state.waiting(frame.counts_as_large()) += frame.len();
                        state.queue.push_front(Queued { seq, frame });
                        self.inner.not_empty.notify_one();
                        return Ok(seq);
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
                return Ok(seq);
            }
            if large && ticket.is_none() {
                state.last_ticket += 1;
                let last = state.last_ticket;
                state.large_line.push_back(last);
                ticket = Some(last);
            }
            // Any byte out counts, a wake-up without room does not.
            let out = self.inner.bytes_out.load(Ordering::Relaxed);
            let now = std::time::Instant::now();
            let since = match seen {
                (before, Some(since)) if before == out => since,
                _ => now,
            };
            seen = (out, Some(since));
            let left = OUTBOX_STALL_TIMEOUT.saturating_sub(now.duration_since(since));
            if left.is_zero() {
                let reason = format!(
                    "outbound queue stalled for {OUTBOX_STALL_TIMEOUT:?} — the host \
                     stopped draining the connection"
                );
                self.inner.kill(&mut state, reason.clone());
                return Err(io::Error::new(io::ErrorKind::TimedOut, reason));
            }
            let woken = self.inner.not_full.wait_timeout(state, left);
            state = woken.unwrap_or_else(|p| p.into_inner()).0;
        }
    }
}

/// Resumable vectored write of one frame (envelope + payload pieces),
/// tracking progress across bounded attempts so a jammed socket can hand
/// the remainder over mid-frame.
struct FrameProgress<'a> {
    parts: [&'a [u8]; 3],
    written: usize,
    bytes_out: &'a AtomicU64,
}

impl<'a> FrameProgress<'a> {
    fn new(envelope: &'a [u8], head: &'a [u8], tail: &'a [u8], bytes_out: &'a AtomicU64) -> Self {
        Self {
            parts: [envelope, head, tail],
            written: 0,
            bytes_out,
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
                Ok(n) => {
                    self.written += n;
                    self.bytes_out.fetch_add(n as u64, Ordering::Relaxed);
                }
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
                    if let Some(mut next) = state.next() {
                        state.clear_old_allowance(&mut next);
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
                #[cfg(test)]
                {
                    state.writer_waits = true;
                }
                state = inner
                    .not_empty
                    .wait(state)
                    .unwrap_or_else(|p| p.into_inner());
                #[cfg(test)]
                {
                    state.writer_waits = false;
                }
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
        let mut progress = FrameProgress::new(envelope_slice, head, tail, &inner.bytes_out);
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
                        #[cfg(test)]
                        if inner.patient.load(std::sync::atomic::Ordering::SeqCst) {
                            continue;
                        }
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
        if state.writing_large != 0 {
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

/// Lets a test stop the writer of a session's outbox without keeping the
/// connection open.
#[cfg(test)]
pub(crate) struct Watch(std::sync::Weak<OutboxShared>);

/// Nothing goes out while this lives: frames queue, and no stall clock runs.
/// Dropped by a failed check too, or the writer thread would stay parked.
#[cfg(test)]
pub(crate) struct WriterHeld(Arc<OutboxShared>);

/// A run stands right before its `Result` while this lives.
#[cfg(test)]
pub(crate) struct ResultsHeld(Arc<OutboxShared>);

#[cfg(test)]
pub(crate) struct StuckRun(Arc<OutboxShared>);

#[cfg(test)]
mod held {
    use super::*;
    use std::time::{Duration, Instant};

    const SOON: Duration = Duration::from_secs(20);

    impl Outbox {
        pub(crate) fn watch(&self) -> Watch {
            Watch(Arc::downgrade(&self.inner))
        }
    }

    impl Watch {
        /// The runs whose `Started` is not out yet, in their order.
        pub(crate) fn waiting_started(&self) -> Vec<u32> {
            let inner = self.0.upgrade().expect("the connection is open");
            let state = inner.state.lock().unwrap();
            let queued = state.queue.iter().filter_map(|queued| match &queued.frame {
                OutFrame::Started { run_id, .. } => Some(*run_id),
                _ => None,
            });
            state.writing_started.into_iter().chain(queued).collect()
        }

        /// From now on no stall ends the connection, and an inline write has no
        /// deadline of its own.
        pub(crate) fn never_stalls(&self) {
            let inner = self.0.upgrade().expect("the connection is open");
            inner
                .patient
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        /// Count a run that never completes.
        pub(crate) fn stuck_run(&self) -> StuckRun {
            let inner = self.0.upgrade().expect("the connection is open");
            inner.state.lock().unwrap().open_runs += 1;
            StuckRun(inner)
        }

        /// Keep every `Result` from being sent.
        pub(crate) fn hold_results(&self) -> ResultsHeld {
            let inner = self.0.upgrade().expect("the connection is open");
            *inner.results_held.lock().unwrap() = Some(0);
            ResultsHeld(inner)
        }

        /// Stop the writer once everything sent so far is out.
        pub(crate) fn hold(&self) -> WriterHeld {
            let inner = self.0.upgrade().expect("the connection is open");
            let deadline = Instant::now() + SOON;
            loop {
                let mut state = inner.state.lock().unwrap();
                assert!(state.dead.is_none(), "{:?}", state.dead);
                let waiting = !state.queue.is_empty() || !state.held.is_empty();
                if !state.writing && !waiting {
                    state.writing = true;
                    drop(state);
                    return WriterHeld(inner);
                }
                drop(state);
                assert!(Instant::now() < deadline, "the queue never emptied");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    pub(super) fn until(what: &str, mut holds: impl FnMut() -> bool) {
        let deadline = Instant::now() + SOON;
        while !holds() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    impl OutboxShared {
        pub(super) fn pass_result(&self) {
            if let Some(waiting) = self.results_held.lock().unwrap().as_mut() {
                *waiting += 1;
            }
            until("the Results are held too long", || {
                self.results_held.lock().unwrap().is_none()
            });
        }
    }

    impl ResultsHeld {
        /// Return once a run is about to send its `Result`.
        pub(crate) fn until_one_waits(&self) {
            until("no run ended", || {
                self.0.results_held.lock().unwrap().is_some_and(|n| n > 0)
            });
        }

        /// Return once the ending session found that `Result` missing.
        pub(crate) fn until_missed(&self) {
            until("the session does not wait for the Result", || {
                self.0.awaits_runs.load(std::sync::atomic::Ordering::SeqCst)
            });
        }
    }

    impl Drop for ResultsHeld {
        fn drop(&mut self) {
            *self
                .0
                .results_held
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = None;
        }
    }

    impl StuckRun {
        /// Why the connection was ended, once it was.
        pub(crate) fn end_reason(&self) -> String {
            let mut reason = None;
            until("the connection is not ended", || {
                reason = self.0.state.lock().unwrap().dead.clone();
                reason.is_some()
            });
            reason.unwrap()
        }
    }

    impl WriterHeld {
        /// How many frames are accepted, and how many are out without a gap.
        pub(crate) fn counts(&self) -> (u64, u64) {
            let state = self.0.state.lock().unwrap();
            let out = (0..=state.accepted).rev().find(|n| state.is_out(*n));
            (state.accepted, out.unwrap_or(0))
        }

        /// Return once a thread waits, after a look, until `accepted` frames
        /// are written.
        pub(crate) fn until_awaited(&self, accepted: u64) {
            let deadline = Instant::now() + SOON;
            while !self.0.waits.lock().unwrap().contains(&accepted) {
                assert!(
                    Instant::now() < deadline,
                    "nobody waits for frame {accepted}, only for {:?} of {:?}",
                    self.0.waits.lock().unwrap(),
                    self.counts()
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        /// Write the oldest queued frame in the writer's place.
        pub(crate) fn write_one(&self) {
            let mut state = self.0.state.lock().unwrap();
            let Some(OutFrame::Frame {
                message_type,
                head,
                tail,
            }) = state.next().map(|queued| queued.frame)
            else {
                panic!("no whole frame is queued");
            };
            let payload = [head, tail].concat();
            iso4_wire::frame::write_rust_to_ts_frame(&mut &self.0.stream, message_type, &payload)
                .unwrap();
        }
    }

    impl Drop for WriterHeld {
        fn drop(&mut self) {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            state.writing = false;
            self.0.not_empty.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::held::until;
    use super::*;
    use iso4_wire::frame::{read_rust_to_ts_frame, RustToTsMessageType as Kind};
    use iso4_wire::pieces::{Arrival, Assembler};

    const SOON: std::time::Duration = std::time::Duration::from_secs(20);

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
    fn a_connection_is_idle_too_long_only_drained_and_without_any_write() {
        let start = std::time::Instant::now();
        let after = |quarters| start + OUTBOX_STALL_TIMEOUT * quarters / 4;
        let mut idle = None;
        // Quarters of the limit, drained, accepted, written, too long.
        for (time, drained, accepted, written, too_long) in [
            (0, false, 0, 0, false),
            (8, false, 0, 0, false),
            (9, true, 0, 0, false),
            (12, true, 0, 0, false),
            // Written between two looks.
            (13, true, 1, 1, false),
            (16, true, 1, 1, false),
            // A slow write.
            (17, true, 2, 1, false),
            (30, true, 2, 1, false),
            (31, true, 2, 2, false),
            (34, true, 2, 2, false),
            (35, true, 2, 2, true),
        ] {
            let state = OutboxState {
                accepted,
                writing_seq: (written < accepted).then_some(accepted),
                ..OutboxState::default()
            };
            let is = state.idle_too_long(&mut idle, drained, after(time));
            assert_eq!(is, too_long, "at {time}");
        }
    }

    /// Runs `flush_runs` on a thread. The first receiver gets the time of each look,
    /// the second of the end.
    fn flushing_runs(
        sink: &Outbox,
        drained: &Arc<std::sync::atomic::AtomicBool>,
    ) -> (
        std::sync::mpsc::Receiver<std::time::Instant>,
        std::sync::mpsc::Receiver<()>,
    ) {
        let (look_tx, looks) = std::sync::mpsc::channel();
        let (end_tx, end) = std::sync::mpsc::channel();
        let (sink, drained) = (sink.clone(), Arc::clone(drained));
        std::thread::spawn(move || {
            sink.flush_runs(|| {
                // A failed test must not leave this thread looking for ever.
                look_tx.send(std::time::Instant::now()).is_err()
                    || drained.load(std::sync::atomic::Ordering::SeqCst)
            });
            let _ = end_tx.send(());
        });
        (looks, end)
    }

    /// Return once a look later than the limit after the first one is over.
    fn look_past_the_limit(looks: &std::sync::mpsc::Receiver<std::time::Instant>) {
        let next = || looks.recv_timeout(SOON).expect("it looks again");
        // The second look proves that the first one is over.
        next();
        let first = next();
        while next() - first < OUTBOX_STALL_TIMEOUT * 3 / 2 {}
        next();
    }

    #[test]
    fn a_run_without_a_completion_ends_the_connection_only_once_drained() {
        let (_host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        sink.run_began();
        sink.run_began();
        let drained = Arc::default();
        let (looks, end) = flushing_runs(&sink, &drained);
        sink.run_answered();
        look_past_the_limit(&looks);
        assert!(sink.inner.state.lock().unwrap().dead.is_none());
        drained.store(true, std::sync::atomic::Ordering::SeqCst);
        end.recv_timeout(SOON).expect("the wait ends");
        let late = sink.send_frame(RustToTsMessageType::Log, vec![1], Vec::new());
        assert!(late.unwrap_err().to_string().contains("timed out waiting"));
    }

    #[test]
    fn a_dead_connection_waits_for_no_run() {
        let (_host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        sink.run_began();
        let (looks, end) = flushing_runs(&sink, &Arc::default());
        looks.recv_timeout(SOON).expect("it looks");
        let mut state = sink.inner.state.lock().unwrap();
        sink.inner.kill(&mut state, "on purpose".to_string());
        drop(state);
        end.recv_timeout(SOON).expect("the wait ends");
    }

    #[test]
    fn a_completion_queued_behind_a_blocked_write_still_goes_out() {
        let (mut host, runtime) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(SOON)).unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        let writer = sink.watch().hold();
        let log = |n: u8| {
            sink.send_frame(RustToTsMessageType::Log, vec![n], Vec::new())
                .unwrap();
        };
        sink.run_began();
        log(1);
        let (looks, end) = flushing_runs(&sink, &Arc::new(true.into()));
        look_past_the_limit(&looks);
        log(2);
        sink.run_answered();
        writer.until_awaited(2);
        drop(writer);
        for n in [1, 2] {
            assert_eq!(read_rust_to_ts_frame(&mut host).unwrap().payload, [n]);
        }
        end.recv_timeout(SOON).expect("the flush ends");
        assert!(sink.inner.state.lock().unwrap().dead.is_none());
    }

    #[test]
    fn a_flush_waits_for_the_frames_before_it_only() {
        let (mut host, runtime) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(SOON)).unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        let writer = sink.watch().hold();
        let log = |n: u8| {
            sink.send_frame(RustToTsMessageType::Log, vec![n], Vec::new())
                .unwrap();
        };
        log(1);
        let (flushed_tx, flushed) = std::sync::mpsc::channel();
        let flusher = sink.clone();
        let flushing = std::thread::spawn(move || {
            for _ in 0..2 {
                flusher.flush();
                let state = flusher.inner.state.lock().unwrap();
                let _ = flushed_tx.send([state.is_out(1), state.is_out(2)]);
            }
        });
        writer.until_awaited(1);
        log(2);
        assert_eq!(writer.counts(), (2, 0));
        assert!(!sink.written(1), "the first is not out");

        writer.write_one();
        assert_eq!(read_rust_to_ts_frame(&mut host).unwrap().payload, [1]);
        let out = flushed.recv_timeout(SOON).expect("the first flush ends");
        assert_eq!(out, [true, false], "ended once the first was out");
        assert_eq!(writer.counts(), (2, 1), "the second still waits");
        assert!(!sink.written(2));

        writer.until_awaited(2);
        drop(writer);
        assert_eq!(read_rust_to_ts_frame(&mut host).unwrap().payload, [2]);
        let out = flushed.recv_timeout(SOON).expect("the second flush ends");
        assert_eq!(out, [true, true]);
        joined(flushing);
        let state = sink.inner.state.lock().unwrap();
        assert!(state.dead.is_none() && state.is_out(2));
    }

    /// An outbox whose unread socket holds up the 4 MB frame before a
    /// `Started` for run 1, and what says that the `Started` is out.
    fn started_behind_a_big_frame() -> (UnixStream, Outbox, std::sync::mpsc::Receiver<()>) {
        let (host, runtime) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(SOON)).unwrap();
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

    #[test]
    fn a_started_is_out_at_once_on_a_free_socket() {
        let (mut host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        assert!(sink.send_started(7, || unreachable!()).unwrap());
        assert_eq!(sink.accepted(), 1);
        assert!(sink.written(1));
        host.set_read_timeout(Some(SOON)).unwrap();
        let frame = read_rust_to_ts_frame(&mut host).unwrap();
        assert_eq!(frame.message_type, RustToTsMessageType::Started);
        assert_eq!(frame.payload, 7u32.to_be_bytes());
    }

    #[test]
    fn a_started_frame_is_its_length_its_type_and_the_run() {
        let kind = RustToTsMessageType::Started as u8;
        assert_eq!(started_bytes(0x0102_0304), [0, 0, 0, 5, kind, 1, 2, 3, 4]);
    }

    #[test]
    fn a_frame_queued_while_another_goes_out_is_not_left_behind() {
        let (mut host, runtime) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(SOON)).unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        // Only a wake-up gets the frame out.
        until("the writer is busy", || {
            sink.inner.state.lock().unwrap().writer_waits
        });
        let mut state = sink.inner.state.lock().unwrap();
        state.writing = true;
        state.inline = true;
        let frame = OutFrame::Frame {
            message_type: RustToTsMessageType::Log,
            head: vec![1],
            tail: Vec::new(),
        };
        state.accepted += 1;
        let seq = state.accepted;
        state.small_waiting += frame.len();
        state.queue.push_back(Queued { seq, frame });
        sink.inner.end_inline(&mut state);
        assert!(!state.writing && !state.inline);
        drop(state);
        let frame = read_rust_to_ts_frame(&mut host).expect("nobody woke the writer");
        assert_eq!(frame.message_type, RustToTsMessageType::Log);
    }

    #[test]
    fn a_started_behind_a_short_inline_write_still_goes_out_at_once() {
        let (mut host, runtime) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(SOON)).unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        {
            let mut state = sink.inner.state.lock().unwrap();
            state.writing = true;
            state.inline = true;
        }
        std::thread::scope(|s| {
            let started = s.spawn(|| sink.send_started(1, || unreachable!()));
            until("it does not wait", || {
                sink.inner.state.lock().unwrap().sender_waits
            });
            sink.inner.end_inline(&mut sink.inner.state.lock().unwrap());
            assert!(started.join().unwrap().unwrap());
            let state = sink.inner.state.lock().unwrap();
            assert!(!state.sender_timed_out, "nobody woke it");
        });
        let frame = read_rust_to_ts_frame(&mut host).unwrap();
        assert_eq!(frame.message_type, RustToTsMessageType::Started);
    }

    /// Leaves no room at all in the socket; returns the bytes it took.
    fn fill(mut stream: &UnixStream) -> usize {
        stream.set_nonblocking(true).unwrap();
        let mut filled = 0;
        while let Ok(wrote) = stream.write(&[0]) {
            filled += wrote;
        }
        stream.set_nonblocking(false).unwrap();
        filled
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
        host.set_read_timeout(Some(SOON)).unwrap();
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
        let queued_bytes = || sink.inner.state.lock().unwrap().small_waiting;
        let deadline = std::time::Instant::now() + SOON;
        while sink.inner.state.lock().unwrap().queue.len() > 1 {
            assert!(std::time::Instant::now() < deadline, "the writer is idle");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(queued_bytes(), 4, "the run id of the Started");
        sink.withdraw_started(1);
        assert_eq!(queued_bytes(), 0);
        sink.send_frame(RustToTsMessageType::Result, vec![1], Vec::new())
            .unwrap();
        read_rust_to_ts_frame(&mut host).expect("the big frame");
        let next = read_rust_to_ts_frame(&mut host).expect("the frame after");
        assert_eq!(next.message_type, RustToTsMessageType::Result);
        flush_soon(&sink);
        let told = out.recv_timeout(SOON);
        let forgotten = Err(std::sync::mpsc::RecvTimeoutError::Disconnected);
        assert_eq!(told, forgotten, "told of a withdrawn one");
    }

    #[test]
    fn a_withdrawn_started_lets_a_waiting_frame_in() {
        let (host, sink, _out) = started_behind_a_big_frame();
        until("the writer holds the big frame", || {
            sink.inner.state.lock().unwrap().queue.len() == 1
        });
        // With the four bytes of the Started the queue is full.
        let mut room = OUTBOX_CAP_BYTES - 4;
        while room > 0 {
            let len = room.min(32 * 1024);
            sink.send_frame(RustToTsMessageType::Log, vec![0; len], Vec::new())
                .unwrap();
            room -= len;
        }
        std::thread::scope(|scope| {
            let waiting =
                scope.spawn(|| sink.send_frame(RustToTsMessageType::Log, vec![1; 4], Vec::new()));
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(!waiting.is_finished(), "the queue is not full");
            sink.withdraw_started(1);
            // Nobody reads: without the wake-up it waits until the connection is given up.
            waiting.join().unwrap().expect("room for the frame");
        });
        drop(host);
    }

    #[test]
    fn a_started_the_writer_already_holds_can_be_withdrawn() {
        let (mut host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        host.set_read_timeout(Some(SOON)).unwrap();
        // Fill the socket itself, so that the Started is next to be written.
        let filled = fill(&runtime);
        let (tx, told) = std::sync::mpsc::channel::<()>();
        assert!(!sink
            .send_started(1, || {
                Box::new(move || {
                    tx.send(()).ok();
                })
            })
            .unwrap());
        // A poisoned lock: the writer died over its count of bytes.
        until("the writer is idle", || {
            sink.inner.state.lock().unwrap().writing_started == Some(1)
        });
        sink.withdraw_started(1);
        // Room in the socket before the attempt under way ends would let it out.
        until("the writer still tries", || {
            let state = sink.inner.state.lock().unwrap();
            assert_eq!(state.dead, None);
            !state.writing && state.is_out(state.accepted)
        });
        assert_eq!(
            told.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected),
            "told of a withdrawn one"
        );
        sink.send_frame(RustToTsMessageType::Result, vec![1], Vec::new())
            .unwrap();
        io::Read::read_exact(&mut host, &mut vec![0; filled]).expect("the filler");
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
    fn waiting_for_a_frame_the_lost_connection_never_took_fails() {
        let (host, runtime) = UnixStream::pair().unwrap();
        let sink = Outbox::spawn(&runtime).unwrap();
        let writer = sink.watch().hold();
        let waiting = sink.clone();
        let sending = std::thread::spawn(move || {
            waiting.send_and_wait(RustToTsMessageType::Log, vec![1], Vec::new())
        });
        // Accepted before the connection is lost.
        writer.until_awaited(1);
        drop(host);
        drop(writer);
        let sent = joined(sending);
        assert_eq!(sent.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        let state = sink.inner.state.lock().unwrap();
        assert!(state.accepted == 1 && !state.is_out(1));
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

    /// The thread's result; one that hangs fails the test.
    fn joined<T>(thread: std::thread::JoinHandle<T>) -> T {
        let deadline = std::time::Instant::now() + SOON;
        while !thread.is_finished() {
            assert!(std::time::Instant::now() < deadline, "a thread hangs");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        thread.join().unwrap()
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
        // A `Result`'s allowance: none, as in one that a later one overtook.
        if let Some(allowance) = out.get_mut(4..8) {
            allowance.fill(0);
        }
        out
    }

    /// The host end: joins pieces, and fails on whatever a receiver refuses.
    struct Host {
        stream: UnixStream,
        pieces: Assembler,
        /// Length of the last whole message's payload.
        last: usize,
    }

    #[derive(Debug, PartialEq)]
    enum Read {
        /// A piece of this run's value, not its last.
        Piece(u32),
        /// A whole message; `true` when it came in pieces.
        Message(Kind, u32, bool),
    }

    /// Close the host's end: a producer that waits for room fails, without a panic.
    fn hang_up(host: Host, producer: std::thread::JoinHandle<io::Result<()>>) {
        drop(host);
        let e = joined(producer).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe);
        assert!(!e.to_string().contains("no progress"), "{e}");
    }

    impl Host {
        /// The next frame. A message's payload must be [`payload`]'s.
        fn read(&mut self) -> Read {
            let frame = read_rust_to_ts_frame(&mut self.stream).expect("a frame");
            self.take(frame)
        }

        /// `read`, a KiB every `pause`.
        fn read_slowly(&mut self, pause: std::time::Duration) -> Read {
            struct Slow<'a>(&'a UnixStream, std::time::Duration);
            impl io::Read for Slow<'_> {
                fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                    std::thread::sleep(self.1);
                    let len = buf.len().min(1024);
                    self.0.read(&mut buf[..len])
                }
            }
            let frame = read_rust_to_ts_frame(&mut Slow(&self.stream, pause)).expect("a frame");
            self.take(frame)
        }

        fn take(&mut self, frame: iso4_wire::frame::RustToTsFrame) -> Read {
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
            self.last = body.len();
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
        pair_on(UnixStream::pair().unwrap())
    }

    /// [`pair`] on a socket that holds less than a piece: the writer cannot
    /// finish one before the host reads it.
    fn narrow_pair() -> (Host, Outbox) {
        let ends = UnixStream::pair().unwrap();
        let room: libc::c_int = 4096;
        // SAFETY: `room` is one int, as the length says, and `ends` keeps the
        // descriptor open.
        let ok = unsafe {
            libc::setsockopt(
                ends.1.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw const room).cast(),
                size_of_val(&room) as libc::socklen_t,
            )
        };
        assert_eq!(ok, 0);
        pair_on(ends)
    }

    fn pair_on((stream, runtime): (UnixStream, UnixStream)) -> (Host, Outbox) {
        stream.set_read_timeout(Some(SOON)).unwrap();
        let pieces = Assembler::new(RUST_TO_TS_SPLIT);
        let host = Host {
            stream,
            pieces,
            last: 0,
        };
        (host, Outbox::spawn(&runtime).unwrap())
    }

    fn wait_until(sink: &Outbox, what: &str, done: impl Fn(&OutboxState) -> bool) {
        let deadline = std::time::Instant::now() + SOON;
        while !done(&sink.inner.state.lock().unwrap()) {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// [`Outbox::flush`], which must end soon.
    fn flush_soon(sink: &Outbox) {
        let flusher = sink.clone();
        joined(std::thread::spawn(move || flusher.flush()));
    }

    /// Everything is out and nothing is counted any more.
    fn assert_idle(sink: &Outbox) {
        flush_soon(sink);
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
            assert_eq!(host.last, length - 1);
            assert_eq!(
                pieces,
                (length - 1) / PIECE_MAX_DATA * usize::from(in_pieces)
            );
            joined(sending);
            assert_idle(&sink);
        }
    }

    #[test]
    fn a_long_prefix_list_and_a_stream_chunk_stay_whole() {
        let (mut host, sink) = pair();
        for kind in [Kind::ListPrefixesResult, Kind::StreamChunk] {
            send(&sink, kind, 7, 65536 + 12).unwrap();
            assert_eq!(host.read(), Read::Message(kind, 7, false));
        }
    }

    #[test]
    fn small_messages_of_other_runs_go_out_between_the_pieces_and_never_wait() {
        let (mut host, sink) = narrow_pair();
        send(&sink, Kind::Result, 1, 16 * MIB).unwrap();
        wait_until(&sink, "the first piece is being written", |s| {
            s.writing && s.unsent == 1
        });
        // Nobody reads: a producer that waited would fail on the stall bound.
        for run_id in 2..102 {
            send(&sink, Kind::StreamPull, run_id, 12).unwrap();
        }
        assert_eq!(host.read(), Read::Piece(1), "the one being written");
        for run_id in 2..102 {
            assert_eq!(host.read(), Read::Message(Kind::StreamPull, run_id, false));
        }
        assert_eq!(host.read(), Read::Piece(1));
        assert_eq!(host.messages(1), [(Kind::Result, 1)]);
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
        let read: Vec<_> = (0..8)
            .map(|_| {
                let (kind, run_id) = host.messages(1)[0];
                (kind, run_id, host.last)
            })
            .collect();
        assert_eq!(
            read,
            [
                (Kind::Result, 2, 100),
                (Kind::BridgeCall, 1, 2 * MIB),
                (Kind::BridgeCall, 1, MIB),
                (Kind::StreamPull, 1, 12),
                (Kind::Result, 1, 2 * MIB),
                (Kind::StreamChunk, 1, 65536 + 12),
                (Kind::StreamEnd, 1, 9),
                (Kind::RunComplete, 1, 100),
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
        let (mut host, sink) = narrow_pair();
        send(&sink, Kind::Result, 1, 16 * MIB).unwrap();
        wait_until(&sink, "the first piece is being written", |s| {
            s.writing && s.unsent == 1
        });
        let (tx, out) = std::sync::mpsc::channel();
        let told = move || {
            tx.send(()).ok();
        };
        assert!(!sink.send_started(2, || Box::new(told)).unwrap());
        assert_eq!(out.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        assert_eq!(host.read(), Read::Piece(1));
        assert_eq!(host.read(), Read::Message(Kind::Started, 2, false));
        out.recv_timeout(SOON).expect("said to be out");
        assert_eq!(host.read(), Read::Piece(1), "the value goes on");
    }

    #[test]
    fn a_started_held_behind_its_own_runs_value_can_be_withdrawn() {
        let (mut host, sink) = pair();
        send(&sink, Kind::Result, 1, 2 * MIB).unwrap();
        let told = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tell = Arc::clone(&told);
        let told_now = move || tell.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!sink.send_started(1, || Box::new(told_now)).unwrap());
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
        // The writer drops its callback, unused, before it ends.
        assert!(!told.load(std::sync::atomic::Ordering::SeqCst), "told");
    }

    #[test]
    fn a_flush_waits_for_a_value_before_it_and_for_no_later_one() {
        let (mut host, sink) = pair();
        send(&sink, Kind::Result, 1, 2 * MIB).unwrap();
        let before = sink.accepted();
        let (tx, flushed) = std::sync::mpsc::channel();
        let flusher = sink.clone();
        let flushing = std::thread::spawn(move || {
            flusher.flush();
            let _ = tx.send(());
        });
        let deadline = std::time::Instant::now() + SOON;
        while !sink.inner.waits.lock().unwrap().contains(&before) {
            assert!(std::time::Instant::now() < deadline, "no flush waits");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        send(&sink, Kind::Result, 2, 100).unwrap();
        send(&sink, Kind::Result, 3, 8 * MIB).unwrap();
        let all = sink.accepted();
        assert_eq!(host.messages(1), [(Kind::Result, 2)]);
        assert!(!sink.written(before), "a later message counts for nothing");
        let still = Err(std::sync::mpsc::TryRecvError::Empty);
        assert_eq!(flushed.try_recv(), still, "the flush waits for run 1");
        assert_eq!(host.messages(1), [(Kind::Result, 1)]);
        wait_until(&sink, "run 1 is out", |s| s.begun.len() == 1);
        assert!(sink.written(before));
        flushed.recv_timeout(SOON).expect("the flush ends");
        joined(flushing);
        assert!(!sink.written(all));
        assert_eq!(host.messages(1), [(Kind::Result, 3)]);
        assert_idle(&sink);
    }

    #[test]
    fn a_result_overtaken_before_its_first_write_brings_no_older_allowance() {
        let (mut host, sink) = pair();
        let result = |run_id: u32, allowance: u32, len: usize| {
            let mut out = payload(run_id, len);
            out[4..8].copy_from_slice(&allowance.to_be_bytes());
            sink.send_frame(Kind::Result, out, Vec::new()).unwrap();
        };
        let mut next = || loop {
            let frame = read_rust_to_ts_frame(&mut host.stream).expect("a frame");
            let payload = if frame.message_type == Kind::Piece {
                match host.pieces.push(&frame.payload).expect("a valid piece") {
                    Arrival::Whole { frame, .. } => frame.payload,
                    _ => continue,
                }
            } else {
                frame.payload
            };
            let allowance = payload[4..8].try_into().unwrap();
            return (leading_run_id(&payload), u32::from_be_bytes(allowance));
        };
        // Written inline.
        result(9, 7, 100);
        assert_eq!(next(), (Some(9), 7));
        send(&sink, Kind::BridgeCall, 1, 60 * MIB).unwrap();
        wait_until(&sink, "run 1's call begins", |s| s.begun.len() == 1);
        // One waits behind its run's own call, one for room.
        result(1, 16, 100);
        result(2, 15, 6 * MIB);
        result(3, 4, 100);
        assert_eq!(next(), (Some(3), 4));
        assert_eq!(next().0, Some(1), "the call");
        assert_eq!(next(), (Some(1), 0));
        assert_eq!(next(), (Some(2), 0));
        result(4, 5, 100);
        assert_eq!(next(), (Some(4), 5));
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
        joined(third).unwrap();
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
        let (mut host, sink) = narrow_pair();
        send(&sink, Kind::Result, 1, 56 * MIB).unwrap();
        wait_until(&sink, "run 1 begins", |s| s.begun.len() == 1);
        send(&sink, Kind::Result, 2, 12 * MIB).unwrap();
        // One later value that would fit is always there, small ones too.
        let mut next = 3;
        send(&sink, Kind::Result, next, MIB).unwrap();
        for _ in 0..3 {
            send(&sink, Kind::StreamPull, 1000, 12).unwrap();
        }
        let (mut begun, mut small, mut frames) = (Vec::new(), 0, 0);
        while !begun.contains(&2) {
            frames += 1;
            assert!(frames < 20_000, "run 2 never begins, only {begun:?}");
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
            // room for 50 small messages.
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
            for run_id in 3..3 + small {
                send(&sink, Kind::Result, run_id, 60_000)
                    .unwrap_or_else(|e| panic!("{first} {second}, run {run_id}: {e}"));
            }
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
    fn a_frame_is_large_only_past_what_never_goes_in_pieces() {
        let frame = |message_type, len| OutFrame::Frame {
            message_type,
            head: vec![0; 4],
            tail: vec![0; len - 4],
        };
        const LONGEST: usize = PIECE_MAX_FRAME as usize - 1;
        assert!(!frame(Kind::PrecompileResult, LONGEST).counts_as_large());
        assert!(frame(Kind::PrecompileResult, LONGEST + 1).counts_as_large());
        assert!(!frame(Kind::StreamChunk, LONGEST + 1).counts_as_large());
        // What is left of a frame: its length field may be among it.
        let rest = 4 + STREAM_CHUNK_MAX_FRAME as usize;
        assert!(!OutFrame::Remainder(vec![0; rest]).counts_as_large());
        assert!(OutFrame::Remainder(vec![0; rest + 1]).counts_as_large());
    }

    #[test]
    fn a_frame_being_written_is_not_written_yet() {
        let (_host, sink) = pair();
        sink.inner.state.lock().unwrap().writing_seq = Some(5);
        assert!(sink.written(4));
        assert!(!sink.written(5));
        assert!(!sink.written(6));
        sink.inner.state.lock().unwrap().writing_seq = None;
        assert!(sink.written(6));
    }

    #[test]
    fn a_frame_held_back_is_not_written_yet() {
        let (_host, sink) = pair();
        let frame = OutFrame::Frame {
            message_type: Kind::Result,
            head: Vec::new(),
            tail: Vec::new(),
        };
        let held = VecDeque::from([Queued { seq: 5, frame }]);
        sink.inner.state.lock().unwrap().held.insert(1, held);
        assert!(sink.written(4));
        assert!(!sink.written(5));
        assert!(!sink.written(6));
        sink.inner.state.lock().unwrap().held.clear();
        assert!(sink.written(6));
    }

    #[test]
    fn a_message_is_queued_while_another_frame_is_being_written() {
        let (_host, sink) = pair();
        sink.inner.state.lock().unwrap().writing = true;
        send(&sink, Kind::Result, 1, 8).unwrap();
        {
            let mut state = sink.inner.state.lock().unwrap();
            assert_eq!(state.queue.len(), 1);
            state.writing = false;
        }
        sink.inner.not_empty.notify_one();
        assert_idle(&sink);
    }

    #[test]
    fn large_messages_leave_the_reserve_to_small_ones() {
        assert_eq!(SMALL_RESERVE, MIB);
        let (host, sink) = pair();
        let half = (OUTBOX_MAX_HELD - SMALL_RESERVE) / 2 - 1;
        send(&sink, Kind::Result, 1, half).unwrap();
        wait_until(&sink, "run 1 begins", |s| s.begun.len() == 1);
        let second = sending(&sink, Kind::Result, 2, half + 1);
        wait_until(&sink, "run 2 waits", |s| s.large_line.len() == 1);
        assert!(!second.is_finished());
        send(&sink, Kind::StreamPull, 3, 60_000).unwrap();
        assert_within_bound(&sink);
        hang_up(host, second);
    }

    #[test]
    fn small_messages_alone_stop_at_their_budget() {
        // Not `OUTBOX_CAP_BYTES`: a changed budget must fail here.
        const LEFT: usize = 16 * MIB - 279 * 60_000;
        let (mut host, sink) = pair();
        let writer = sink.watch().hold();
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
    fn a_message_that_finds_no_room_in_time_ends_the_connection() {
        let (_host, sink) = pair();
        let _writer = sink.watch().hold();
        for run_id in 1..=279 {
            send(&sink, Kind::StreamPull, run_id, 60_000).unwrap();
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let producer = sink.clone();
        // On its own thread: one that waited on would never end.
        let sending =
            std::thread::spawn(move || tx.send(send(&producer, Kind::StreamPull, 280, 60_000)));
        let error = rx.recv_timeout(2 * SOON).expect("it gives up").unwrap_err();
        joined(sending).unwrap();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
        assert!(sink.inner.state.lock().unwrap().dead.is_some());
    }

    #[test]
    fn two_values_near_64_mib_reach_a_host_that_reads_slowly() {
        let (mut host, sink) = narrow_pair();
        let most = DEFAULT_MAX_FRAME_LENGTH as usize - 1;
        send(&sink, Kind::Result, 1, most).unwrap();
        wait_until(&sink, "run 1 begins", |s| s.begun.len() == 1);
        let second = sending(&sink, Kind::Result, 2, most);
        wait_until(&sink, "run 2 waits", |s| s.large_line.len() == 1);
        // One piece takes longer than the stall bound, each KiB of it does not.
        let start = std::time::Instant::now();
        let pause = OUTBOX_STALL_TIMEOUT / 48;
        assert_eq!(host.read_slowly(pause), Read::Piece(1));
        assert!(start.elapsed() > OUTBOX_STALL_TIMEOUT);
        assert!(!second.is_finished());
        for run_id in [1, 2] {
            while host.read() != Read::Message(Kind::Result, run_id, true) {
                assert_within_bound(&sink);
            }
        }
        joined(second).unwrap();
        assert_idle(&sink);
    }

    #[test]
    fn only_bytes_out_keep_a_waiting_message_waiting() {
        let (_host, sink) = pair();
        let _writer = sink.watch().hold();
        for run_id in 1..=279 {
            send(&sink, Kind::StreamPull, run_id, 60_000).unwrap();
        }
        let waiting = sending(&sink, Kind::StreamPull, 280, 60_000);
        let step = OUTBOX_STALL_TIMEOUT / 20;
        for _ in 0..25 {
            std::thread::sleep(step);
            sink.inner.bytes_out.fetch_add(1, Ordering::Relaxed);
            sink.inner.not_full.notify_all();
        }
        assert!(!waiting.is_finished());
        // Woken all the time, but nothing goes out any more.
        for _ in 0..100 {
            if waiting.is_finished() {
                break;
            }
            std::thread::sleep(step);
            sink.inner.not_full.notify_all();
        }
        assert!(waiting.is_finished(), "it waits on without a byte out");
        let e = joined(waiting).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");
    }

    #[test]
    fn a_large_message_waits_behind_a_large_whole_frame() {
        let (host, sink) = pair();
        send(&sink, Kind::Result, 1, 2 * MIB).unwrap();
        wait_until(&sink, "run 1 begins", |s| s.begun.len() == 1);
        // The writer may have taken one of them already.
        for run_id in [1000, 1001] {
            send(&sink, Kind::ListPrefixesResult, run_id, 6 * MIB).unwrap();
        }
        let waiting = sending(&sink, Kind::Result, 2, 12 * MIB);
        wait_until(&sink, "run 2 waits", |s| s.large_line.len() == 1);
        assert!(!waiting.is_finished());
        hang_up(host, waiting);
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
            joined(third).unwrap();
            assert_idle(&sink);
        }
    }

    #[test]
    fn a_large_whole_frame_waits_for_its_turn_on_a_free_socket() {
        let (mut host, sink) = pair();
        // The ticket of a producer that came first and has not woken yet.
        sink.inner.state.lock().unwrap().large_line.push_back(0);
        let later = sending(&sink, Kind::ListPrefixesResult, 1, 2 * MIB);
        wait_until(&sink, "it waits", |s| s.large_line.len() == 2);
        sink.inner.state.lock().unwrap().large_line.pop_front();
        sink.inner.not_full.notify_all();
        assert!(matches!(host.read(), Read::Message(..)));
        joined(later).unwrap();
        assert_idle(&sink);
    }

    #[test]
    fn a_large_whole_frame_counts_while_it_is_written_inline() {
        let (mut host, sink) = pair();
        // The inline write lasts until the host reads.
        sink.inner.stream.set_write_timeout(None).unwrap();
        sink.watch().never_stalls();
        let first = sending(&sink, Kind::ListPrefixesResult, 1000, 60 * MIB);
        wait_until(&sink, "the inline write runs", |s| s.inline);
        // They get in before anything is read.
        let sender = sink.clone();
        joined(std::thread::spawn(move || {
            for _ in 0..180 {
                send(&sender, Kind::StreamPull, 1001, 60_000).unwrap();
            }
        }));
        let second = sending(&sink, Kind::ListPrefixesResult, 1002, 60 * MIB);
        wait_until(&sink, "it waits", |s| s.large_line.len() == 1);
        assert!(sink.inner.state.lock().unwrap().inline);
        let mut done = 0;
        while done < 182 {
            assert_within_bound(&sink);
            assert!(matches!(host.read(), Read::Message(..)));
            done += 1;
        }
        joined(first).unwrap();
        joined(second).unwrap();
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
        drop(state);
        hang_up(host, third);
    }

    #[test]
    fn first_pieces_keep_the_order_the_values_came_in() {
        let (_host, sink) = pair();
        // The test takes the writer's part.
        let writer = sink.watch().hold();
        let state = || sink.inner.state.lock().unwrap();
        send(&sink, Kind::BridgeCall, 1, 60 * MIB).unwrap();
        let first = state().next().unwrap();
        // No room beside the first; then one held behind it that would fit.
        send(&sink, Kind::Result, 2, 6 * MIB).unwrap();
        send(&sink, Kind::BridgeCall, 1, 2 * MIB).unwrap();
        assert!(state().next().is_none());
        let len = first.frame.len();
        state().piece_out(first, len);
        send(&sink, Kind::Result, 3, MIB).unwrap();
        let mut order = Vec::new();
        loop {
            let mut state = state();
            let Some(next) = state.next() else { break };
            if matches!(next.frame, OutFrame::Large { sent: 0, .. }) {
                order.push(next.frame.run_id().unwrap());
            }
            let len = next.frame.len().min(PIECE_MAX_DATA);
            state.piece_out(next, len);
        }
        assert_eq!(order, [2, 1, 3]);
        assert_eq!(state().unsent, 0);
        drop(writer);
        assert_idle(&sink);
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
        // The values count with their type byte.
        let room = OUTBOX_MAX_HELD - (126 * MIB + 2);
        let admits = |len| sink.inner.state.lock().unwrap().admits(len, false, None);
        let mut run_id = 10;
        for _ in 0..room / 60_000 {
            assert!(admits(60_000), "run {run_id}");
            send(&sink, Kind::StreamPull, run_id, 60_000).unwrap();
            run_id += 1;
        }
        assert!(admits(room % 60_000) && !admits(room % 60_000 + 1));
        assert_within_bound(&sink);
        let last = sending(&sink, Kind::StreamPull, run_id, 60_000);
        let mut done = 0;
        while done < run_id - 10 + 4 {
            if let Read::Message(..) = host.read() {
                done += 1;
            }
        }
        joined(last).unwrap();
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
        joined(second).unwrap();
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
        // More small messages than the socket holds wait at the start, and one
        // follows for each that was read while run 3 is in line.
        const SMALL: usize = 60;
        for _ in 0..SMALL {
            send(&sink, Kind::StreamPull, 1000, 60_000).unwrap();
        }
        let (more, wanted) = std::sync::mpsc::channel();
        let sender = sink.clone();
        let small = std::thread::spawn(move || {
            let value = payload(1000, 60_000);
            for () in wanted {
                sender
                    .send_frame(Kind::StreamPull, value.clone(), Vec::new())
                    .unwrap();
            }
        });
        let (mut begun, mut done, mut read, mut beside) = (Vec::new(), 0, 0, 0);
        while done < 6 {
            read += 1;
            let in_line = !producers[0].is_finished();
            assert!(read < 3000 || !in_line, "run 3 never gets in: {begun:?}");
            match host.read() {
                Read::Piece(run_id) if !begun.contains(&run_id) => begun.push(run_id),
                Read::Message(Kind::StreamPull, ..) if in_line => {
                    beside += 1;
                    more.send(()).unwrap();
                }
                Read::Message(Kind::Result, ..) => done += 1,
                _ => {}
            }
            assert_within_bound(&sink);
        }
        drop(more);
        assert_eq!(begun, [1, 2, 3, 4, 5, 6]);
        assert!(beside >= SMALL, "{beside} small ones while run 3 waited");
        joined(small);
        for producer in producers {
            joined(producer).unwrap();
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
            joined(producer).unwrap_err();
        }
        send(&sink, Kind::Result, 5, 10 * MIB).unwrap_err();
        assert!(sink.inner.state.lock().unwrap().large_line.is_empty());
    }

    #[test]
    fn a_peer_that_stops_reading_a_value_ends_the_connection() {
        let (_host, sink) = pair();
        send(&sink, Kind::Result, 1, 16 * MIB).unwrap();
        flush_soon(&sink);
        let e = send(&sink, Kind::Result, 2, 100).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe);
        assert!(e.to_string().contains("no progress"), "{e}");
    }
}
