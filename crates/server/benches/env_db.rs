//! What `env.db` costs: from customer code in the real sandbox process down to
//! the files of the storage program.
//!
//! `cargo bench -p iso4-server --bench env_db`, on a quiet machine. An argument
//! picks one part: `queries`, `neighbours`, `waits` or `process`; `quick` only
//! checks that everything runs. `ISO4_BENCH_OTHER=<path>` names a second
//! `iso4-v8`, such as one of an earlier commit; all parts measure both in turns.

#![expect(
    clippy::unwrap_used,
    clippy::print_stdout,
    reason = "a program for a developer"
)]

#[path = "../tests/common/mod.rs"]
mod common;
#[path = "../tests/common/database.rs"]
mod database;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use database::{json_in, Connection, Sandbox, Storage, Times};

fn main() {
    database::storage_program();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let quick = args.iter().any(|arg| arg == "quick");
    let parts = ["queries", "neighbours", "waits", "process"];
    let picked = |part: &str| {
        let any = parts.iter().any(|part| args.iter().any(|arg| arg == part));
        !any || args.iter().any(|arg| arg == part)
    };
    if picked("queries") {
        for _round in 0..if quick { 1 } else { 3 } {
            for binary in binaries() {
                queries(&binary, if quick { 2 } else { 200 });
            }
        }
    }
    if picked("neighbours") {
        let time = Duration::from_millis(if quick { 100 } else { 3000 });
        for (writers, databases) in [(0, 1), (1, 1), (4, 1), (16, 1), (16, 16)] {
            for binary in binaries() {
                neighbours(&binary, writers, databases, time);
            }
        }
    }
    if picked("waits") {
        for binary in binaries() {
            waits(&binary, if quick { 2 } else { 10 });
        }
    }
    if picked("process") {
        process(if quick { 2 } else { 50 });
    }
}

/// This one, and the other one to compare with.
fn binaries() -> Vec<PathBuf> {
    let other = std::env::var_os("ISO4_BENCH_OTHER").map(PathBuf::from);
    std::iter::once(PathBuf::from(env!("CARGO_BIN_EXE_iso4-v8")))
        .chain(other)
        .collect()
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

fn queries(binary: &Path, runs: usize) {
    println!("{}", binary.display());
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start_binary(binary, None);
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

    let ten = time_runs(&mut host, "p", &loop_of(10, save), runs);
    report("a call with 10 saves, one after the other", ten, 1);
    // The other binary can be older.
    if host.json("p", "return typeof env.db.batch") != r#""function""# {
        return;
    }
    let batch = "await env.db.batch(Array.from({ length: 10 }, (_, i) => \
        ['UPDATE t SET x = random() WHERE id = ?', [i + 1]])); return 1";
    let ten = time_runs(&mut host, "p", batch, runs);
    report("a call with a batch of the same 10", ten, 1);
}

