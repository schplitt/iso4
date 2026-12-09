//! iso4-bench: a Node-free benchmark runtime. Links iso4-core, plays the
//! host with a delay link, drives a closed loop, prints one crowd-schema
//! JSON line per cell. See README.md.

mod json;
mod link;
mod sys;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use iso4_core::{Caller, Engine, EngineOptions, HostLink, NoopObserver, RunHandle};
use iso4_types::{
    resolve_heap_lines, BandPolicy, CallSpec, HeapLimits, HostGlobalDef, PrefixRunRequest,
    RunLimits, RunRequest, DEFAULT_MAX_BRIDGE_CALLS, DEFAULT_MEMORY_MB,
};

use json::Json;
use link::{DelayLink, Done, Outcome, BLOB_EMPTY_ARRAY};

const USAGE: &str =
    "usage: iso4-bench --wl <fixed|small|fetch|slow|mix|pfixed|pfetch|pmix|both|bothfetch|ping> \
[--c N] [--seconds S] [--warm N] [--wait-ms MS] [--iters N] [--maxc N] [--calls N] \
[--tier-bucket N] [--host-calls K] [--cell ID] [--bin NAME] [--rep N] [--tag T]";
const PREFIX_ID: &str = "crowd";
const HASH: [u8; 16] = [7; 16];

struct Args {
    wl: String,
    c: usize,
    seconds: f64,
    warm: u64,
    wait_ms: Option<u64>,
    iters: u64,
    maxc: Option<u32>,
    calls: Option<u64>,
    tier_bucket: Option<usize>,
    host_calls: u32,
    cell: Option<String>,
    bin: Option<String>,
    rep: u32,
    tag: Option<String>,
}

fn parse_args() -> Args {
    let mut a = Args {
        wl: String::new(),
        c: 1,
        seconds: 10.0,
        warm: 30,
        wait_ms: None,
        iters: 750_000,
        maxc: None,
        calls: None,
        tier_bucket: None,
        host_calls: 1,
        cell: None,
        bin: None,
        rep: 1,
        tag: None,
    };
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let fail = |msg: &str| -> ! {
        iso4_core::log!("{msg}\n{USAGE}");
        std::process::exit(2)
    };
    let mut it = argv.iter();
    while let Some(flag) = it.next() {
        let v = it
            .next()
            .unwrap_or_else(|| fail(&format!("{flag}: missing value")));
        let num = |v: &str| -> f64 {
            v.parse()
                .unwrap_or_else(|_| fail(&format!("{flag}: not a number: {v}")))
        };
        match flag.as_str() {
            "--wl" => a.wl = v.clone(),
            "--c" => a.c = num(v) as usize,
            "--seconds" => a.seconds = num(v),
            "--warm" => a.warm = num(v) as u64,
            "--wait-ms" => a.wait_ms = Some(num(v) as u64),
            "--iters" => a.iters = num(v) as u64,
            "--maxc" => a.maxc = Some(num(v) as u32),
            "--calls" => a.calls = Some(num(v) as u64),
            "--tier-bucket" => a.tier_bucket = Some(num(v) as usize),
            "--host-calls" => a.host_calls = num(v) as u32,
            "--cell" => a.cell = Some(v.clone()),
            "--bin" => a.bin = Some(v.clone()),
            "--rep" => a.rep = num(v) as u32,
            "--tag" => a.tag = Some(v.clone()),
            _ => fail(&format!("unknown flag {flag}")),
        }
    }
    if a.wl.is_empty() || a.c == 0 || a.tier_bucket == Some(0) || a.maxc == Some(0) {
        fail("--wl is required; --c, --maxc and --tier-bucket must be at least 1");
    }
    a
}

/// The crowd harness's workload names, decoded as `crowd.mjs` does.
struct Workload {
    base: String,
    prefix: bool,
    both: bool,
    bridge: bool,
}

