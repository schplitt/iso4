//! What `env.db` costs: from customer code in the real sandbox process down to
//! the files of the storage program.
//!
//! `cargo bench -p iso4-server --bench env_db`, on a quiet machine. An argument
//! picks one part: `queries`, `neighbours` or `process`; `quick` only checks
//! that everything runs. `ISO4_BENCH_OTHER=<path>` names a second `iso4-v8`
//! that `process` measures as well, such as one of an earlier commit.

#![expect(
    clippy::unwrap_used,
    clippy::print_stdout,
    reason = "a program for a developer"
)]

#[path = "../tests/common/mod.rs"]
mod common;
#[path = "../tests/common/database.rs"]
mod database;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use database::{json_in, Connection, Sandbox, Storage, Times};

fn main() {
    database::storage_program();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let quick = args.iter().any(|arg| arg == "quick");
    let parts = ["queries", "neighbours", "process"];
    let picked = |part: &str| {
        let any = parts.iter().any(|part| args.iter().any(|arg| arg == part));
        !any || args.iter().any(|arg| arg == part)
    };
    if picked("queries") {
        queries(if quick { 2 } else { 200 });
    }
    if picked("neighbours") {
        neighbours(Duration::from_millis(if quick { 100 } else { 5000 }));
    }
    if picked("process") {
        process(if quick { 2 } else { 50 });
    }
}

/// Prints the middle, the 99th percentile and the longest.
fn report(what: &str, mut times: Vec<Duration>, each: u32) {
    if times.is_empty() {
        println!("{what:<52} no call was taken");
        return;
    }
    times.sort_unstable();
    let at = |share: f64| times[((times.len() - 1) as f64 * share) as usize] / each;
    println!(
        "{what:<52} p50 {:>10.1?}  p99 {:>10.1?}  max {:>10.1?}  ({} times)",
        at(0.5),
        at(0.99),
        at(1.0),
        times.len()
    );
}

/// The time from sending each run to its result, one after the other.
fn time_runs(host: &mut Connection, program: &str, body: &str, runs: usize) -> Vec<Duration> {
    host.json(program, body);
    (0..runs)
        .map(|_| {
            let start = Instant::now();
            let run = host.start(program, body, Times::default());
            let answer = host.finish(run);
            let time = start.elapsed();
            json_in(&answer);
            time
        })
        .collect()
}

fn queries(runs: usize) {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json(
        "p",
        "await env.db.query('CREATE TABLE t (id INTEGER PRIMARY KEY, x TEXT)'); \
         await env.db.query(`WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c \
           WHERE n < 1000) INSERT INTO t SELECT n, 'row ' || n FROM c`); return 1",
    );
    let empty = time_runs(&mut host, "p", "return 1", runs);
    report("a call without a query", empty, 1);

    let read = "(await env.db.query('SELECT x FROM t WHERE id = ?', [i % 1000 + 1])).raw[0][0]";
    let loop_of = |count: usize, step: &str| {
        format!("let last; for (let i = 0; i < {count}; i++) last = {step}; return 1")
    };
    let one = time_runs(&mut host, "p", &loop_of(1, read), runs);
    report("a call with one small read", one, 1);
    let hundred = time_runs(&mut host, "p", &loop_of(100, read), runs);
    report("a call with 100 small reads", hundred, 1);
    let many = time_runs(&mut host, "p", &loop_of(1000, read), runs.div_ceil(10));
    report("a small read, of 1000 in one call", many, 1000);

    // Another value each time: SQLite does not write one that is there already.
    let save = "await env.db.query('UPDATE t SET x = random() WHERE id = ?', [i + 1])";
    let one = time_runs(&mut host, "p", &loop_of(1, save), runs);
    report("a call with one small save", one, 1);
    // Until 4 MB were saved, each save also makes the log file longer, which
    // costs the file system a flush of its own. That is after about 500 small
    // saves, so there are fewer up to here.
    let many = time_runs(&mut host, "p", &loop_of(20, save), runs.div_ceil(20));
    report("a small save, of 20 in one call", many, 20);
    host.json(
        "p",
        "await env.db.query('CREATE TABLE big (x)'); \
         await env.db.query('INSERT INTO big VALUES (zeroblob(1700000)), (zeroblob(1700000)), (zeroblob(1700000))'); return 1",
    );
    let many = time_runs(&mut host, "p", &loop_of(20, save), runs.div_ceil(10));
    report("the same, once 5 MB were saved", many, 20);
}

