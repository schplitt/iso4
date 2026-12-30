//! The engine's two faces toward a frontend: [`HostLink`] carries a run's
//! answer and its bridge traffic, [`Observer`] is the side channel for what
//! is not part of the answer. The engine never sees a socket or a frame.

use std::fmt;

use crate::types::{BridgeErrorPayload, BridgeTarget, RunCompletion, TerminateMode};
use crate::v8::GraceReport;

/// Who a message belongs to. Only runs are addressable today.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Addr {
    /// A run, by the wire id the frontend gave it (0 = no wire identity).
    Run(u32),
}

/// Engine → host. Each variant maps to one frame today; the frontend
/// encodes it and knows who answers.
#[derive(Debug)]
pub enum Outbound {
    /// The run's code is about to run; at most once per run. The link returns
    /// `Ok` only once the message has left the process, so a crash after it
    /// cannot lose it, and [`LinkError::Queued`] when it has to wait behind
    /// others: the run's code then waits for [`Inbound::StartedOut`]. On any
    /// other `Err` none of it ever runs.
    Started,
    /// A bridge stub was called: the frontend writes its own header plus
    /// `args` in one vectored write, so the serializer's buffer is never
    /// copied.
    BridgeCall {
        call_id: u32,
        target: BridgeTarget,
        args: Vec<u8>,
    },
    /// Credit for an inbound streamed body the sandbox consumed from.
    StreamPull { stream_id: u32, credit: u32 },
    /// The sandbox dropped an inbound streamed body.
    StreamCancel { stream_id: u32, reason: String },
    /// One chunk of an outbound (sandbox → host) streamed body.
    StreamChunk { stream_id: u32, data: Vec<u8> },
    /// End of an outbound streamed body: clean, or the guest source failed.
    StreamEnd {
        stream_id: u32,
        error: Option<String>,
    },
    /// The run's result (final, or early when background work follows).
    Result { completion: RunCompletion },
    /// The grace phase's report after an early `Result`.
    RunComplete { report: GraceReport },
}

/// Host → engine, already decoded; the frontend routed it to the run.
#[derive(Debug)]
pub enum Inbound {
    /// From the link itself: the run's queued [`Outbound::Started`] has left
    /// the process.
    StartedOut,
    /// The host's answer to a `BridgeCall`: the value blob (`None` = the
    /// handler returned nothing) or the handler's error.
    BridgeResponse {
        call_id: u32,
        result: Result<Option<Vec<u8>>, BridgeErrorPayload>,
    },
    StreamChunk {
        stream_id: u32,
        data: Vec<u8>,
    },
    StreamEnd {
        stream_id: u32,
        error: Option<String>,
    },
    StreamPull {
        stream_id: u32,
        credit: u32,
    },
    StreamCancel {
        stream_id: u32,
        reason: String,
    },
    Terminate {
        mode: TerminateMode,
    },
    /// The run's connection is gone. The detail lands in the run's failure.
    ConnectionLost {
        detail: Option<String>,
    },
}

impl fmt::Display for Inbound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Inbound::StartedOut => "StartedOut",
            Inbound::BridgeResponse { .. } => "BridgeResponse",
            Inbound::StreamChunk { .. } => "StreamChunk",
            Inbound::StreamEnd { .. } => "StreamEnd",
            Inbound::StreamPull { .. } => "StreamPull",
            Inbound::StreamCancel { .. } => "StreamCancel",
            Inbound::Terminate { .. } => "Terminate",
            Inbound::ConnectionLost { .. } => "ConnectionLost",
        })
    }
}

/// Why a send did not reach the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkError {
    /// The message exceeds what the transport can carry; the sender may
    /// substitute a smaller one.
    TooLarge(String),
    /// The host is gone or stopped draining.
    Closed(String),
    /// Only for [`Outbound::Started`]: it waits behind other messages, and
    /// [`Inbound::StartedOut`] follows to the run once it is out.
    Queued,
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinkError::TooLarge(detail) | LinkError::Closed(detail) => f.write_str(detail),
            LinkError::Queued => f.write_str("queued behind other messages"),
        }
    }
}

/// Implemented by each frontend. Called from the isolate thread and from
/// the frontend's own threads; must not block beyond the frontend's own
/// outbox discipline.
pub trait HostLink: Send + Sync {
    fn send(&self, to: Addr, msg: Outbound) -> Result<(), LinkError>;

    /// The run at `to` ends without running code: take its queued
    /// [`Outbound::Started`] back if none of it is out. Called before its
    /// final message.
    fn withdraw_started(&self, _to: Addr) {}

    /// A started run at `to` is over: called once, before its final message.
    /// A frontend drops its routing state for the run here.
    fn finished(&self, _to: Addr) {}

    /// The run's completion went to `send`: called once, after `finished`.
    /// Only a late `StreamCancel` or `StreamEnd` can follow.
    fn answered(&self, _to: Addr) {}
}

/// Which console stream a line went to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleStream {
    Stdout,
    Stderr,
}

/// Side channel, not part of the answer: console lines as they happen.
/// Called on the isolate thread, so an impl must not block. Every method
/// is a no-op by default.
pub trait Observer: Send + Sync {
    /// A console line the run just wrote, before the run's own caps apply;
    /// the result still carries the capped buffer.
    fn console(&self, _to: Addr, _stream: ConsoleStream, _line: &str) {}

    /// The program read its clock for the run's times.
    #[cfg(test)]
    fn clock_read(&self, _: ClockRead) {}
}

/// Readings of the program's clock that make up a run's times.
#[cfg(test)]
#[derive(Clone, Copy)]
pub enum ClockRead {
    /// The run's start.
    Start(std::time::Instant),
    /// The begin of a turn: the wait before it is counted by now.
    Enter(std::time::Instant),
    /// The end of a turn, also of one that ended a one-off run.
    Leave(std::time::Instant),
    /// When a timer the run just set is due.
    Timer(std::time::Instant),
    /// What the wait before a turn adds to the wall time.
    Waited(std::time::Duration),
    /// What the turn that ends adds to the wall time.
    Billed(std::time::Duration),
    /// What the open turn, or the time since the last one, adds to the wall time
    /// that is reported, and a moment right after that was read.
    Wall(std::time::Instant, std::time::Duration),
}

/// The observer that watches nothing.
pub struct NoopObserver;

impl Observer for NoopObserver {}

/// A link that queues every message but `Started` for tests and benches to read.
#[cfg(any(test, feature = "test-support"))]
pub(crate) struct ChannelLink(pub(crate) crossbeam_channel::Sender<(Addr, Outbound)>);

#[cfg(any(test, feature = "test-support"))]
impl HostLink for ChannelLink {
    fn send(&self, to: Addr, msg: Outbound) -> Result<(), LinkError> {
        if matches!(msg, Outbound::Started) {
            return Ok(());
        }
        self.0
            .send((to, msg))
            .map_err(|_| LinkError::Closed("test host gone".to_string()))
    }
}

/// A `ChannelLink` and the receiving end.
#[cfg(any(test, feature = "test-support"))]
pub fn channel_link() -> (
    std::sync::Arc<dyn HostLink>,
    crossbeam_channel::Receiver<(Addr, Outbound)>,
) {
    let (tx, rx) = crossbeam_channel::unbounded();
    (std::sync::Arc::new(ChannelLink(tx)), rx)
}