impl Workload {
    fn parse(wl: &str) -> Workload {
        let both = wl.starts_with("both");
        let prefix = wl == "ping" || ["pfixed", "pfetch", "pmix"].contains(&wl);
        let base = if both {
            wl.trim_start_matches("both")
        } else if prefix && wl != "ping" {
            &wl[1..]
        } else {
            wl
        };
        let base = if base.is_empty() { "fixed" } else { base }.to_string();
        if !["fixed", "small", "fetch", "slow", "mix", "ping"].contains(&base.as_str()) {
            iso4_core::log!("unknown workload {wl}\n{USAGE}");
            std::process::exit(2);
        }
        let bridge = matches!(base.as_str(), "fetch" | "slow" | "ping");
        Workload {
            base,
            prefix,
            both,
            bridge,
        }
    }
}

/// The JS sources of `internal/data/cpu-pr3-2026-12-09/pod/crowd.mjs`, plus `ping` (cell N3).
struct Sources {
    small: String,
    fixed: String,
    long: String,
    wait: String,
    prefix: String,
}

fn sources(iters: u64, host_calls: u32) -> Sources {
    let lp = |n: &str| format!("let x = 0; for (let i = 0; i < {n}; i++) x = (x * 31 + i) | 0;");
    Sources {
        small: "\n  const items = [1, 2, 3, 4, 5]\n  const total = items.reduce((a, b) => a + b, 0)\n  export default { ok: true, total, label: 'sum-' + total }\n".to_string(),
        fixed: format!("{} export default x", lp(&iters.to_string())),
        long: format!("{} export default x", lp(&(iters * 10).to_string())),
        wait: format!("const r = await hostWait(); {} export default x + r", lp("50000")),
        prefix: format!(
            "\n  const spin = (n) => {{ {} return x }}\n  export function fixed() {{ return spin({iters}) }}\n  export function long() {{ return spin({}) }}\n  export async function fetch() {{ const r = await hostWait(); return spin(50000) + r }}\n  export async function ping() {{ let s = 0; for (let i = 0; i < {host_calls}; i++) s += await hostWait(); return s }}\n",
            lp("n"),
            iters * 10
        ),
    }
}

#[derive(Clone, Copy)]
enum Task<'a> {
    Oneoff(&'a str),
    Prefix(&'static str),
}

/// `crowd.mjs` `pick(i, w)`: what call `i` from worker `w` runs, and its kind letter.
fn pick<'a>(w: &Workload, s: &'a Sources, i: u64, worker: u64) -> (Task<'a>, char) {
    let fetchy = w.base == "fetch" || w.base == "slow";
    if w.both {
        return if worker.is_multiple_of(2) {
            (Task::Prefix(if fetchy { "fetch" } else { "fixed" }), 'p')
        } else {
            (Task::Oneoff(if fetchy { &s.wait } else { &s.fixed }), 'o')
        };
    }
    let one = |t: Task<'a>, p: &'static str| if w.prefix { Task::Prefix(p) } else { t };
    match w.base.as_str() {
        "small" => (Task::Oneoff(&s.small), 's'),
        "mix" if (i + 1).is_multiple_of(10) => (one(Task::Oneoff(&s.long), "long"), 'l'),
        "fixed" | "mix" => (one(Task::Oneoff(&s.fixed), "fixed"), 's'),
        "ping" => (Task::Prefix("ping"), 's'),
        _ => (one(Task::Oneoff(&s.wait), "fetch"), 's'),
    }
}

/// The host's slot pool, FIFO as the Node host's: in flight at most `--maxc`, else the
/// engine's allowance.
struct Gate {
    state: Mutex<GateState>,
    freed: Condvar,
    maxc: Option<u32>,
}

/// `next`: the ticket the next acquirer takes; `serving`: the oldest waiting ticket.
#[derive(Default)]
struct GateState {
    inflight: u32,
    next: u64,
    serving: u64,
}

impl Gate {
    fn new(maxc: Option<u32>) -> Gate {
        Gate {
            state: Mutex::new(GateState::default()),
            freed: Condvar::new(),
            maxc,
        }
    }
    fn limit(&self, engine: &Engine) -> u32 {
        self.maxc.unwrap_or_else(|| match engine.slot_allowance() {
            0 => sys::nproc() as u32,
            n => n,
        })
    }
    fn acquire(&self, limit: impl Fn() -> u32) {
        let mut s = self.state.lock().unwrap();
        let ticket = s.next;
        s.next += 1;
        // The timeout only notices a grown `slot_allowance()`; nothing notifies that.
        while s.serving != ticket || s.inflight >= limit() {
            s = self
                .freed
                .wait_timeout(s, Duration::from_millis(5))
                .unwrap()
                .0;
        }
        s.serving += 1;
        s.inflight += 1;
        self.freed.notify_all();
    }
    fn release(&self) {
        self.state.lock().unwrap().inflight -= 1;
        self.freed.notify_all();
    }
}