/// What a program without a database notices while copies of another one write.
fn neighbours(time: Duration) {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("w", Some(id));
    host.json("w", "await env.db.query('CREATE TABLE t (n)'); return 1");
    host.json(
        "w",
        "await env.db.query('INSERT INTO t VALUES (0)'); return 1",
    );
    let sandbox = &sandbox;
    // The sandbox runs code on 4 threads.
    for writers in [0, 1, 4, 16] {
        let stop = AtomicBool::new(false);
        let stop = &stop;
        std::thread::scope(|scope| {
            let threads: Vec<_> = (0..writers)
                .map(|writer| {
                    scope.spawn(move || {
                        let mut host = sandbox.connect();
                        // Another program each, so another running copy.
                        let program = format!("writer{writer}");
                        host.program(&program, Some(id));
                        let mut saves = 0;
                        while !stop.load(Ordering::Relaxed) {
                            let body = "for (let i = 0; i < 5; i++) \
                                await env.db.query('UPDATE t SET n = n + 1'); return 1";
                            if run_or_refused(&mut host, &program, body) {
                                saves += 5;
                            }
                        }
                        saves
                    })
                })
                .collect();
            let mut host = sandbox.connect();
            host.program("other", None);
            host.json("other", "return 1");
            let (mut times, mut refused) = (Vec::new(), 0);
            let start = Instant::now();
            while start.elapsed() < time {
                let sent = Instant::now();
                if run_or_refused(&mut host, "other", "return 1") {
                    times.push(sent.elapsed());
                } else {
                    refused += 1;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            stop.store(true, Ordering::Relaxed);
            let saves: u32 = threads.into_iter().map(|t| t.join().unwrap()).sum();
            report(
                &format!("another program's call, {writers} copies writing"),
                times,
                1,
            );
            println!(
                "    its calls refused: {refused}, saves of the others: {:.0}/s",
                f64::from(saves) / time.as_secs_f64()
            );
        });
    }
}

/// Whether the run was taken; any other failure ends the benchmark.
fn run_or_refused(host: &mut Connection, program: &str, body: &str) -> bool {
    let run = host.start(program, body, Times::default());
    let answer = host.finish(run);
    if answer.contains("ERR_CAPACITY_CPU") {
        return false;
    }
    json_in(&answer);
    true
}

fn process(starts: usize) {
    let ours = env!("CARGO_BIN_EXE_iso4-v8").to_string();
    let other = std::env::var("ISO4_BENCH_OTHER").ok();
    let mut variants = vec![("this build", ours.clone(), Some(&[][..]))];
    if let Some(other) = other {
        variants.push(("the other build", other, Some(&[][..])));
    }
    variants.push(("this build, --storage-socket", ours, None));
    for (what, binary, _) in &variants {
        let binary = Path::new(binary);
        let size = std::fs::metadata(binary).unwrap().len();
        println!("{what}: {:.2} MB", size as f64 / 1e6);
    }
    let mut times = vec![Vec::new(); variants.len()];
    // In turn, so that a change of the machine hits all of them.
    for _ in 0..starts {
        for (times, (_, binary, flags)) in times.iter_mut().zip(&variants) {
            let start = Instant::now();
            let sandbox = Sandbox::start_binary(Path::new(binary), *flags);
            times.push(start.elapsed());
            drop(sandbox);
        }
    }
    for (times, (what, binary, flags)) in times.into_iter().zip(&variants) {
        report(&format!("start until it listens: {what}"), times, 1);
        let sandbox = Sandbox::start_binary(Path::new(binary), *flags);
        std::thread::sleep(Duration::from_millis(500));
        println!("    idle: {}", memory(sandbox.pid()));
    }
}

fn memory(pid: u32) -> String {
    let Ok(rollup) = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) else {
        return "only known on Linux".into();
    };
    let lines = rollup.lines().filter(|line| {
        ["Rss:", "Private_Dirty:"]
            .iter()
            .any(|name| line.starts_with(name))
    });
    lines
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join(", ")
}