/// What a program without a database notices while copies of others write, all
/// to one database or each to its own.
fn neighbours(binary: &Path, writers: usize, databases: usize, time: Duration) {
    println!("{}", binary.display());
    let storage = Storage::start();
    let ids: Vec<_> = (0..databases).map(|_| storage.create()).collect();
    // It runs code on 4 threads.
    let sandbox = &Sandbox::start_binary(binary, None);
    sandbox.attach(&storage, &ids);
    let mut host = sandbox.connect();
    for (i, id) in ids.iter().enumerate() {
        let program = format!("w{i}");
        host.program(&program, Some(*id));
        host.json(
            &program,
            "await env.db.query('CREATE TABLE t (n)'); \
             await env.db.query('INSERT INTO t VALUES (0)'); return 1",
        );
    }
    let stop = &AtomicBool::new(false);
    // Starting their copies is not what is measured.
    let started = &std::sync::Barrier::new(writers + 1);
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..writers)
            .map(|writer| {
                let id = ids[writer % ids.len()];
                scope.spawn(move || {
                    let mut host = sandbox.connect();
                    // Another program each, so another running copy.
                    let program = format!("writer{writer}");
                    host.program(&program, Some(id));
                    host.json(&program, "return 1");
                    started.wait();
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
        host.program("other", None);
        host.json("other", "return 1");
        started.wait();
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
        let what = format!("another program's call, {writers} write to {databases}");
        report(&what, times, 1);
        println!(
            "    its calls refused: {refused}, saves of the others: {:.0}/s",
            f64::from(saves) / time.as_secs_f64()
        );
    });
}

/// What still makes somebody wait: a page from storage, and a copy whose turn it
/// is while it is busy.
fn waits(binary: &Path, rounds: usize) {
    println!("{}", binary.display());
    let storage = Storage::start();
    let id = storage.create();
    let (mut opens, mut pages, mut behind, mut spins) = (vec![], vec![], vec![], vec![]);
    for round in 0..rounds {
        let sandbox = Sandbox::start_binary(binary, None);
        sandbox.attach(&storage, &[id]);
        let mut host = sandbox.connect();
        host.program("p", Some(id));
        let mut timed = |body: &str| {
            let start = Instant::now();
            host.json("p", body);
            start.elapsed()
        };
        timed("return 1");
        opens.push(timed("return (await env.db.query('SELECT 1')).raw"));
        if round == 0 {
            timed(
                "await env.db.query('CREATE TABLE big (x)'); \
                 await env.db.query(`WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL \
                   SELECT n + 1 FROM c WHERE n < 1000) INSERT INTO big SELECT zeroblob(3000) FROM c`); \
                 return 1",
            );
            continue;
        }
        // One page a row; this process has none of them yet.
        pages.push(timed(
            "return (await env.db.query('SELECT sum(length(x)) FROM big')).raw",
        ));

        // The turn of `busy` comes while its code computes. The one behind it
        // waits for that.
        let holder = "await env.db.query(`WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL \
            SELECT n + 1 FROM c WHERE n < 1000000) SELECT count(*) FROM c`); return 1";
        let busy = "const mine = env.db.query('SELECT 1'); \
            for (let i = 0, x = 1; i < 3e8; i++) x = (x * 7) | 0; await mine; return 1";
        let next = "return (await env.db.query('SELECT 2')).raw";
        host.json("p", next);
        let holder = host.start("p", holder, Times::default());
        std::thread::sleep(Duration::from_millis(30));
        let busy = host.start("p", busy, Times::default());
        std::thread::sleep(Duration::from_millis(30));
        let sent = Instant::now();
        let next = host.start("p", next, Times::default());
        json_in(&host.finish(next));
        behind.push(sent.elapsed());
        json_in(&host.finish(busy));
        spins.push(Duration::from_secs_f64(host.took(busy)[1] / 1000.0));
        json_in(&host.finish(holder));
    }
    report("a call that opens the database", opens, 1);
    report("a page from storage, of 1000 in one call", pages, 1000);
    report("CPU time of a run that has the turn and computes", spins, 1);
    report("a read behind it", behind, 1);

    // Storage hangs, and as many copies as there are threads open the database.
    let sandbox = Sandbox::start_binary(binary, None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("free", None);
    host.program("p", Some(id));
    host.json("free", "return 1");
    storage.signal(libc::SIGSTOP);
    let limit = Times {
        wall: Some(500),
        ..Times::default()
    };
    let hanging = host.start("p", "await env.db.query('SELECT 1')", limit);
    std::thread::sleep(Duration::from_millis(50));
    let free = Instant::now();
    host.json("free", "return 1");
    println!(
        "one copy waits for hanging storage: another program {:.1?}",
        free.elapsed()
    );
    host.finish(hanging);
    println!(
        "    and it has its thread for {:.0?}, its limit is 500 ms",
        free.elapsed()
    );
    storage.signal(libc::SIGCONT);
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