struct Host {
    engine: Arc<Engine>,
    link: Arc<DelayLink>,
    caller: Caller,
    gate: Gate,
    limits: RunLimits,
    next_run: AtomicU32,
}

/// One finished call: `[cpu, wall, duration, queue wait, client]` ms, kind, call index.
struct Call {
    ms: [f64; 5],
    kind: char,
    idx: u64,
}

impl Host {
    /// The engine with every option at its default, as the Node host's four argv values leave it.
    fn start(latency: Duration, limits: RunLimits, maxc: Option<u32>) -> Host {
        let engine = match Engine::start(EngineOptions::default()) {
            Ok(engine) => Arc::new(engine),
            Err(e) => {
                iso4_core::log!("[iso4-bench] {e}");
                std::process::exit(1);
            }
        };
        let link = DelayLink::start(latency);
        Host {
            engine,
            link: Arc::clone(&link),
            caller: Caller {
                link: link as Arc<dyn HostLink>,
                observer: Arc::new(NoopObserver),
                call_ids: Arc::new(AtomicU32::new(0)),
                brand_key: String::new(),
            },
            gate: Gate::new(maxc),
            limits,
            next_run: AtomicU32::new(1),
        }
    }

    fn prepare(&self, code: &str) {
        self.engine
            .prepare(
                PREFIX_ID.to_string(),
                code.to_string(),
                None,
                HeapLimits::default(),
                vec![HostGlobalDef::Bridge {
                    name: "hostWait".to_string(),
                    enumerable: true,
                }],
                Vec::new(),
                HASH,
            )
            .unwrap_or_else(|e| panic!("prepare: {e:?}"));
    }

    /// Submit, wait for the result; `(outcome, queue wait ms)`.
    fn exec(
        &self,
        task: Task,
        bridge: bool,
        done: &(mpsc::Sender<Done>, mpsc::Receiver<Done>),
    ) -> (Outcome, f64) {
        let q0 = Instant::now();
        self.gate.acquire(|| self.gate.limit(&self.engine));
        let queue_ms = q0.elapsed().as_secs_f64() * 1000.0;
        let run_id = self.next_run.fetch_add(1, Ordering::Relaxed);
        let route = self.link.open(run_id, done.0.clone());
        let hostwait = || {
            vec![HostGlobalDef::Bridge {
                name: "hostWait".to_string(),
                enumerable: true,
            }]
        };
        let started = {
            // The engine registers before it can emit a host call; lock only for the store.
            let mut register = |h: RunHandle| *route.handle.lock().unwrap() = Some(h);
            match task {
                Task::Oneoff(code) => {
                    let (soft, hard) =
                        resolve_heap_lines(DEFAULT_MEMORY_MB, None, BandPolicy::Strict);
                    let req = RunRequest {
                        run_id,
                        code: code.to_string(),
                        filename: None,
                        heap: HeapLimits {
                            soft_memory_mb: soft,
                            hard_memory_mb: hard,
                        },
                        limits: self.limits.clone(),
                        globals: if bridge { hostwait() } else { Vec::new() },
                        imports: Vec::new(),
                        call: None,
                    };
                    self.engine.run(req, &self.caller, &mut register)
                }
                Task::Prefix(export) => {
                    let req = PrefixRunRequest {
                        run_id,
                        prefix_id: PREFIX_ID.to_string(),
                        hash: HASH,
                        limits: self.limits.clone(),
                        globals: hostwait(),
                        import_rebinds: Vec::new(),
                        call: CallSpec {
                            export_path: export.to_string(),
                            args_blob: BLOB_EMPTY_ARRAY.to_vec(),
                        },
                    };
                    self.engine.prefix_run(req, &self.caller, &mut register)
                }
            }
        };
        drop(route);
        let outcome = match started {
            Ok(()) => done.1.recv().expect("result channel").0,
            Err(refusal) => {
                self.link.close(run_id);
                Outcome {
                    error: Some(refusal.to_payload().code),
                    cpu_ms: 0.0,
                    wall_ms: 0.0,
                    duration_ms: 0.0,
                }
            }
        };
        self.gate.release();
        (outcome, queue_ms)
    }
}

