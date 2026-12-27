//! `env.db.batch` and `env.db.exec` from customer code down to the files, see `database.rs`.

#![expect(clippy::unwrap_used, reason = "test helpers")]

mod common;
#[path = "common/database.rs"]
mod database;

use std::time::{Duration, Instant};

use database::{json_in, Fault, Sandbox, Storage, Times};

#[test]
#[ignore = "started by the tests"]
fn storage_program() {
    database::storage_program();
}

/// It computes until it is aborted.
const HOLDER: Times = Times {
    cpu: Some(60_000),
    wall: Some(60_000),
    grace: None,
};

/// Until a run that began before has the database: then nobody else gets it.
fn wait_until_held(host: &mut database::Connection, program: &str) {
    let limit = Times {
        wall: Some(1000),
        ..Times::default()
    };
    let held = (0..100).any(|_| {
        let other = host.start(program, "await env.db.query('SELECT 1')", limit);
        host.finish(other).contains("ERR_WALL_TIMEOUT")
    });
    assert!(held, "nobody took the database");
}

/// Everything a statement can be given and give goes through both calls.
#[test]
fn query_and_batch_give_the_same() {
    let storage = Storage::start();
    let ids = [storage.create(), storage.create()];
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &ids);
    let mut host = sandbox.connect();
    let body = |ask: &str| {
        format!(
            "const ask = {ask}; const all = []; \
             const ascii = (value) => typeof value === 'string' ? escape(value) : value; \
             for (const [sql, params] of [ \
               ['CREATE TABLE t (n INTEGER PRIMARY KEY, x UNIQUE)'], \
               ['SELECT ?, ?, typeof(?), typeof(?), typeof(?)', [true, false, 7, 0.5, 7n]], \
               ['SELECT ?, typeof(?), ?, ?', [NaN, Infinity, null, -0]], \
               ['SELECT CAST(? AS TEXT), ?', [2n ** 63n - 1n, 2 ** 53 - 1]], \
               ['SELECT ?, ?, length(?)', ['ü\\0\\u20ac', new Uint8Array([0, 255]), '']], \
               ['SELECT 1 AS a, 2 AS a, 3 AS __proto__'], \
               ['SELECT * FROM t'], \
               [\"INSERT INTO t VALUES (?, 'a'), (?, 'b')\", [5, 6]], \
               [\"INSERT INTO t (x) VALUES ('c'), ('d') RETURNING n, x\"], \
               ['UPDATE t SET x = x || n WHERE n > ? RETURNING *', [6]], \
               ['SELECT last_insert_rowid(), x FROM t ORDER BY n DESC'], \
               ['DELETE FROM t WHERE n = 5'], \
               ['PRAGMA table_info(t)'], \
               ['SELECT 9007199254740992 AS big'], \
               ['INSERT INTO t VALUES (9007199254740993, 1) RETURNING n'], \
               ['INSERT INTO t VALUES (9007199254740993, 1)'], \
               ['DELETE FROM t WHERE n > 100'], \
               [\"INSERT INTO t VALUES (9, 'b')\"], \
               ['SELEC 1'], [''], ['SELECT 1; SELECT 2'], ['SELECT ?'], ['SELECT 1', [1]], \
               ['SELECT ?', [2n ** 63n]], ['SELECT ?', [undefined]], ['SELECT ?', [{{}}]], \
               ['SELECT ?', [new Uint8Array(2200000)]], ['SELECT ?', 'a'], [7], \
               ['SELECT zeroblob(3000000)'], \
               ['BEGIN'], ['SELECT changes()'], ['CREATE TEMP TABLE a (x)'], \
               [\"VACUUM INTO ''\"], ['PRAGMA user_version'], ['SELECT * FROM _iso4_x'], \
             ]) {{ \
               const got = await ask(sql, params).catch((e) => \
                 [e.code, e.sqliteCode, e.message.replace('statements[0]: ', '')]); \
               if (got.meta) {{ \
                 if (!Number.isInteger(got.meta.durationMs)) all.push('no duration'); \
                 delete got.meta.durationMs; \
                 got.meta = Object.getOwnPropertyNames(got.meta).map((name) => {{ \
                   try {{ return [name, got.meta[name]] }} catch (e) {{ return [name, e.code] }} }}); \
                 got.rows = got.rows.map((row) => Object.entries(row).map((pair) => pair.map(ascii))); \
                 got.raw = got.raw.map((row) => row.map(ascii)); \
               }} \
               all.push([sql, got]); \
             }} \
             return all"
        )
    };
    let ways = [
        "(sql, params) => env.db.query(sql, params)",
        "(sql, params) => env.db.batch([[sql, params]]).then(([r]) => r)",
    ];
    let [query, batch] = [0, 1].map(|way| {
        let program = format!("p{way}");
        host.program(&program, Some(ids[way]));
        host.json(&program, &body(ways[way]))
    });
    assert_eq!(query, batch);
    for part in [
        r#"["ERR_DB_INT_PRECISION",null,"column 'big' holds"#,
        r#"["lastInsertRowid","ERR_DB_INT_PRECISION"]"#,
        "SQLITE_CONSTRAINT_UNIQUE",
        "ERR_DB_BLOCKED",
        "a value can have at most 2 MB",
        "%FC%00%u20AC",
    ] {
        assert!(query.contains(part), "{part} in {query}");
    }
}

