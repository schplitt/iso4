//! One connection's outbound frame queue and its writer thread.

use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};

use iso4_wire::frame::{RustToTsMessageType, DEFAULT_MAX_FRAME_LENGTH};

/// Byte budget of one connection's outbound queue. A single frame larger
/// than the budget is still admitted when the queue is empty, so a
/// legitimately large Result can never deadlock its own connection.
pub const OUTBOX_CAP_BYTES: usize = 16 * 1024 * 1024;

/// How long the outbox tolerates zero write progress — a producer waiting
/// for queue space, or the writer thread retrying a jammed socket — before
/// the connection is declared dead. The host drains its socket continuously
/// in normal operation; sitting at this bound means it stopped. Tests use a
/// shorter bound, still well above the pause of a host that reads slowly.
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
            OutFrame::Remainder(bytes) => bytes.len(),
            OutFrame::Started { .. } => 4,
        }
    }
}

#[cfg_attr(test, derive(Default))]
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
    /// AFTER the demux tore down still gets its final frame out.
    producers: usize,
    /// The socket token: exactly one party writes at a time — the writer
    /// thread, or a producer on the inline fast path. Guards byte-level
    /// framing integrity; queue order still decides frame order (inline is
    /// only taken when the queue is empty, so nothing is bypassed).
    writing: bool,
    /// The socket token is held on the inline fast path.
    inline: bool,
    /// Frames taken for writing so far, and those fully written. Frames go
    /// out in the order they were taken.
    accepted: u64,
    written: u64,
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
    /// written when that began, and the time.
    fn idle_too_long(
        &self,
        idle: &mut Option<(u64, std::time::Instant)>,
        drained: bool,
        now: std::time::Instant,
    ) -> bool {
        if !drained || self.written != self.accepted {
            *idle = None;
            return false;
        }
        match *idle {
            Some((written, since)) if written == self.written => {
                now.duration_since(since) >= OUTBOX_STALL_TIMEOUT
            }
            _ => {
                *idle = Some((self.written, now));
                false
            }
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
        self.not_full.notify_all();
        self.not_empty.notify_all();
    }

    /// Give back the socket token after an inline write. What was queued
    /// meanwhile is the writer thread's to drain.
    fn end_inline(&self, state: &mut OutboxState) {
        state.writing = false;
        state.inline = false;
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
                inline: false,
                accepted: 0,
                written: 0,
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
        if state.written >= accepted {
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
        state.dead.is_some() || state.written >= accepted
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
        if !state.queue.is_empty() || state.writing {
            let on_out = on_out();
            let frame = OutFrame::Started {
                run_id,
                sent: 0,
                on_out,
            };
            state.bytes += frame.len();
            state.queue.push_back(frame);
            self.inner.not_empty.notify_one();
            return Ok(false);
        }
        state.writing = true;
        state.inline = true;
        drop(state);
        let bytes = started_bytes(run_id);
        let mut progress = FrameProgress::new(&bytes, &[], &[]);
        // Never waits for the host: the caller is a core thread.
        let outcome = progress.write_some(&mut NoWait(&self.inner.stream), None);
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        self.inner.end_inline(&mut state);
        match outcome {
            Ok(true) => {
                state.written += 1;
                Ok(true)
            }
            Ok(false) => {
                let frame = OutFrame::Started {
                    run_id,
                    sent: progress.written,
                    on_out: on_out(),
                };
                state.bytes += frame.len();
                state.queue.push_front(frame);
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
        for frame in &mut state.queue {
            if matches!(frame, OutFrame::Started { run_id: id, sent: 0, .. } if *id == run_id) {
                state.bytes -= frame.len();
                // Keeps its place in the count of written frames.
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
            // dominates short calls).
            if state.queue.is_empty() && !state.writing {
                state.writing = true;
                state.inline = true;
                state.accepted += 1;
                let accepted = state.accepted;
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
                self.inner.end_inline(&mut state);
                match outcome {
                    Ok(true) => {
                        state.written += 1;
                        return Ok(accepted);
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
                        return Ok(accepted);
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
                state.accepted += 1;
                self.inner.not_empty.notify_one();
                return Ok(state.accepted);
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
                        if let OutFrame::Started { run_id, .. } = &frame {
                            state.writing_started = Some(*run_id);
                        }
                        inner.not_full.notify_all();
                        break frame;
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
        match result {
            Ok(()) => {
                state.written += 1;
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
            let queued = state.queue.iter().filter_map(|frame| match frame {
                OutFrame::Started { run_id, .. } => Some(*run_id),
                _ => None,
            });
            state.writing_started.into_iter().chain(queued).collect()
        }

        /// From now on no stall ends the connection.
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
                if !state.writing && state.queue.is_empty() {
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
        /// Frames accepted and frames written so far.
        pub(crate) fn counts(&self) -> (u64, u64) {
            let state = self.0.state.lock().unwrap();
            (state.accepted, state.written)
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
            }) = state.queue.pop_front()
            else {
                panic!("no whole frame is queued");
            };
            state.bytes -= head.len() + tail.len();
            let payload = [head, tail].concat();
            iso4_wire::frame::write_rust_to_ts_frame(&mut &self.0.stream, message_type, &payload)
                .unwrap();
            state.written += 1;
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
    use iso4_wire::frame::read_rust_to_ts_frame;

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
                written,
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
        std::thread::spawn(move || {
            for _ in 0..2 {
                flusher.flush();
                let written = flusher.inner.state.lock().unwrap().written;
                let _ = flushed_tx.send(written);
            }
        });
        writer.until_awaited(1);
        log(2);
        assert_eq!(writer.counts(), (2, 0));
        assert!(!sink.written(1), "the first is not out");

        writer.write_one();
        assert_eq!(read_rust_to_ts_frame(&mut host).unwrap().payload, [1]);
        let written = flushed.recv_timeout(SOON).expect("the first flush ends");
        assert_eq!(written, 1, "ended once the first was out");
        assert_eq!(writer.counts(), (2, 1), "the second still waits");
        assert!(!sink.written(2));

        writer.until_awaited(2);
        drop(writer);
        assert_eq!(read_rust_to_ts_frame(&mut host).unwrap().payload, [2]);
        let written = flushed.recv_timeout(SOON).expect("the second flush ends");
        assert_eq!(written, 2);
        let state = sink.inner.state.lock().unwrap();
        assert_eq!((state.written, &state.dead), (2, &None));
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
        state.bytes += frame.len();
        state.queue.push_back(frame);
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
        let queued_bytes = || sink.inner.state.lock().unwrap().bytes;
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
        sink.flush();
        assert!(out.recv_timeout(SOON).is_err(), "told of a withdrawn one");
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
            !state.writing && state.written == state.accepted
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
        let (outcome_tx, outcome) = std::sync::mpsc::channel();
        let waiting = sink.clone();
        std::thread::spawn(move || {
            let sent = waiting.send_and_wait(RustToTsMessageType::Log, vec![1], Vec::new());
            let _ = outcome_tx.send(sent);
        });
        // Accepted before the connection is lost.
        writer.until_awaited(1);
        drop(host);
        drop(writer);
        let sent = outcome.recv_timeout(SOON).expect("the wait ends");
        assert_eq!(sent.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        let state = sink.inner.state.lock().unwrap();
        assert_eq!((state.accepted, state.written), (1, 0));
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