/// `crowd.mjs` `pct`: element `floor(p * n)` of the sorted values.
fn pct(values: &[f64], p: f64) -> Option<f64> {
    let mut v = values.to_vec();
    v.sort_by(|a, b| a.total_cmp(b));
    (!v.is_empty()).then(|| v[((p * v.len() as f64) as usize).min(v.len() - 1)])
}

fn max(values: &[f64]) -> Option<f64> {
    values.iter().copied().reduce(f64::max)
}

#[derive(Default)]
struct Samples {
    threads: Vec<f64>,
    inflight: Vec<f64>,
    rss_mb: Vec<f64>,
    slot: Vec<f64>,
    warm_busy: Vec<f64>,
}

/// Summed or last-seen thread usage, from the bench's own threads.
#[derive(Default)]
struct Tally {
    cpu_us: AtomicU64,
    vcsw: AtomicU64,
    ivcsw: AtomicU64,
}

impl Tally {
    fn add(&self, u: sys::Usage) {
        self.cpu_us
            .fetch_add((u.cpu_ms * 1000.0) as u64, Ordering::Relaxed);
        self.vcsw.fetch_add(u.vcsw as u64, Ordering::Relaxed);
        self.ivcsw.fetch_add(u.ivcsw as u64, Ordering::Relaxed);
    }
    fn set(&self, u: sys::Usage) {
        self.cpu_us
            .store((u.cpu_ms * 1000.0) as u64, Ordering::Relaxed);
        self.vcsw.store(u.vcsw as u64, Ordering::Relaxed);
        self.ivcsw.store(u.ivcsw as u64, Ordering::Relaxed);
    }
    fn get(&self) -> sys::Usage {
        sys::Usage {
            cpu_ms: self.cpu_us.load(Ordering::Relaxed) as f64 / 1000.0,
            vcsw: self.vcsw.load(Ordering::Relaxed) as f64,
            ivcsw: self.ivcsw.load(Ordering::Relaxed) as f64,
        }
    }
}

