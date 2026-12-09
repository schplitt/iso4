//! The delay host: a `HostLink` that answers every host call after a fixed
//! latency from one timer thread, and hands each run's result to its worker.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use iso4_core::{Addr, HostLink, Inbound, LinkError, Outbound, RunHandle};
use iso4_types::RunCompletion;

/// V8 serialization (format 15, as the engine writes): the number 1, and `[]`.
pub const BLOB_ONE: &[u8] = &[0xFF, 0x0F, 0x49, 0x02];
pub const BLOB_EMPTY_ARRAY: &[u8] = &[0xFF, 0x0F, 0x41, 0x00, 0x24, 0x00, 0x00];

/// What a worker learns from one run's `Result`.
pub struct Outcome {
    pub error: Option<String>,
    pub cpu_ms: f64,
    pub wall_ms: f64,
    pub duration_ms: f64,
}

/// A finished run's outcome, plus its route for the worker to drop.
pub type Done = (Outcome, Arc<Route>);

/// One started run: its handle (stored by `register`, before any host call)
/// and where its result goes.
pub struct Route {
    pub handle: Mutex<Option<RunHandle>>,
    done: Sender<Done>,
}

/// A pending reply: due, tie-break sequence, run id, call id.
type Entry = Reverse<(Instant, u64, u32, u32)>;

/// Due-ordered host replies; one thread delivers them.
#[derive(Default)]
pub struct Timer {
    heap: Mutex<BinaryHeap<Entry>>,
    wake: Condvar,
}

impl Timer {
    fn push(&self, due: Instant, seq: u64, run_id: u32, call_id: u32) {
        self.heap
            .lock()
            .unwrap()
            .push(Reverse((due, seq, run_id, call_id)));
        self.wake.notify_one();
    }

    /// Blocks until the earliest entry is due and returns `(run_id, call_id)`.
    fn pop_due(&self) -> (u32, u32) {
        let mut heap = self.heap.lock().unwrap();
        loop {
            match heap.peek() {
                None => heap = self.wake.wait(heap).unwrap(),
                Some(Reverse((due, ..))) => {
                    let now = Instant::now();
                    if *due <= now {
                        let Reverse((_, _, run_id, call_id)) = heap.pop().unwrap();
                        return (run_id, call_id);
                    }
                    let wait = *due - now;
                    heap = self.wake.wait_timeout(heap, wait).unwrap().0;
                }
            }
        }
    }
}

pub struct DelayLink {
    latency: Duration,
    routes: Mutex<HashMap<u32, Arc<Route>>>,
    timer: Timer,
    seq: std::sync::atomic::AtomicU64,
    /// The timer thread's kernel id, set when it starts (Linux).
    pub timer_tid: std::sync::atomic::AtomicI32,
}

impl DelayLink {
    /// The link plus its timer thread.
    pub fn start(latency: Duration) -> Arc<DelayLink> {
        let link = Arc::new(DelayLink {
            latency,
            routes: Mutex::new(HashMap::new()),
            timer: Timer::default(),
            seq: Default::default(),
            timer_tid: Default::default(),
        });
        let timer_link = Arc::clone(&link);
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("bench-timer".to_string())
            .spawn(move || {
                tid_tx.send(crate::sys::tid()).ok();
                timer_link.deliver_loop()
            })
            .expect("spawn timer thread");
        // Wait for the tid: the window may open before any host call.
        let tid = tid_rx.recv().expect("timer thread tid");
        link.timer_tid
            .store(tid, std::sync::atomic::Ordering::Relaxed);
        link
    }

    /// A route for `run_id`; its result goes to `done`.
    pub fn open(&self, run_id: u32, done: Sender<Done>) -> Arc<Route> {
        let route = Arc::new(Route {
            handle: Mutex::new(None),
            done,
        });
        self.routes
            .lock()
            .unwrap()
            .insert(run_id, Arc::clone(&route));
        route
    }

    /// Forget a refused run.
    pub fn close(&self, run_id: u32) {
        self.routes.lock().unwrap().remove(&run_id);
    }

    fn deliver_loop(&self) {
        let reply = BLOB_ONE.to_vec();
        loop {
            let (run_id, call_id) = self.timer.pop_due();
            let route = self.routes.lock().unwrap().get(&run_id).cloned();
            let Some(route) = route else { continue };
            let handle = route.handle.lock().unwrap();
            if let Some(handle) = handle.as_ref() {
                handle.deliver(Inbound::BridgeResponse {
                    call_id,
                    result: Ok(Some(reply.clone())),
                });
            }
        }
    }
}

impl HostLink for DelayLink {
    fn send(&self, to: Addr, msg: Outbound) -> Result<(), LinkError> {
        let Addr::Run(run_id) = to;
        match msg {
            Outbound::BridgeCall { call_id, .. } => {
                let seq = self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.timer
                    .push(Instant::now() + self.latency, seq, run_id, call_id);
            }
            Outbound::Result { completion } => {
                let outcome = match completion {
                    RunCompletion::Success(s) => Outcome {
                        error: None,
                        cpu_ms: s.cpu_time_ms,
                        wall_ms: s.wall_time_ms,
                        duration_ms: s.duration_ms,
                    },
                    RunCompletion::Failure(f) => Outcome {
                        error: Some(f.error.code),
                        cpu_ms: f.cpu_time_ms,
                        wall_ms: f.wall_time_ms,
                        duration_ms: f.duration_ms,
                    },
                };
                let route = self.routes.lock().unwrap().remove(&run_id);
                if let Some(route) = route {
                    // The worker drops the route, and with it the run handle.
                    let done = route.done.clone();
                    done.send((outcome, route)).ok();
                }
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_pops_in_due_order() {
        let timer = Timer::default();
        let now = Instant::now();
        timer.push(now + Duration::from_millis(30), 0, 3, 0);
        timer.push(now, 1, 1, 0);
        timer.push(now + Duration::from_millis(10), 2, 2, 0);
        assert_eq!(timer.pop_due().0, 1);
        assert_eq!(timer.pop_due().0, 2);
        assert_eq!(timer.pop_due().0, 3);
        assert!(now.elapsed() >= Duration::from_millis(30));
    }
}