#[test]
fn an_error_anywhere_saves_nothing() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json(
        "p",
        "await env.db.batch([['CREATE TABLE t (n UNIQUE)'], ['INSERT INTO t VALUES (0)'], \
           ['CREATE TABLE child (n REFERENCES t (n) DEFERRABLE INITIALLY DEFERRED)']])",
    );
    let out = host.json(
        "p",
        "const good = [['INSERT INTO t VALUES (?)', [1]], ['CREATE TABLE u (x)'], \
           ['INSERT INTO u SELECT n FROM t']]; \
         const wrong = []; let failed = 0; \
         for (const [sql, code] of [['INSERT INTO t VALUES (0)', 'ERR_DB_QUERY'], \
             ['INSERT INTO t VALUES (2), (0)', 'ERR_DB_QUERY'], ['SELEC', 'ERR_DB_QUERY'], \
             ['INSERT OR ROLLBACK INTO t VALUES (0)', 'ERR_DB_QUERY'], \
             ['COMMIT', 'ERR_DB_BLOCKED'], ['SELECT 9007199254740992', 'ERR_DB_INT_PRECISION']]) \
           for (const at of [0, 1, 3]) { \
             const list = good.slice(); list.splice(at, 0, [sql]); \
             const e = await env.db.batch(list).catch((e) => e); \
             const tables = (await env.db.query('SELECT count(*) FROM sqlite_schema \
               WHERE type = ?', ['table'])).raw[0][0]; \
             const rows = (await env.db.query('SELECT n FROM t')).raw.join(); \
             if (e.code !== code || e.statement !== at || !e.message.startsWith(`statements[${at}]: `) \
               || tables !== 2 || rows !== '0') wrong.push([sql, at, e, e.message, tables, rows]); \
             failed++; \
           } \
         const last = await env.db.batch([['INSERT INTO child VALUES (5)'], ['SELECT 1']]).catch((e) => e); \
         const there = (await env.db.query('SELECT count(*) FROM child')).raw[0][0]; \
         return [wrong, failed, last, last.message, there]",
    );
    assert_eq!(
        out,
        r#"[[],18,{"code":"ERR_DB_QUERY","sqliteCode":"SQLITE_CONSTRAINT_FOREIGNKEY"},"#
            .to_string()
            + r#""FOREIGN KEY constraint failed; nothing of the batch is saved",0]"#
    );
}

/// Batches of many copies and single queries, all at the same time. What one
/// batch saw and wrote has nothing of others in between.
#[test]
fn batches_do_not_mix_with_other_calls() {
    const RUNS: usize = 12;
    const STEPS: usize = 4;
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    let copies = ["one", "two", "three", "four"];
    for copy in copies {
        host.program(copy, Some(id));
    }
    host.json(
        "one",
        "await env.db.batch([['CREATE TABLE c (n)'], ['INSERT INTO c VALUES (0)'], \
           ['CREATE TABLE log (at INTEGER PRIMARY KEY, batch)']])",
    );
    let up = "UPDATE c SET n = n + 1 RETURNING n";
    let body = format!(
        "const wrong = []; \
         for (let i = 0; i < {STEPS}; i++) {{ \
           const mine = String(Math.random()); \
           const log = ['INSERT INTO log (batch) VALUES (?)', [mine]]; \
           const single = env.db.query('{up}'); \
           const all = env.db.batch([['{up}'], log, ['{up}'], log, ['{up}'], log, ['{up}']]); \
           const alone = env.db.query('INSERT INTO log (batch) VALUES (NULL)'); \
           const seen = (await all).filter((r) => r.raw.length).map((r) => r.raw[0][0]); \
           if (seen.length !== 4 || seen.some((n, i) => n !== seen[0] + i)) wrong.push(seen); \
           await single; await alone; \
         }} \
         return wrong"
    );
    // The last one waits for the saves of all others, on any disk.
    let limit = Times {
        wall: Some(55_000),
        ..Times::default()
    };
    let runs: Vec<u32> = (0..RUNS)
        .map(|i| host.start(copies[i % copies.len()], &body, limit))
        .collect();
    for run in runs {
        assert_eq!(json_in(&host.finish(run)), "[]");
    }
    let all = RUNS * STEPS;
    let state = host.json(
        "two",
        "const rows = async (sql) => (await env.db.query(sql)).raw; \
         return [await rows('SELECT n FROM c'), await rows('SELECT count(*), count(batch) FROM log'), \
           await rows('SELECT count(*) FROM (SELECT batch FROM log WHERE batch IS NOT NULL \
             GROUP BY batch HAVING count(*) <> 3 OR max(at) - min(at) <> 2)')]",
    );
    assert_eq!(
        state,
        format!("[[[{}]],[[{},{}]],[[0]]]", all * 5, all * 4, all * 3)
    );
}