fn main() {
    let args = parse_args();
    let w = Workload::parse(&args.wl);
    let wait_ms = args
        .wait_ms
        .unwrap_or(if w.base == "slow" { 200 } else { 20 });
    let src = sources(args.iters, args.host_calls);
    let load0 = sys::loadavg1();
    let t_start = Instant::now();

    let mut limits = RunLimits {
        cpu_time_ms: 5000,
        wall_time_ms: 60000,
        ..RunLimits::default()
    };
    if w.base == "ping" {
        limits.max_bridge_calls = args.host_calls.max(DEFAULT_MAX_BRIDGE_CALLS);
    }
    let host = Host::start(Duration::from_millis(wait_ms), limits, args.maxc);
    let engine = Arc::clone(&host.engine);
    if w.prefix || w.both {
        host.prepare(&src.prefix);
    }

    let done = mpsc::channel();
    // As crowd.mjs: `warm` + 1 calls; `--warm 0` runs none, so call 0 is cold and in the window.
    let warm_calls = if args.warm == 0 { 0 } else { args.warm + 1 };
    for i in 0..warm_calls {
        let (outcome, _) = host.exec(pick(&w, &src, i, i).0, w.bridge, &done);
        if i == 0 {
            if let Some(code) = outcome.error {
                iso4_core::log!("[iso4-bench] first warm-up call failed: {code}");
                std::process::exit(1);
            }
        }
    }
    drop(done);

    let inflight = AtomicU32::new(0);
    let stop = AtomicBool::new(false);
    let seq = AtomicU64::new(0);
    let samples = Mutex::new(Samples::default());
    let calls: Mutex<Vec<Call>> = Mutex::new(Vec::new());
    let errs: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let (workers_use, sampler_use) = (Tally::default(), Tally::default());
    let timer_tid = host.link.timer_tid.load(Ordering::Relaxed);
    let (main0, timer0) = (sys::thread_usage(), sys::task_usage(timer_tid));
    let cg0 = sys::cgroup_cpu();
    let u0 = sys::usage();
    let t0 = Instant::now();
    let end = t0 + Duration::from_secs_f64(args.seconds);

    let (elapsed_ms, u1, cg1, main1, timer1) = std::thread::scope(|scope| {
        let sampler = std::thread::Builder::new().name("bench-sampler".to_string());
        let sampler_use = &sampler_use;
        let sampler = sampler.spawn_scoped(scope, || {
            let mut tick = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let mut s = samples.lock().unwrap();
                if let Some(n) = sys::threads() {
                    s.threads.push(n as f64);
                }
                s.inflight.push(f64::from(inflight.load(Ordering::Relaxed)));
                if tick.is_multiple_of(5) {
                    let stats = engine.stats();
                    s.rss_mb.push(stats.rss_bytes as f64 / 1048576.0);
                    s.warm_busy.push(stats.warm_busy as f64);
                    s.slot.push(f64::from(host.gate.limit(&engine)));
                }
                drop(s);
                if let Some(u) = sys::thread_usage() {
                    sampler_use.set(u);
                }
                tick += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            // Once more at exit: a window shorter than one tick still counts the sampler.
            if let Some(u) = sys::thread_usage() {
                sampler_use.set(u);
            }
        });
        sampler.expect("spawn sampler");
        let workers: Vec<_> = (0..args.c as u64)
            .map(|worker| {
                let (host, w, src) = (&host, &w, &src);
                let (inflight, seq, calls, errs) = (&inflight, &seq, &calls, &errs);
                let workers_use = &workers_use;
                let b = std::thread::Builder::new().name("bench-worker".to_string());
                b.spawn_scoped(scope, move || {
                    let done = mpsc::channel();
                    let mut mine = Vec::new();
                    loop {
                        if args.calls.is_none() && Instant::now() >= end {
                            break;
                        }
                        let i = seq.fetch_add(1, Ordering::Relaxed);
                        if args.calls.is_some_and(|n| i >= n) {
                            break;
                        }
                        let (task, kind) = pick(w, src, i, worker);
                        let s = Instant::now();
                        inflight.fetch_add(1, Ordering::Relaxed);
                        let (o, queue_ms) = host.exec(task, w.bridge, &done);
                        inflight.fetch_sub(1, Ordering::Relaxed);
                        let client = s.elapsed().as_secs_f64() * 1000.0;
                        match o.error {
                            None => mine.push(Call {
                                ms: [o.cpu_ms, o.wall_ms, o.duration_ms, queue_ms, client],
                                kind,
                                idx: i,
                            }),
                            Some(code) => errs.lock().unwrap().push(code),
                        }
                    }
                    calls.lock().unwrap().extend(mine);
                    // Born inside the window: the whole life counts.
                    if let Some(u) = sys::thread_usage() {
                        workers_use.add(u);
                    }
                })
                .expect("spawn worker")
            })
            .collect();
        for h in workers {
            h.join().expect("worker");
        }
        // The window ends here, before the sampler's join (up to one 100 ms tick).
        let end = (
            t0.elapsed().as_secs_f64() * 1000.0,
            sys::usage(),
            sys::cgroup_cpu(),
            sys::thread_usage(),
            sys::task_usage(timer_tid),
        );
        stop.store(true, Ordering::Relaxed);
        end
    });

    let whole = u1 - u0;
    let timer_d = timer1.zip(timer0).map(|(a, b)| a - b);
    // Engine only: the process minus workers, sampler, main and timer thread over the window.
    // Read after the scope joined the sampler; clamped at 0 for very short runs.
    let eng = main1.zip(main0).zip(timer_d).map(|((m1, m0), t)| {
        let (wk, sp, mn) = (workers_use.get(), sampler_use.get(), m1 - m0);
        iso4_core::log!(
            "[iso4-bench] bench threads cpu ms: workers {:.1} sampler {:.1} main {:.1} timer {:.1}; whole {:.1}",
            wk.cpu_ms, sp.cpu_ms, mn.cpu_ms, t.cpu_ms, whole.cpu_ms
        );
        let e = whole - wk - sp - mn - t;
        sys::Usage {
            cpu_ms: e.cpu_ms.max(0.0),
            vcsw: e.vcsw.max(0.0),
            ivcsw: e.ivcsw.max(0.0),
        }
    });
    let mut calls = calls.into_inner().unwrap();
    calls.sort_by_key(|c| c.idx);
    let errs = errs.into_inner().unwrap();
    // As the warm-up check, also with `--warm 0`: no success at all fails the cell.
    if let (true, Some(code)) = (calls.is_empty(), errs.first()) {
        iso4_core::log!("[iso4-bench] every call in the window failed: {code}");
        std::process::exit(1);
    }
    let s = samples.into_inner().unwrap();
    let stats = engine.stats();
    let slot_limit = host.gate.limit(&engine);

    let done_n = calls.len();
    let n = (done_n + errs.len()).max(1) as f64;
    let secs = elapsed_ms / 1000.0;
    let sel = |i: usize, kind: Option<char>| -> Vec<f64> {
        calls
            .iter()
            .filter(|c| kind.is_none_or(|k| c.kind == k))
            .map(|c| c.ms[i])
            .collect()
    };
    let mut err_obj = Json::obj();
    let mut codes: Vec<&String> = errs.iter().collect();
    codes.sort();
    codes.dedup();
    for code in codes {
        err_obj.set(code, errs.iter().filter(|e| *e == code).count());
    }
    let dcg = |k: &str| -> Option<f64> { Some(cg1.get(k)?.saturating_sub(*cg0.get(k)?) as f64) };
    let round1 = |v: Option<f64>| v.map(|v| (v * 10.0).round() / 10.0);

    let mut r = Json::obj();
    r.set("tag", args.tag.clone().unwrap_or_else(|| "x".to_string()))
        .set("workload", args.wl.as_str())
        .set("conc", args.c)
        .set("maxc", args.maxc)
        .set("iters", args.iters)
        .set("waitMs", w.bridge.then_some(wait_ms))
        .set("seconds", (secs * 10.0).round() / 10.0)
        .set("runs", errs.len() + done_n)
        .set("failed", errs.len())
        .set("errs", err_obj)
        .set(
            "rps",
            ((errs.len() + done_n) as f64 / secs * 10.0).round() / 10.0,
        )
        .set("okRps", (done_n as f64 / secs * 10.0).round() / 10.0)
        .set("cpuTimeMsP50", pct(&sel(0, None), 0.5))
        .set("cpuTimeMsP99", pct(&sel(0, None), 0.99))
        .set("wallTimeMsP50", pct(&sel(1, None), 0.5))
        .set("durationMsP50", pct(&sel(2, None), 0.5))
        .set("durationMsP99", pct(&sel(2, None), 0.99))
        .set("queueWaitMsP50", pct(&sel(3, None), 0.5))
        .set("clientMsP50", pct(&sel(4, None), 0.5))
        .set("clientMsP99", pct(&sel(4, None), 0.99));
    let by_kind = |r: &mut Json, k: char, name: &str| {
        r.set(&format!("{name}ClientP50"), pct(&sel(4, Some(k)), 0.5))
            .set(&format!("{name}ClientP99"), pct(&sel(4, Some(k)), 0.99))
            .set(&format!("{name}CpuP50"), pct(&sel(0, Some(k)), 0.5))
            .set(&format!("{name}Ok"), sel(0, Some(k)).len());
    };
    if w.base == "mix" {
        by_kind(&mut r, 's', "short");
        by_kind(&mut r, 'l', "long");
    }
    if w.both {
        by_kind(&mut r, 'p', "prefix");
        by_kind(&mut r, 'o', "oneoff");
    }
    let cg_usec = dcg("usage_usec");
    r.set("cgroupCpuMsPerRun", cg_usec.map(|u| u / 1000.0 / n))
        .set("nodeCpuMsPerRun", Json::Null)
        // The bench process holds the engine: it stands where the child does.
        .set("childCpuMsPerRun", whole.cpu_ms / n)
        .set("engineCpuMsPerRun", eng.map(|e| e.cpu_ms / n))
        .set("cgroupUtil", cg_usec.map(|u| u / 1000.0 / elapsed_ms))
        .set(
            "throttledPct",
            dcg("nr_periods").map(|p| match dcg("nr_throttled") {
                Some(t) if p > 0.0 => (1000.0 * t / p).round() / 10.0,
                _ => 0.0,
            }),
        )
        .set("childThreadsMax", max(&s.threads))
        .set("childThreadsP50", pct(&s.threads, 0.5))
        .set("childRssMbMax", round1(max(&s.rss_mb)))
        .set("childRssMbP50", round1(pct(&s.rss_mb, 0.5)))
        .set("inflightP50", pct(&s.inflight, 0.5))
        .set("inflightMax", max(&s.inflight))
        .set("slotLimit", slot_limit)
        .set("slotLimitMin", s.slot.iter().copied().reduce(f64::min))
        .set("slotLimitP50", pct(&s.slot, 0.5))
        .set("slotLimitMax", max(&s.slot))
        .set("cpuMax", sys::cgroup_file("cpu.max"))
        .set("nproc", sys::nproc())
        .set("host", "rust-delay")
        .set("vcswPerRun", whole.vcsw / n)
        .set("ivcswPerRun", whole.ivcsw / n)
        .set("engineVcswPerRun", eng.map(|e| e.vcsw / n))
        .set("engineIvcswPerRun", eng.map(|e| e.ivcsw / n))
        .set("warmBusyMax", max(&s.warm_busy));
    let mut st = Json::obj();
    st.set("oneoffRunning", stats.oneoff_running)
        .set("warmBusy", stats.warm_busy)
        .set("warmRuns", stats.warm_runs)
        .set("warmIdle", stats.warm_idle)
        .set("idleMemoryBytes", stats.idle_memory_bytes)
        .set("warmBudgetBytes", stats.warm_budget_bytes)
        .set("rssBytes", stats.rss_bytes)
        .set("hardLineBytes", stats.hard_line_bytes)
        .set("underPressure", stats.under_pressure);
    r.set("stats", st);
    if w.base == "ping" {
        // Cell N3: one warm call makes `hostCalls` round trips at the link's latency.
        // Per-call values over successes, process values over all runs; null at K = 0.
        let per = |v: f64, runs: f64| {
            (args.host_calls > 0).then(|| v / (f64::from(args.host_calls) * runs))
        };
        let ok = done_n as f64;
        let client: f64 = sel(4, None).iter().sum();
        let cpu: f64 = sel(0, None).iter().sum();
        r.set("hostCalls", args.host_calls)
            .set("usPerCall", client * 1000.0 / ok)
            .set("usPerHostCall", per(client * 1000.0, ok))
            .set("countedCpuUsPerHostCall", per(cpu * 1000.0, ok))
            .set("procCpuUsPerHostCall", per(whole.cpu_ms * 1000.0, n))
            .set("vcswPerHostCall", per(whole.vcsw, n))
            .set("ivcswPerHostCall", per(whole.ivcsw, n))
            .set(
                "engineCpuUsPerHostCall",
                eng.and_then(|e| per(e.cpu_ms * 1000.0, n)),
            )
            .set("engineVcswPerHostCall", eng.and_then(|e| per(e.vcsw, n)))
            .set("engineIvcswPerHostCall", eng.and_then(|e| per(e.ivcsw, n)))
            .set("timerVcswPerHostCall", timer_d.and_then(|t| per(t.vcsw, n)));
    }
    if let Some(b) = args.tier_bucket {
        // Cell N1: counted CPU per call by call index, in buckets of `b` indices.
        // Run indices are 0..runs; a failed call leaves a gap (null in cpuFirst).
        let mut by_idx: Vec<Option<f64>> = vec![None; errs.len() + done_n];
        for c in &calls {
            by_idx[c.idx as usize] = Some(c.ms[0]);
        }
        let chunks: Vec<Vec<f64>> = by_idx
            .chunks(b)
            .map(|c| c.iter().flatten().copied().collect())
            .collect();
        let mean = |v: &Vec<f64>| v.iter().sum::<f64>() / v.len() as f64;
        let mut tier = Json::obj();
        tier.set("bucket", b)
            .set(
                "cpuMean",
                chunks
                    .iter()
                    .map(|c| Json::from(mean(c)))
                    .collect::<Vec<_>>(),
            )
            .set(
                "cpuP50",
                chunks
                    .iter()
                    .map(|c| Json::from(pct(c, 0.5)))
                    .collect::<Vec<_>>(),
            )
            .set(
                "cpuFirst",
                by_idx
                    .iter()
                    .take(b)
                    .map(|c| Json::from(*c))
                    .collect::<Vec<_>>(),
            );
        r.set("tier", tier);
    }

    let bin = args.bin.clone().unwrap_or_else(|| {
        let me = std::env::args().next().unwrap_or_default();
        let name = std::path::Path::new(&me)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        match name.strip_prefix("iso4-bench-") {
            Some(build) => format!("rust-{build}"),
            None => "rust".to_string(),
        }
    });
    let mut line = Json::obj();
    line.set("rep", args.rep)
        .set("cell", args.cell.clone().unwrap_or_else(|| args.wl.clone()))
        .set("bin", bin)
        .set("kind", "crowd")
        .set("wl", args.wl.as_str())
        .set("c", args.c)
        .set("cpus", sys::cpus())
        .set("mem", sys::mem_label())
        .set("maxc", args.maxc.map_or("-".to_string(), |m| m.to_string()))
        .set("loadmax", Json::Null)
        .set("gateWaitS", 0u32)
        .set("gateTimeout", 0u32)
        .set("load0", load0)
        .set("load1", sys::loadavg1())
        .set("runS", t_start.elapsed().as_secs())
        .set("r", r);
    println!("{}", line.line());
    // Instances and the engine live for the process; no orderly teardown.
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_follows_crowd() {
        let s = sources(10, 1);
        let mix = Workload::parse("pmix");
        assert!(matches!(pick(&mix, &s, 9, 0), (Task::Prefix("long"), 'l')));
        assert!(matches!(pick(&mix, &s, 8, 0), (Task::Prefix("fixed"), 's')));
        let both = Workload::parse("bothfetch");
        assert!(matches!(
            pick(&both, &s, 0, 0),
            (Task::Prefix("fetch"), 'p')
        ));
        assert!(matches!(pick(&both, &s, 0, 1), (Task::Oneoff(c), 'o') if c.contains("hostWait")));
        assert_eq!(pct(&[3.0, 1.0, 2.0], 0.5), Some(2.0));
    }

    /// At limit 1, waiters are admitted in arrival order.
    #[test]
    fn gate_is_fifo() {
        let gate = Gate::new(Some(1));
        let order = Mutex::new(Vec::new());
        gate.acquire(|| 1);
        std::thread::scope(|scope| {
            for id in 0..8u64 {
                let (gate, order) = (&gate, &order);
                scope.spawn(move || {
                    gate.acquire(|| 1);
                    order.lock().unwrap().push(id);
                    gate.release();
                });
                // Wait until this waiter holds its ticket before the next one arrives.
                while gate.state.lock().unwrap().next < id + 2 {
                    std::thread::yield_now();
                }
            }
            gate.release();
        });
        assert_eq!(order.into_inner().unwrap(), (0..8).collect::<Vec<_>>());
    }

    /// The hand-built blobs decode as `1` and `[]` inside the guest.
    #[test]
    fn blobs_reach_the_guest() {
        let host = Host::start(Duration::ZERO, RunLimits::default(), None);
        host.prepare("export async function f(...a) { if (a.length !== 0 || await hostWait() !== 1) throw new Error('bad blob') }");
        let done = mpsc::channel();
        let code = "const r = await hostWait(); if (r !== 1) throw new Error('bad blob ' + r)";
        for task in [Task::Oneoff(code), Task::Prefix("f")] {
            assert_eq!(host.exec(task, true, &done).0.error, None);
        }
    }
}