/// Kills the sandbox process at many moments of a batch, from before it begins
/// to after its answer.
#[test]
fn a_kill_during_a_batch_leaves_all_or_nothing() {
    const ROUNDS: u32 = 45;
    let storage = Storage::start();
    let mut id = storage.create();
    // Some pages each, so that the save takes a while.
    let body = |round: u32, middle: &str| {
        format!(
            "const row = (i) => ['INSERT INTO t VALUES (?, ?, randomblob(30000))', [{round}, i]]; \
             await env.db.batch([row(0), row(1), row(2), row(3), \
               ['UPDATE c SET n = n + 1'], {middle} row(4), row(5), row(6), row(7)]); return 1"
        )
    };
    let endless = "['WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) \
        SELECT count(*) FROM c'],";
    let check = "const one = async (sql) => (await env.db.query(sql)).raw[0]; \
        return [(await one('SELECT n FROM c'))[0], \
          ...await one('SELECT count(DISTINCT round), count(*) FROM t'), \
          ...await one('PRAGMA integrity_check')]";
    let mut took = Duration::ZERO;
    let (mut there, mut gone) = (0, 0);
    for round in 0..=ROUNDS {
        let sandbox = Sandbox::start(None);
        sandbox.attach(&storage, &[id]);
        let mut host = sandbox.connect();
        host.program("p", Some(id));
        if round == 0 {
            host.json(
                "p",
                "await env.db.batch([['CREATE TABLE t (round, i, x)'], ['CREATE TABLE c (n)'], \
                   ['INSERT INTO c VALUES (0)']])",
            );
            // The first ones make the log longer.
            for n in 0..3 {
                // New code each time, as in the rounds.
                let run = host.start("p", &body(1000 + n, ""), Times::default());
                let start = Instant::now();
                assert_eq!(json_in(&host.finish(run)), "1");
                took = start.elapsed();
            }
            host.json(
                "p",
                "await env.db.batch([['DELETE FROM t'], ['UPDATE c SET n = 0']])",
            );
        }
        let state = host.json("p", check);
        assert_eq!(
            state,
            format!(r#"[{there},{there},{},"ok"]"#, there * 8),
            "before round {round}"
        );
        if round == ROUNDS {
            break;
        }
        // So that no start of the program is in the time.
        host.json("p", "return 1");
        let confirmed = round >= ROUNDS - 5;
        // Up to 7 from nothing to nearly twice the time of a batch, 8 between two
        // of its statements, 9 while storage flushes its save.
        let step = if confirmed { 10 } else { round % 10 };
        let middle = if step == 8 { endless } else { "" };
        if step == 9 {
            storage.set_fault(Fault::Hang, id);
        }
        let run = host.start("p", &body(round, middle), Times::default());
        match step {
            0..8 => std::thread::sleep(took * step / 4),
            8 => {
                wait_until_held(&mut host, "p");
                // Only the endless statement computes that long.
                #[cfg(target_os = "linux")]
                {
                    let (start, before) = (Instant::now(), sandbox.cpu_ticks());
                    while sandbox.cpu_ticks() < before + 50 {
                        assert!(start.elapsed() < Duration::from_secs(20), "it is stuck");
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
            9 => storage.wait_for_hang(),
            _ => assert_eq!(json_in(&host.finish(run)), "1"),
        }
        drop(sandbox);
        drop(host);
        storage.clear_fault();
        id = storage.claim(id);
        let sandbox = Sandbox::start(None);
        sandbox.attach(&storage, &[id]);
        let mut host = sandbox.connect();
        host.program("p", Some(id));
        let n = host.json(
            "p",
            "return (await env.db.query('SELECT n FROM c')).raw[0][0]",
        );
        match n.parse::<u32>().unwrap() - there {
            0 if !confirmed => {
                gone += 1;
                // The disk is as fast as others let it be, so the time follows.
                if (4..8).contains(&step) {
                    took = took * 5 / 4;
                }
            }
            1 => {
                there += 1;
                assert!(middle.is_empty(), "it never ended");
                if step < 4 {
                    took = took * 4 / 5;
                }
            }
            other => panic!("round {round}: {other} more"),
        }
    }
    println!("a batch takes {took:?}; {there} are there, {gone} are not");
    assert!(there > 5 && gone > 5, "{there} there, {gone} not");
}

/// What the other calls keep to, a batch does as well.
#[test]
fn a_batch_keeps_to_limits_and_the_end_of_its_run() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    let there = "return (await env.db.query('SELECT group_concat(x) FROM t')).raw[0][0]";
    let busy = |rows: &str| {
        format!(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c {rows}) \
             SELECT count(*) FROM c"
        )
    };
    let forever = busy("");
    let cpu = Times {
        cpu: Some(100),
        ..Times::default()
    };
    let wall = Times {
        wall: Some(300),
        ..Times::default()
    };
    for (times, code) in [(cpu, "ERR_CPU_TIMEOUT"), (wall, "ERR_WALL_TIMEOUT")] {
        // The limit comes in one statement, or somewhere in many.
        for list in [
            format!("[['INSERT INTO t VALUES (1)'], ['{forever}'], ['INSERT INTO t VALUES (2)']]"),
            format!(
                "[['INSERT INTO t VALUES (1)'], ...Array(20000).fill(['{}'])]",
                busy("WHERE x < 1000")
            ),
        ] {
            let started = Instant::now();
            let body = format!("try {{ await env.db.batch({list}) }} catch {{ return 'caught' }}");
            let run = host.start("p", &body, times);
            let answer = host.finish(run);
            assert!(answer.contains(code), "{answer}");
            let took = started.elapsed();
            assert!(took < Duration::from_secs(10), "{took:?}");
            assert_eq!(host.json("p", there), "null");
        }
    }

    // It waits in the line with what it was given, also if nobody waits for it.
    let holder = host.start("p", &format!("await env.db.query('{forever}')"), HOLDER);
    wait_until_held(&mut host, "p");
    let run = host.start(
        "p",
        "const list = [['INSERT INTO t VALUES (?)', [new Uint8Array([51])]], \
           ['INSERT INTO t VALUES (?), (?)', ['4', 5n]], ['SELECT 1']]; \
         env.db.batch(list); list[0][1][0].fill(0); list[1][1].length = 0; list.length = 1; \
         return 'over'",
        Times::default(),
    );
    // Long enough for the run to call it, and the holder still holds.
    wait_until_held(&mut host, "p");
    host.abort(holder);
    assert!(host.finish(holder).contains("ERR_ABORTED"));
    assert_eq!(json_in(&host.finish(run)), r#""over""#);
    assert_eq!(host.json("p", there), r#""3,4,5""#);
}

/// The first statement needs no storage, the second does.
#[test]
fn a_statement_that_cannot_read_is_named() {
    let storage = Storage::start();
    let id = storage.create();
    let first = Sandbox::start(None);
    first.attach(&storage, &[id]);
    let mut host = first.connect();
    host.program("p", Some(id));
    host.json(
        "p",
        "await env.db.batch([['CREATE TABLE t (x)'], ['INSERT INTO t VALUES (1)']])",
    );
    drop(host);
    drop(first);
    // This one has read the schema, but nothing of the table.
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('SELECT 1 FROM t LIMIT 0')");
    storage.kill();
    let failed = host.json(
        "p",
        "return await env.db.batch([['SELECT 1'], ['SELECT x FROM t']]) \
           .then(() => 'ran', (e) => [e.code, e.statement, e.message])",
    );
    let expected = r#"["ERR_DB_QUERY",1,"statements[1]: the database failed during the query: "#;
    assert!(failed.starts_with(expected), "{failed}");
}

/// Nobody knows whether it is there, but never is a part of it.
#[test]
fn a_batch_with_an_unknown_outcome_is_there_as_a_whole_or_not() {
    for (fault, rows) in [(Fault::KillBefore, "0"), (Fault::KillAfter, "3")] {
        let storage = Storage::start();
        let id = storage.create();
        let sandbox = Sandbox::start(None);
        sandbox.attach(&storage, &[id]);
        let mut host = sandbox.connect();
        host.program("p", Some(id));
        host.json("p", "await env.db.query('CREATE TABLE t (x)')");
        storage.set_fault(fault, id);
        let run = host.start(
            "p",
            "try { await env.db.batch(Array(3).fill(['INSERT INTO t VALUES (1)'])) } \
             catch { return 'caught' }",
            Times::default(),
        );
        let answer = host.finish(run);
        assert!(answer.contains("ERR_DB_OUTCOME_UNKNOWN"), "{answer}");
        storage.clear_fault();
        storage.restart();
        sandbox.attach(&storage, &[id]);
        let count = "return (await env.db.query('SELECT count(*) FROM t')).raw[0][0]";
        assert_eq!(host.json("p", count), rows, "{fault:?}");
    }
}

#[test]
fn exec_runs_a_text_or_nothing_of_it() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    let out = host.json(
        "p",
        "const good = ['CREATE TABLE a (x UNIQUE)', 'CREATE INDEX a_x ON a (x)', \
           \"INSERT INTO a VALUES ('x;y') RETURNING x\"]; \
         const rows = async (sql) => (await env.db.query(sql)).raw; \
         const out = []; \
         for (const bad of ['SELEC', 'INSERT INTO a VALUES (1), (1)', 'ROLLBACK', 'SELECT changes()', \
             \"VACUUM INTO ''\", 'ATTACH 0 AS b', 'CREATE TEMP TABLE b (x)', 'CREATE TABLE _iso4_b (x)', \
             'SELECT ?']) \
           for (const at of [0, 1, 3]) { \
             const list = good.slice(); list.splice(at, 0, bad); \
             const e = await env.db.exec(list.join(';\\n')).catch((e) => e); \
             out.push({ ERR_DB_QUERY: 'q', ERR_DB_BLOCKED: 'b' }[e.code]); \
             if ((await rows('SELECT count(*) FROM sqlite_schema'))[0][0] !== 0) out.push([bad, at]); \
           } \
         const done = await env.db.exec(good.join(';') + '; -- end'); \
         return [out.join(''), typeof done, await rows('SELECT x FROM a')]",
    );
    assert_eq!(
        out,
        r#"["qqqqqqbbbbbbbbbbbbbbbbbbqqq","undefined",[["x;y"]]]"#
    );
    // Its limits, its place in the line and the end of the run are those of a query.
    let forever = "try { await env.db.exec(`INSERT INTO a VALUES (2); WITH RECURSIVE c(x) AS \
        (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT x FROM c`) } catch { return 'caught' }";
    let limit = Times {
        wall: Some(300),
        ..Times::default()
    };
    let limited = host.start("p", forever, limit);
    assert!(host.finish(limited).contains("ERR_WALL_TIMEOUT"));
    let holder = host.start("p", forever, HOLDER);
    wait_until_held(&mut host, "p");
    let run = host.start(
        "p",
        "env.db.exec('INSERT INTO a VALUES (3); INSERT INTO a VALUES (4)'); return 'over'",
        Times::default(),
    );
    wait_until_held(&mut host, "p");
    host.abort(holder);
    assert!(host.finish(holder).contains("ERR_ABORTED"));
    assert_eq!(json_in(&host.finish(run)), r#""over""#);
    let there = "return (await env.db.query('SELECT x FROM a')).raw.join()";
    assert_eq!(host.json("p", there), r#""x;y,3,4""#);
}

/// Settling a promise runs a getter for `then`, which can call the next batch
/// before the last one returned.
#[cfg(target_os = "linux")]
#[test]
fn batches_inside_each_other_hold_no_copies() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    let most = || -> u64 {
        let status = std::fs::read_to_string(format!("/proc/{}/status", sandbox.pid())).unwrap();
        let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    };
    let body = |depth: u32| {
        format!(
            "const mb = new Uint8Array(1 << 20); let left = {depth}; \
             const list = Array(32).fill(['SELECT length(?)', [mb]]); \
             const next = () => {{ if (left > 0) {{ left--; env.db.batch(list) }} }}; \
             Object.defineProperty(Array.prototype, 'then', \
               {{ configurable: true, get() {{ next() }} }}); \
             next(); delete Array.prototype.then; return left"
        )
    };
    assert_eq!(host.json("p", &body(1)), "0");
    let one = most();
    assert_eq!(host.json("p", &body(8)), "0");
    let more = (most() - one) / 1024;
    assert!(more < 64, "{more} MB more");
}
