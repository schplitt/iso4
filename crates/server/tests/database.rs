//! `env.db` from customer code down to the files: the real sandbox process,
//! and the storage program in another one.

#![expect(clippy::unwrap_used, reason = "test helpers")]

mod common;
#[path = "common/database.rs"]
mod database;

use std::time::{Duration, Instant};

use database::{code, json_in, Fault, Sandbox, Storage, Times};

#[test]
#[ignore = "started by the tests"]
fn storage_program() {
    database::storage_program();
}

#[test]
fn a_row_survives_the_sandbox_process() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    let written = host.json(
        "p",
        "return (await env.db.query('INSERT INTO t VALUES (?)', ['still here'])).meta.changes",
    );
    assert_eq!(written, "1");
    drop(host);
    drop(sandbox);

    let id = storage.claim(id);
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    let rows = host.json("p", "return (await env.db.query('SELECT x FROM t')).rows");
    assert_eq!(rows, r#"[{"x":"still here"}]"#);
}

#[test]
fn two_programs_with_the_same_table_are_apart() {
    let storage = Storage::start();
    let ids = [storage.create(), storage.create()];
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &ids);
    let mut host = sandbox.connect();
    for (prefix, id) in ["a", "b"].into_iter().zip(ids) {
        host.program(prefix, Some(id));
        host.json(prefix, "await env.db.query('CREATE TABLE t (x)')");
        host.json(
            prefix,
            &format!("await env.db.query('INSERT INTO t VALUES (?)', ['of {prefix}'])"),
        );
    }
    for prefix in ["a", "b"] {
        let raw = host.json(prefix, "return (await env.db.query('SELECT x FROM t')).raw");
        assert_eq!(raw, format!(r#"[["of {prefix}"]]"#));
    }
    // A held prefix cannot be moved to the other database.
    assert_eq!(host.prepare("held", &code("return 1"), Some(ids[0])), "");
    let taken = host.prepare("held", &code("return 1"), Some(ids[1]));
    assert!(taken.contains("ERR_PREFIX_ID_TAKEN"), "{taken}");
}

/// Two prefixes with one database are never the same running copy.
#[test]
fn copies_that_count_up_one_number_lose_no_step() {
    const RUNS: usize = 12;
    const STEPS: usize = 10;
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    let copies = ["one", "two", "three"];
    for copy in copies {
        host.program(copy, Some(id));
    }
    host.json("one", "await env.db.query('CREATE TABLE t (n)')");
    host.json("one", "await env.db.query('INSERT INTO t VALUES (0)')");
    let body = format!(
        "const seen = []; for (let i = 0; i < {STEPS}; i++) \
         seen.push((await env.db.query('UPDATE t SET n = n + 1 RETURNING n')).raw[0][0]); \
         return seen"
    );
    let runs: Vec<u32> = (0..RUNS)
        .map(|i| host.start(copies[i % copies.len()], &body, Times::default()))
        .collect();
    let mut seen: Vec<usize> = runs
        .into_iter()
        .flat_map(|run| {
            let json = json_in(&host.finish(run));
            let numbers = json.trim_matches(['[', ']']).split(',');
            numbers.map(|n| n.parse().unwrap()).collect::<Vec<_>>()
        })
        .collect();
    seen.sort_unstable();
    assert_eq!(seen, (1..=RUNS * STEPS).collect::<Vec<_>>());
    let last = host.json("two", "return (await env.db.query('SELECT n FROM t')).raw");
    assert_eq!(last, format!("[[{}]]", RUNS * STEPS));
}

/// SQL's own `last_insert_rowid()` is about the run, not about the connection.
#[test]
fn a_run_sees_the_last_row_it_inserted_itself() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    let last = "(await env.db.query('SELECT last_insert_rowid()')).raw[0][0]";
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    let own = format!(
        "const before = {last}; await env.db.query('INSERT INTO t VALUES (1)'); \
         await new Promise((r) => setTimeout(r, 1)); return [before, {last}]"
    );
    assert_eq!(host.json("p", &own), "[0,1]");
    assert_eq!(host.json("p", &own), "[0,2]");
    assert_eq!(host.json("p", &format!("return {last}")), "0");
}

#[test]
fn values_and_errors_are_as_documented() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (n UNIQUE)')");
    for (body, expected) in [
        (
            "return (await env.db.query('SELECT ?, ?, typeof(?), typeof(?), typeof(?)', \
             [true, false, 7, 0.5, 7n])).raw[0]",
            r#"[1,0,"integer","real","integer"]"#,
        ),
        (
            "return (await env.db.query('SELECT ?, typeof(?)', [NaN, Infinity])).raw[0]",
            r#"[null,"real"]"#,
        ),
        (
            "await env.db.query('CREATE TABLE s (n INTEGER) STRICT'); \
             return (await env.db.query('INSERT INTO s VALUES (?) RETURNING n', [-0])).raw[0]",
            "[0]",
        ),
        (
            "return (await env.db.query('SELECT CAST(? AS TEXT)', [2n ** 63n - 1n])).raw[0]",
            r#"["9223372036854775807"]"#,
        ),
        (
            "const [x] = (await env.db.query('SELECT ?', [new Uint8Array([0, 255])])).raw[0]; \
             return [x instanceof Uint8Array, ...x]",
            "[true,0,255]",
        ),
        (
            "return await env.db.query('SELECT 9007199254740992').catch((e) => e)",
            r#"{"code":"ERR_DB_INT_PRECISION"}"#,
        ),
        (
            "return await env.db.query('SELECT ?', [2n ** 63n]).catch((e) => e)",
            r#"{"code":"ERR_DB_QUERY"}"#,
        ),
        (
            "try { await env.db.query('SELEC 1') } catch (e) { return [e, e.message] }",
            r#"[{"code":"ERR_DB_QUERY","sqliteCode":"SQLITE_ERROR"},"near \"SELEC\": syntax error"]"#,
        ),
        (
            "await env.db.query('INSERT INTO t VALUES (1)'); \
             return await env.db.query('INSERT INTO t VALUES (1)').catch((e) => e.sqliteCode)",
            r#""SQLITE_CONSTRAINT_UNIQUE""#,
        ),
        (
            "return await env.db.query('/**/ begin').catch((e) => [e, e.message.slice(0, 6)])",
            r#"[{"code":"ERR_DB_BLOCKED"},"BEGIN,"]"#,
        ),
        // Refused on its way out, so it must not be there.
        (
            "const e = await env.db.query('INSERT INTO t VALUES (9007199254740993) RETURNING n')\
               .catch((e) => e.code); \
             return [e, (await env.db.query('SELECT count(*) FROM t')).raw[0][0]]",
            r#"["ERR_DB_INT_PRECISION",1]"#,
        ),
    ] {
        assert_eq!(host.json("p", body), expected, "{body}");
    }
}

/// Every way SQL has to ask for the time gives the frozen time of the run.
/// `localtime` reads the time zone in the locked process.
#[test]
fn sql_has_no_finer_clock_than_the_run() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    let out = host.json(
        "p",
        "const now = Date.now(), iso = new Date(now).toISOString(); \
         const seconds = iso.slice(0, 19).replace('T', ' '); \
         const ms = iso.slice(0, 23).replace('T', ' '); \
         const pad = (n) => String(n).padStart(2, '0'), d = new Date(now); \
         const local = [d.getHours(), d.getMinutes(), d.getSeconds()].map(pad).join(':'); \
         const wrong = []; \
         for (const [sql, expected] of [ \
           ['CURRENT_TIMESTAMP', seconds], ['CURRENT_DATE', seconds.slice(0, 10)], \
           ['CURRENT_TIME', seconds.slice(11)], ['datetime()', seconds], \
           [\"date('now')\", seconds.slice(0, 10)], [\"time('now')\", seconds.slice(11)], \
           [\"datetime('now', 'subsec')\", ms], ['unixepoch()', Math.floor(now / 1000)], \
           [\"round(unixepoch('subsec') * 1000)\", now], \
           [\"strftime('%Y-%m-%d %H:%M:%f', 'now')\", ms], \
           [\"round((julianday('now') - 2440587.5) * 86400000)\", now], \
           [\"time('now', 'localtime')\", local], \
         ]) { \
           const { raw, meta } = await env.db.query('SELECT ' + sql); \
           if (raw[0][0] !== expected) wrong.push([sql, raw[0][0], expected]); \
           if (!Number.isInteger(meta.durationMs)) wrong.push([sql, meta.durationMs]); \
         } \
         return wrong",
    );
    assert_eq!(out, "[]");
}

#[test]
fn customer_code_finds_no_ids_paths_or_owner_numbers() {
    let storage = Storage::start();
    let mut id = storage.create();
    // A number that means nothing else here.
    while id.owner < 97 {
        id = storage.claim(id);
    }
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    let mut said = host.json(
        "p",
        "const found = []; const seen = new Set(); \
         const walk = (path, x) => { \
           found.push(path + '=' + String(typeof x === 'symbol' ? '' : x)); \
           if (Object(x) !== x || seen.has(x) || x === Object.prototype) return; \
           seen.add(x); \
           for (const key of Reflect.ownKeys(x)) { \
             let value; try { value = x[key] } catch (e) { value = String(e) } \
             walk(path + '.' + String(key), value); \
           } \
         }; \
         walk('env', env); \
         for (const sql of ['SELECT 1', 'INSERT INTO t VALUES (1)', 'PRAGMA database_list', \
           'PRAGMA compile_options', 'SELECT * FROM pragma_vfs_list', 'SELECT * FROM sqlite_schema', \
           \"ATTACH '/etc/passwd' AS a\", \"VACUUM INTO '/tmp/x'\", 'SELECT * FROM nothing', \
           \"SELECT load_extension('x')\", 'nonsense', 'SELECT ?']) \
           walk(sql, await env.db.query(sql).then((r) => [r, r.rows], (e) => e)); \
         return found",
    );
    assert!(said.contains("env.db.query"), "{said}");
    // The storage program goes away under an open database, then comes back but
    // no longer knows this process.
    storage.kill();
    let failing = "return await env.db.query('INSERT INTO t VALUES (2)')\
                   .catch((e) => [String(e), e.stack, e])";
    said += &host.json("p", failing);
    let times = Times {
        wall: Some(500),
        ..Times::default()
    };
    let run = host.start("p", "return await env.db.query('SELECT 1')", times);
    said += &host.finish(run);
    storage.restart();
    let other = storage.claim(id);
    sandbox.attach(&storage, &[id]);
    said += &host.json("p", failing);
    assert!(said.contains("it has a new owner"), "{said}");
    assert_eq!(host.prepare("held", &code("return 1"), Some(id)), "");
    let taken = host.prepare("held", &code("return 1"), Some(other));
    assert!(taken.contains("another database"), "{taken}");
    said += &taken;

    let hex = |bytes: &[u8; 16]| format!("{:032x}", u128::from_be_bytes(*bytes));
    let hidden = [
        hex(&id.worker),
        hex(&id.store),
        "wrk_".into(),
        "sto_".into(),
        "iso4-env-db".into(),
        sandbox.storage_socket().display().to_string(),
    ];
    let log = sandbox.log();
    for hidden in &hidden {
        assert!(!said.contains(hidden), "{hidden} in {said}");
    }
    // The log names the path of `--socket` at the start.
    for hidden in &hidden[..4] {
        assert!(!log.contains(hidden), "{hidden} in {log}");
    }
    let numbers: Vec<&str> = said.split(|c: char| !c.is_ascii_digit()).collect();
    for owner in [id.owner, other.owner] {
        assert!(!numbers.contains(&&*owner.to_string()), "{owner} in {said}");
    }
}

#[test]
fn a_query_that_computes_is_on_the_run() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "return (await env.db.query('SELECT 1')).raw");
    let body = "const { raw } = await env.db.query(`WITH RECURSIVE c(n) AS \
        (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 1000000) SELECT max(n) FROM c`); \
        return raw";
    assert_eq!(host.json("p", body), "[[1000000]]");
    let times = Times {
        cpu: Some(20),
        ..Times::default()
    };
    let run = host.start("p", body, times);
    let answer = host.finish(run);
    assert!(answer.contains("ERR_CPU_TIMEOUT"), "{answer}");
}

/// Whatever SQLite does when a limit is reached, the run ends at that limit, at
/// once, and the next one finds the database as it was.
#[test]
fn a_limit_ends_the_sql_that_runs() {
    const ENDLESS: &str = "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c)";
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    for sql in [
        format!("{ENDLESS} SELECT max(n) FROM c"),
        format!("{ENDLESS} INSERT INTO t SELECT n FROM c"),
        // Most of its time SQLite asks for memory.
        format!("{ENDLESS} SELECT n FROM c ORDER BY hex(randomblob(500))"),
        format!("{ENDLESS} SELECT group_concat(n) FROM c"),
    ] {
        let body = format!(
            "try {{ await env.db.query(`{sql}`) }} catch (e) {{ return 'caught ' + e.code }}"
        );
        let cpu = Times {
            cpu: Some(50),
            ..Times::default()
        };
        let wall = Times {
            wall: Some(50),
            ..Times::default()
        };
        for (times, code) in [(cpu, "ERR_CPU_TIMEOUT"), (wall, "ERR_WALL_TIMEOUT")] {
            let started = Instant::now();
            let run = host.start("p", &body, times);
            let answer = host.finish(run);
            assert!(answer.contains(code), "{sql}: {answer}");
            let took = started.elapsed();
            assert!(took < Duration::from_secs(10), "{sql}: {took:?}");
        }
        let count = host.json(
            "p",
            "return (await env.db.query('SELECT count(*) FROM t')).raw",
        );
        assert_eq!(count, "[[0]]", "{sql}");
    }
}

#[test]
fn a_result_too_large_is_an_error_and_saves_nothing() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    // SQLite collects what a write returns, in its own memory.
    let out = host.json(
        "p",
        "await env.db.query('CREATE TABLE t (x)'); \
         const rows = (n) => `WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ${n})`; \
         const write = 'INSERT INTO t SELECT i FROM n RETURNING zeroblob(1000000)'; \
         const code = (sql) => env.db.query(sql).then(() => 'no error', (e) => e.code); \
         const codes = [await code(rows(100) + 'SELECT zeroblob(1000000) FROM n'), await code(rows(100) + write)]; \
         const held = new Uint8Array(100000000); \
         codes.push(await code(rows(40) + write)); \
         return [codes, held.length, (await env.db.query('SELECT count(*) FROM t')).raw[0][0]]",
    );
    let code = "ERR_DB_RESULT_TOO_LARGE";
    assert_eq!(
        out,
        format!(r#"[["{code}","ERR_DB_QUERY","{code}"],100000000,0]"#)
    );
}

/// The one that holds the database waits for a storage program that does not
/// move. Those behind it leave at their own limits, and others are not touched.
#[test]
fn a_waiting_copy_leaves_at_its_own_limit() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    for copy in ["holder", "waiter"] {
        host.program(copy, Some(id));
    }
    host.program("other", None);
    host.json("holder", "await env.db.query('CREATE TABLE t (x)')");
    // These have started before, so what follows is no start.
    let wait = "await env.db.query('SELECT 1')";
    let waiting = host.start("waiter", wait, Times::default());
    host.finish(waiting);
    host.json("other", "return 'free'");

    storage.signal(libc::SIGSTOP);
    let holder = host.start(
        "holder",
        "return (await env.db.query('INSERT INTO t VALUES (1)')).meta.changes",
        Times::default(),
    );
    std::thread::sleep(Duration::from_millis(200));
    let started = Instant::now();
    let limits = [600, 300].map(|wall| Times {
        wall: Some(wall),
        ..Times::default()
    });
    let waiters = limits.map(|times| host.start("waiter", wait, times));
    assert_eq!(host.json("other", "return 'free'"), r#""free""#);
    assert!(started.elapsed() < Duration::from_millis(300));
    for waiter in waiters {
        let answer = host.finish(waiter);
        assert!(answer.contains("ERR_WALL_TIMEOUT"), "{answer}");
    }
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(300), "{waited:?}");
    assert!(waited < Duration::from_secs(3), "{waited:?}");

    storage.signal(libc::SIGCONT);
    assert_eq!(json_in(&host.finish(holder)), "1");
    let count = host.json(
        "waiter",
        "return (await env.db.query('SELECT x FROM t')).raw",
    );
    assert_eq!(count, "[[1]]");
}

/// The times and the memory of a run come after its value, as raw bytes.
#[test]
fn a_value_ends_before_the_bytes_that_follow() {
    assert_eq!(
        json_in("\u{1}<<[1,\"a > b\"]>>\0\u{1}>>\0"),
        "[1,\"a > b\"]"
    );
}

/// SQL without an end.
const FOREVER: &str =
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT count(*) FROM c";

fn wall(ms: u32) -> Times {
    Times {
        wall: Some(ms),
        ..Times::default()
    }
}

/// More copies wait than there are threads. Another program does not notice, and
/// what they gave with the query is what it was then.
#[test]
fn a_run_in_the_line_holds_no_thread() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.program("other", None);
    host.json("p", "await env.db.query('CREATE TABLE t (copy, x)')");
    let bodies: Vec<String> = (0..12)
        .map(|copy| {
            format!(
                "const bytes = new Uint8Array([{copy}, 1]); const list = [{copy}, bytes]; \
                 const first = env.db.query('INSERT INTO t VALUES (?, ?)', list); \
                 bytes.fill(9); list.length = 0; \
                 const second = env.db.query('SELECT count(*) FROM t WHERE copy = {copy}'); \
                 return [(await second).raw[0][0], (await first).meta.changes]"
            )
        })
        .collect();
    // These have started before, so what follows is no start.
    for body in &bodies {
        host.json("p", body);
    }
    host.json("p", "await env.db.query('DELETE FROM t')");
    host.json("other", "return 'free'");

    let forever = format!("await env.db.query('{FOREVER}')");
    let holder = host.start("p", &forever, wall(4000));
    std::thread::sleep(Duration::from_millis(500));
    let started = Instant::now();
    let runs: Vec<u32> = bodies
        .iter()
        .map(|body| host.start("p", body, Times::default()))
        .collect();
    for _ in 0..20 {
        host.json("other", "return 'free'");
    }
    let took = started.elapsed();
    println!("20 calls of another program took {took:?}");
    assert!(took < Duration::from_millis(2500), "{took:?}");
    assert!(host.finish(holder).contains("ERR_WALL_TIMEOUT"));
    for run in runs {
        assert_eq!(json_in(&host.finish(run)), "[1,1]");
        let [wall, cpu] = host.took(run);
        assert!(wall > 300.0 && cpu < 200.0, "{wall} ms, {cpu} ms of CPU");
    }
    let wrong = "SELECT count(*) FROM t WHERE hex(x) <> printf('%02X01', copy)";
    let wrong = host.json(
        "p",
        &format!("return (await env.db.query(\"{wrong}\")).raw[0][0]"),
    );
    assert_eq!(wrong, "0");
}

/// However a run in the line ends, the one behind it gets the database.
#[test]
fn a_run_that_ends_in_the_line_holds_nobody_back() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    let insert = |x: &str| format!("env.db.query(\"INSERT INTO t VALUES ('{x}')\")");
    let aborted = format!("await {}", insert("aborted"));
    let late = format!("await {}", insert("late"));
    let after = format!(
        "waitUntil(new Promise((r) => setTimeout(r, 5)).then(() => {})); return 0",
        insert("after its result")
    );
    let spins = format!("{}; while (true) {{}}", insert("spins"));
    let last = format!("await {}; return 'saved'", insert("last"));
    let forever = format!("await env.db.query('{FOREVER}')");
    let holder = host.start("p", &forever, wall(4000));
    std::thread::sleep(Duration::from_millis(500));
    let grace = Times {
        grace: Some(200),
        ..Times::default()
    };
    let cpu = Times {
        cpu: Some(100),
        ..Times::default()
    };
    let aborted = host.start("p", &aborted, Times::default());
    let late = host.start("p", &late, wall(600));
    let after = host.start("p", &after, grace);
    let spins = host.start("p", &spins, cpu);
    let last = host.start("p", &last, Times::default());
    std::thread::sleep(Duration::from_millis(300));
    host.abort(aborted);
    for (run, code) in [
        (aborted, "ERR_ABORTED"),
        (late, "ERR_WALL_TIMEOUT"),
        (spins, "ERR_CPU_TIMEOUT"),
    ] {
        let answer = host.finish(run);
        assert!(answer.contains(code), "{answer}");
    }
    host.finish(after);
    host.report(after);
    assert!(host.finish(holder).contains("ERR_WALL_TIMEOUT"));
    assert_eq!(json_in(&host.finish(last)), r#""saved""#);
    let there = "return (await env.db.query('SELECT x FROM t')).raw";
    assert_eq!(host.json("p", there), r#"[["last"]]"#);
}

/// The line is always full. Whatever a run called before its code ended is there
/// once its caller has the answer, although the code did not wait for it.
#[test]
fn a_run_ends_after_the_queries_it_called() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    let insert = |x: &str| format!("env.db.query(\"INSERT INTO t VALUES ('{x}')\")");
    let there = |host: &mut database::Connection, x: &str| {
        let count = format!("SELECT count(*) FROM t WHERE x = '{x}'");
        let body = format!("return (await env.db.query(\"{count}\")).raw[0][0]");
        host.json("p", &body)
    };
    // What `code` wraps is asynchronous, these are not.
    let direct = |host: &mut database::Connection, name: &str, code: &str| {
        assert_eq!(host.prepare(name, code, Some(id)), "");
    };
    let returns = format!(
        "export function f() {{ {}; return '<<1>>' }}",
        insert("sync")
    );
    let throws = format!(
        "export function f() {{ {}; throw Error('own') }}",
        insert("sync throw")
    );
    direct(&mut host, "returns", &returns);
    direct(&mut host, "throws", &throws);
    let busy = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 20000) \
                SELECT count(*) FROM c";
    let busy = format!("for (let i = 0; i < 40; i++) await env.db.query('{busy}'); return 0");
    let others: Vec<u32> = (0..6)
        .map(|_| host.start("p", &busy, Times::default()))
        .collect();
    std::thread::sleep(Duration::from_millis(200));

    let timer = format!(
        "setTimeout(() => {{ {}; throw Error('own') }}, 1); await new Promise(() => {{}})",
        insert("timer")
    );
    for (x, body, error) in [
        ("async", format!("{}; return 1", insert("async")), false),
        (
            "three",
            format!("{0}; {0}; {0}; return 1", insert("three")),
            false,
        ),
        (
            "throw",
            format!("{}; throw Error('own')", insert("throw")),
            true,
        ),
        (
            "throw three",
            format!("{0}; {0}; {0}; throw Error('own')", insert("throw three")),
            true,
        ),
        ("timer", timer, true),
    ] {
        let run = host.start("p", &body, Times::default());
        let answer = host.finish(run);
        if error {
            assert!(answer.contains("own"), "{x}: {answer}");
        } else {
            assert_eq!(json_in(&answer), "1", "{x}");
        }
        assert_eq!(
            there(&mut host, x),
            if x.ends_with("three") { "3" } else { "1" },
            "{x}"
        );
    }
    for (prefix, x) in [("returns", "sync"), ("throws", "sync throw")] {
        let run = host.start_prefix(prefix, Times::default());
        let answer = host.finish(run);
        assert!(
            answer.contains(if x == "sync" { "<<1>>" } else { "own" }),
            "{answer}"
        );
        assert_eq!(there(&mut host, x), "1", "{x}");
    }

    // The result does not wait for what work after it calls, the end does.
    let work = format!(
        "waitUntil(new Promise((r) => setTimeout(r, 5)).then(() => {{ {} }})); return 1",
        insert("work")
    );
    let run = host.start("p", &work, Times::default());
    assert_eq!(json_in(&host.finish(run)), "1");
    host.report(run);
    assert_eq!(there(&mut host, "work"), "1");

    // Out of time in the line: the error of that, and no row.
    let holder = host.start("p", &format!("await env.db.query('{FOREVER}')"), wall(4000));
    std::thread::sleep(Duration::from_millis(1500));
    let late = host.start("p", &format!("{}; return 2", insert("late")), wall(100));
    let answer = host.finish(late);
    assert!(answer.contains("ERR_WALL_TIMEOUT"), "{answer}");
    host.finish(holder);
    assert_eq!(there(&mut host, "late"), "0");
    for run in others {
        assert_eq!(json_in(&host.finish(run)), "0");
    }
}

/// What a waiting query was given is memory of the sandbox.
#[test]
fn waiting_queries_count_as_memory() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('SELECT 1')");
    let forever = format!("await env.db.query('{FOREVER}')");
    let holder = host.start("p", &forever, wall(4000));
    std::thread::sleep(Duration::from_millis(500));
    let body = "const bytes = new Uint8Array(1 << 20); let refused = 0; \
        for (let i = 0; i < 1000; i++) env.db.query('SELECT ?', [bytes]).catch(() => refused++); \
        await null; await null; return refused";
    let started = Instant::now();
    let run = host.start("p", body, Times::default());
    let answer = host.finish(run);
    println!("ended after {:?}", started.elapsed());
    assert!(answer.contains("ERR_MEMORY_LIMIT"), "{answer}");
    host.finish(holder);
    println!("holder after {:?}", started.elapsed());
}

#[test]
fn a_new_storage_program_costs_one_failed_call() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    host.json("p", "await env.db.query('INSERT INTO t VALUES (1)')");
    storage.restart();
    sandbox.attach(&storage, &[id]);
    let insert = "return await env.db.query('INSERT INTO t VALUES (2)')\
                  .then((r) => r.meta.changes, (e) => [e.code, e.sqliteCode, e.message])";
    let failed = host.json("p", insert);
    assert!(
        failed.starts_with(r#"["ERR_DB_QUERY",null,"the database failed during the query: "#),
        "{failed}"
    );
    assert!(failed.contains("saved"), "{failed}");
    assert_eq!(host.json("p", insert), "1");
}

/// Copies wait, one after its result is out. Then a save has an unknown outcome:
/// none of them gives a result or writes any more, whatever became of the save.
/// With `Hang`, the run that saved is over long before that is known.
#[test]
fn an_unknown_save_ends_every_copy_of_the_program_and_no_other() {
    const WAIT: Duration = Duration::from_millis(5000);
    let wait = WAIT.as_millis();
    let count = "(await env.db.query('SELECT count(*) FROM t')).raw[0][0]";
    let ghost = format!("new Promise((r) => setTimeout(r, {wait})).then(() => env.db.query(\"INSERT INTO t VALUES ('ghost')\"))");
    // What a call does depends on how many its copy had before.
    let roles = format!(
        "const role = globalThis.calls = (globalThis.calls ?? 0) + 1; const seen = {count}; \
         if (role === 1) {{ waitUntil({ghost}); return 'early' }} \
         if (role === 2) {{ await {ghost}; return 'answered' }} \
         return await env.db.query(\"INSERT INTO t VALUES ('saved')\")\
           .then(() => 'saved', (e) => 'caught ' + e.code)"
    );
    let waiter = format!("const seen = {count}; await {ghost}; return 'answered'");
    let slow = format!("await new Promise((r) => setTimeout(r, {wait})); return {count}");
    let check = |fault: Fault, saved: u32| {
        let storage = Storage::start();
        let ids = [storage.create(), storage.create()];
        let sandbox = Sandbox::start(None);
        sandbox.attach(&storage, &ids);
        let mut host = sandbox.connect();
        host.program("p", Some(ids[0]));
        host.program("other", Some(ids[1]));
        for program in ["p", "other"] {
            host.json(program, "await env.db.query('CREATE TABLE t (x)')");
        }
        let default = Times::default();
        let early = host.start("p", &roles, default);
        assert_eq!(json_in(&host.finish(early)), r#""early""#);
        // A copy still in its turn gets no further call.
        std::thread::sleep(Duration::from_millis(300));
        let same_copy = host.start("p", &roles, default);
        let other_copy = host.start("p", &waiter, default);
        let other_program = host.start("other", &slow, default);
        std::thread::sleep(Duration::from_millis(500));

        storage.set_fault(fault, ids[0]);
        let started = Instant::now();
        let limit = if fault == Fault::Hang {
            wall(1000)
        } else {
            default
        };
        let saver = host.start("p", &roles, limit);
        let answer = host.finish(saver);
        println!("{fault:?}: the run ended after {:?}", started.elapsed());
        assert!(
            answer.contains("ERR_DB_OUTCOME_UNKNOWN"),
            "{fault:?}: {answer}"
        );
        let own = if fault == Fault::Hang {
            "the run reached a limit or was aborted while a save"
        } else {
            "a save to the database has an unknown outcome"
        };
        assert!(answer.contains(own), "{fault:?}: {answer}");
        if fault == Fault::Hang {
            // Only now is it clear that nobody will ever answer.
            storage.kill();
        }
        for run in [same_copy, other_copy] {
            let answer = host.finish(run);
            let text = "the run was stopped because a save of this program has an unknown outcome";
            assert!(answer.contains("ERR_DB_OUTCOME_UNKNOWN"), "{answer}");
            assert!(answer.contains(text), "{answer}");
        }
        let report = host.report(early);
        assert!(report.contains("ERR_DB_OUTCOME_UNKNOWN"), "{report}");
        let took = started.elapsed();
        assert!(
            took < WAIT - Duration::from_millis(1500),
            "{fault:?}: {took:?}"
        );

        if fault != Fault::Fail {
            storage.clear_fault();
            storage.restart();
            sandbox.attach(&storage, &ids);
            let answer = host.finish(other_program);
            // Its connection was to the killed program, but nothing was lost.
            assert!(!answer.contains("OUTCOME"), "{answer}");
        } else {
            assert_eq!(json_in(&host.finish(other_program)), "0");
        }
        // Whoever would still write would have done it by now.
        std::thread::sleep((WAIT + Duration::from_millis(300)).saturating_sub(started.elapsed()));
        assert_eq!(
            host.json("p", &format!("return {count}")),
            saved.to_string(),
            "{fault:?}"
        );
        // A call to the same code gets a fresh copy.
        let fresh = host.start("p", &roles, default);
        assert_eq!(json_in(&host.finish(fresh)), r#""early""#, "{fault:?}");
    };
    std::thread::scope(|scope| {
        for (fault, saved) in [
            (Fault::KillBefore, 0),
            (Fault::KillAfter, 1),
            (Fault::Fail, 1),
            (Fault::Hang, 1),
        ] {
            scope.spawn(move || check(fault, saved));
        }
    });
}

/// Neither a save that storage refused nor one that never got there does
/// anything to other copies, or to this one.
#[test]
fn a_save_that_is_surely_not_there_ends_no_copy() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    let body = "const calls = globalThis.calls = (globalThis.calls ?? 0) + 1; \
        return await env.db.query('INSERT INTO t VALUES (1)').then(() => [calls], (e) => [calls, e.code, e.message])";
    let waiting = host.start(
        "p",
        "await new Promise((r) => setTimeout(r, 1000)); return 'answered'",
        Times::default(),
    );
    assert_eq!(host.json("p", body), "[1]");
    storage.restart();
    sandbox.attach(&storage, &[id]);
    let sent = host.json("p", body);
    storage.claim(id);
    let refused = host.json("p", body);
    for (calls, answer) in [(2, sent), (3, refused)] {
        assert!(
            answer.starts_with(&format!("[{calls},\"ERR_DB_QUERY\"")),
            "{answer}"
        );
        assert!(
            answer.contains("nothing of the statement is saved")
                || answer.contains("could not be opened"),
            "{answer}"
        );
    }
    assert_eq!(json_in(&host.finish(waiting)), r#""answered""#);
}

/// An abort does not wait for the wall limit when storage hangs. Without a save
/// on its way nothing is unknown, so other copies stay.
#[test]
fn an_abort_ends_the_waiting_for_storage() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    let read = "await env.db.query('SELECT * FROM t')";
    let write = "await env.db.query('INSERT INTO t VALUES (1)')";
    let line = "/* in the line */ await env.db.query('SELECT 1')";
    host.json("p", line);
    let waiting = host.start(
        "p",
        "await new Promise((r) => setTimeout(r, 4000)); return 'answered'",
        Times::default(),
    );
    let abort = |host: &mut database::Connection, bodies: &[&str], codes: &[&str]| {
        let runs: Vec<u32> = bodies
            .iter()
            .map(|body| {
                let run = host.start("p", body, Times::default());
                std::thread::sleep(Duration::from_millis(400));
                run
            })
            .collect();
        // Whoever waits in the line goes first.
        for (run, code) in runs.into_iter().zip(codes).rev() {
            let aborted = Instant::now();
            host.abort(run);
            let answer = host.finish(run);
            let took = aborted.elapsed();
            println!("{code} {took:?} after the abort");
            assert!(answer.contains(code), "{answer}");
            assert!(took < Duration::from_secs(5), "{code}: {took:?}");
        }
    };
    // The next query has to open the database, so it hangs there.
    storage.restart();
    sandbox.attach(&storage, &[id]);
    host.json("p", &format!("{write}.catch(() => 0)"));
    storage.signal(libc::SIGSTOP);
    abort(&mut host, &[read, line], &["ERR_ABORTED", "ERR_ABORTED"]);
    storage.signal(libc::SIGCONT);
    assert_eq!(json_in(&host.finish(waiting)), r#""answered""#);

    // Opening flushes too.
    host.json("p", read);
    storage.set_fault(Fault::Hang, id);
    abort(
        &mut host,
        &[write, line],
        &["ERR_DB_OUTCOME_UNKNOWN", "ERR_ABORTED"],
    );
    storage.clear_fault();
    let count = host.json(
        "p",
        "return (await env.db.query('SELECT count(*) FROM t')).raw",
    );
    assert_eq!(count, "[[1]]");
}

/// The value is read on the thread of the connection, under the closed lock.
#[test]
fn an_env_that_cannot_take_db_is_refused_at_prepare() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    let code = code("return [Object.keys(env), env.a, typeof env.db]");
    // An empty `Headers` of this host; `connect` sends the token.
    let brand = iso4_core::wire::brand_key_for_token(&[0xAB; 16]);
    let mut headers = vec![0xFF, 0x0F, b'o', b'"', brand.len() as u8];
    headers.extend(brand.as_bytes());
    headers.extend(b"I\x02\"\x07headersA\x00$\x00\x00\"\x04body0{\x03");
    for (env, why) in [
        (&b"\xFF\x0Fo\"\x02db0{\x01"[..], "has its own 'db'"),
        (b"\xFF\x0FA\x00$\x00\x00", "must be a plain data object"),
        (&headers, "must be a plain data object"),
    ] {
        let refused = host.prepare_with_env("p", &code, Some(id), Some(env));
        assert!(refused.contains("ERR_RESERVED_NAME"), "{refused}");
        assert!(refused.contains(why), "{refused}");
    }
    let env = b"\xFF\x0Fo\"\x01aI\x02{\x01";
    assert_eq!(host.prepare_with_env("p", &code, Some(id), Some(env)), "");
    let run = host.start_prefix("p", Times::default());
    let answer = json_in(&host.finish(run));
    assert_eq!(answer, r#"[["a","db"],1,"object"]"#);
    if cfg!(target_os = "linux") {
        assert!(sandbox.log().contains("seccomp=on"), "{}", sandbox.log());
    }
}

#[test]
fn hanging_storage_costs_another_process_nothing() {
    let storage = Storage::start();
    let ids = [storage.create(), storage.create()];
    // Each has four threads for code.
    let sandboxes = [Sandbox::start(None), Sandbox::start(None)];
    let mut hosts = sandboxes.each_ref().map(Sandbox::connect);
    for ((sandbox, host), id) in sandboxes.iter().zip(&mut hosts).zip(ids) {
        sandbox.attach(&storage, &[id]);
        host.program("p", Some(id));
        host.json("p", "await env.db.query('CREATE TABLE t (x)'); return 0");
    }
    let [hanging, other] = &mut hosts;
    other.program("free", None);
    other.json("free", "return 'free'");
    let copies = ["c0", "c1", "c2", "c3"];
    let insert = "await env.db.query('INSERT INTO t VALUES (1)'); return 1";
    let read = "return (await env.db.query('SELECT count(*) AS n FROM t')).rows[0].n";
    for copy in copies {
        hanging.program(copy, Some(ids[0]));
        hanging.json(copy, read);
    }
    let wall = Times {
        wall: Some(6000),
        ..Times::default()
    };
    storage.set_fault(Fault::Hang, ids[0]);
    let mut runs = vec![hanging.start("c0", insert, wall)];
    std::thread::sleep(Duration::from_millis(500));
    runs.extend(
        copies[1..]
            .iter()
            .map(|copy| hanging.start(copy, read, wall)),
    );
    std::thread::sleep(Duration::from_millis(500));
    let since = Instant::now();
    other.json("free", "return 'free'");
    let free = since.elapsed();
    other.json("p", insert);
    let took = since.elapsed();
    println!("another process: {free:?} without a database, {took:?} with a save after it");
    assert!(took < Duration::from_secs(3), "{took:?}");
    // Only the first one has sent something.
    let codes = ["ERR_DB_OUTCOME_UNKNOWN"].into_iter();
    let codes = codes.chain(std::iter::repeat("ERR_WALL_TIMEOUT"));
    for (run, code) in runs.into_iter().zip(codes) {
        let answer = hanging.finish(run);
        assert!(answer.contains(code), "{answer}");
    }
    storage.clear_fault();
}

#[test]
fn sql_after_the_result_stops_at_the_grace_limit() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (x)'); return 0");
    let times = Times {
        cpu: Some(20_000),
        grace: Some(300),
        ..Times::default()
    };
    let rows = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c)";
    for sql in [
        format!("{rows} SELECT count(*) FROM c"),
        format!("INSERT INTO t {rows} SELECT count(*) FROM c"),
    ] {
        let body = format!(
            "waitUntil(new Promise((r) => setTimeout(r, 10)).then(() => env.db.query('{sql}'))); \
             return 1"
        );
        let run = host.start("p", &body, times);
        assert_eq!(json_in(&host.finish(run)), "1");
        let since = Instant::now();
        let report = host.report(run);
        let took = since.elapsed();
        assert!(took < Duration::from_secs(10), "{sql}: {took:?} {report}");
        let count = "return (await env.db.query('SELECT count(*) AS n FROM t')).rows[0].n";
        assert_eq!(host.json("p", count), "0", "{sql}");
    }
}

#[test]
fn without_the_switch_there_is_no_database() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(Some(&[]));
    let mut host = sandbox.connect();
    let refused = host.prepare("p", &code("return 1"), Some(id));
    assert!(refused.contains("--storage-socket"), "{refused}");
    assert!(refused.contains("ERR_INTERNAL"), "{refused}");
    // The connection goes on, and code without a database sees nothing new.
    host.program("p", None);
    assert_eq!(host.json("p", "return typeof env"), r#""undefined""#);

    let sandbox = Sandbox::start(None);
    let mut host = sandbox.connect();
    host.program("p", None);
    assert_eq!(host.json("p", "return typeof env"), r#""undefined""#);
}

/// The answer to a save is held back. Nobody else reads or writes before it is
/// there, and the runs that wait or ended on the way cost no copy.
#[test]
fn a_save_closes_the_database_until_its_answer() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.program("free", None);
    host.json("free", "return 0");
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    let count = "return (await env.db.query('SELECT count(*) FROM t')).raw[0][0]";
    host.json("p", count);
    // It ends like the others if its copy is thrown away.
    let alive = host.start(
        "p",
        "await new Promise((r) => setTimeout(r, 8000)); return 'alive'",
        Times::default(),
    );
    let insert = "env.db.query('INSERT INTO t VALUES (1)')";
    let unknown = "the run reached a limit or was aborted while a save";
    let cpu = Times {
        cpu: Some(100),
        ..Times::default()
    };
    let work =
        format!("waitUntil(new Promise((r) => setTimeout(r, 5)).then(() => {insert})); return 0");
    let grace = Times {
        grace: Some(500),
        ..Times::default()
    };
    // What a run does, its limits, and what is in its answer: at once with a
    // code for a run that ends before the answer of storage, else after it.
    for (rows, (body, times, abort, text, at_once)) in [
        (format!("await {insert}"), wall(700), false, unknown, true),
        (
            format!("{insert}; return 0"),
            wall(700),
            false,
            unknown,
            true,
        ),
        (
            format!("await {insert}"),
            Times::default(),
            true,
            unknown,
            true,
        ),
        (
            format!("{insert}; while (true) {{}}"),
            cpu,
            false,
            unknown,
            true,
        ),
        (work, grace, false, "<<0>>", true),
        (
            format!("return (await {insert}).meta.changes"),
            Times::default(),
            false,
            "<<1>>",
            false,
        ),
        (
            format!("{insert}; return 'late'"),
            Times::default(),
            false,
            "late",
            false,
        ),
        (
            format!("{insert}; throw Error('own')"),
            Times::default(),
            false,
            "own",
            false,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        storage.set_fault(Fault::Hang, id);
        let started = Instant::now();
        let run = host.start("p", &body, times);
        std::thread::sleep(Duration::from_millis(200));
        let reader = host.start("p", count, Times::default());
        let waits = Instant::now();
        let late = host.start("p", count, wall(300));
        if abort {
            host.abort(run);
        }
        host.json("free", "return 0");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "a thread is held"
        );
        let early = at_once.then(|| host.finish(run));
        if times.grace.is_some() {
            let report = host.report(run);
            assert!(report.contains("ERR_DB_OUTCOME_UNKNOWN"), "{report}");
        }
        // It sent nothing.
        let answer = host.finish(late);
        assert!(answer.contains("ERR_WALL_TIMEOUT"), "{answer}");
        let held = waits.elapsed();
        storage.clear_fault();
        let answer = early.unwrap_or_else(|| host.finish(run));
        assert!(answer.contains(text), "{body}: {answer}");
        assert_eq!(
            json_in(&host.finish(reader)),
            (rows + 1).to_string(),
            "{body}"
        );
        let [wall, cpu] = host.took(reader);
        let waited = held.as_secs_f64() * 1000.0 - 100.0;
        assert!(
            wall > waited && cpu < 200.0,
            "{wall} ms, {cpu} ms of CPU, {waited}"
        );
        if !at_once && text.starts_with("<<") {
            assert!(host.took(run)[0] > waited, "{body}");
        }
    }
    assert_eq!(json_in(&host.finish(alive)), r#""alive""#);
}

/// Whoever waits behind a save that storage refuses sees what is really there.
#[test]
fn a_refused_save_is_seen_by_nobody() {
    let storage = Storage::start();
    let id = storage.create();
    let sandboxes = [Sandbox::start(None), Sandbox::start(None)];
    let [behind, ahead] = &mut sandboxes.each_ref().map(|sandbox| {
        sandbox.attach(&storage, &[id]);
        let mut host = sandbox.connect();
        host.program("p", Some(id));
        host
    });
    let read = "return (await env.db.query('SELECT x FROM t')).raw";
    behind.json("p", "await env.db.query('CREATE TABLE t (x)')");
    behind.json("p", read);
    ahead.json("p", "await env.db.query('INSERT INTO t VALUES (1)')");
    storage.signal(libc::SIGSTOP);
    let refused = behind.start(
        "p",
        "return await env.db.query('INSERT INTO t VALUES (2)').catch((e) => [e.code, e.message])",
        Times::default(),
    );
    std::thread::sleep(Duration::from_millis(400));
    let reader = behind.start("p", read, Times::default());
    std::thread::sleep(Duration::from_millis(600));
    storage.signal(libc::SIGCONT);
    let answer = json_in(&behind.finish(refused));
    assert!(answer.starts_with(r#"["ERR_DB_QUERY""#), "{answer}");
    assert!(
        answer.contains("nothing of the statement is saved"),
        "{answer}"
    );
    assert_eq!(json_in(&behind.finish(reader)), "[[1]]");
    assert!(behind.took(reader)[0] > 300.0, "it waited");
}

/// Names of the threads that wait for saves.
#[cfg(target_os = "linux")]
fn save_threads(sandbox: &Sandbox) -> usize {
    std::fs::read_dir(format!("/proc/{}/task", sandbox.pid()))
        .unwrap()
        .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
        .filter(|name| name.trim() == "db-save")
        .count()
}

/// The kernel gives the process no more threads.
#[cfg(target_os = "linux")]
#[test]
fn without_a_thread_for_the_save_nothing_is_sent() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    let read = "return (await env.db.query('SELECT count(*) FROM sqlite_schema')).raw[0][0]";
    host.json("p", read);
    // SAFETY: takes no argument.
    if unsafe { libc::geteuid() } == 0 {
        println!("skipped: the limit does not hold for root");
        return;
    }
    let mut before = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let pid = sandbox.pid() as i32;
    let limit = |new: *const libc::rlimit, old: *mut libc::rlimit| {
        // SAFETY: a child of this process, and pointers that are null or valid.
        let done = unsafe { libc::prlimit(pid, libc::RLIMIT_NPROC, new, old) };
        assert_eq!(done, 0);
    };
    limit(std::ptr::null(), &raw mut before);
    let none = libc::rlimit {
        rlim_cur: 1,
        ..before
    };
    limit(&raw const none, std::ptr::null_mut());
    let create = "return await env.db.query('CREATE TABLE t (x)')\
        .then(() => 'saved', (e) => [e.code, e.message])";
    let refused = host.json("p", create);
    assert!(refused.starts_with(r#"["ERR_DB_QUERY""#), "{refused}");
    assert!(refused.contains("no thread could be started"), "{refused}");
    assert!(
        refused.contains("nothing of the statement is saved"),
        "{refused}"
    );
    assert_eq!(host.json("p", read), "0");
    limit(&raw const before, std::ptr::null_mut());
    assert_eq!(host.json("p", create), r#""saved""#);

    // The thread stays for a moment, and the next one works as well.
    assert_eq!(save_threads(&sandbox), 1);
    host.json("p", "await env.db.query('INSERT INTO t VALUES (1)')");
    assert_eq!(save_threads(&sandbox), 1);
    std::thread::sleep(Duration::from_millis(5000));
    assert_eq!(save_threads(&sandbox), 0);
    host.json("p", "await env.db.query('INSERT INTO t VALUES (2)')");
}

/// A run of `code`, whose export `f` is called as it is.
fn start_code(
    host: &mut database::Connection,
    id: iso4_types::DatabaseId,
    name: &str,
    code: &str,
    times: Times,
) -> u32 {
    assert_eq!(host.prepare(name, code, Some(id)), "");
    host.start_prefix(name, times)
}

/// The first byte of a report: how the work ended.
const SETTLED: char = '\0';
const TRUNCATED: char = '\u{1}';

/// Starts a save that ends with `Storage::clear_fault`.
fn hold_the_line(
    storage: &Storage,
    host: &mut database::Connection,
    id: iso4_types::DatabaseId,
) -> u32 {
    storage.set_fault(Fault::Hang, id);
    let held = host.start(
        "p",
        "await env.db.query('INSERT INTO t VALUES (0)')",
        Times::default(),
    );
    std::thread::sleep(Duration::from_millis(400));
    held
}

fn rows_of(host: &mut database::Connection, x: u32) -> String {
    let count = format!("SELECT count(*) FROM t WHERE x = {x}");
    host.json(
        "p",
        &format!("return (await env.db.query('{count}')).raw[0][0]"),
    )
}

/// The result is what it was when the code ended, and reading it is still code of
/// the run.
#[test]
fn a_result_is_taken_before_the_run_waits() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    let insert = |x: u32| format!("env.db.query('INSERT INTO t VALUES ({x})')");
    let getter = |x: u32| format!("{{ get x() {{ {}; return '<<1>>' }} }}", insert(x));
    let changed = |x: u32| {
        format!(
            "const out = {{ x: '<<1>>' }}; {}.then(() => {{ out.x = '<<2>>' }}); return out",
            insert(x)
        )
    };
    let held = hold_the_line(&storage, &mut host, id);
    let runs = [
        (
            "a",
            format!("export function f() {{ return {} }}", getter(1)),
        ),
        (
            "b",
            format!("export async function f() {{ return {} }}", getter(2)),
        ),
        ("c", format!("export function f() {{ {} }}", changed(3))),
        (
            "d",
            format!("export async function f() {{ {} }}", changed(4)),
        ),
    ]
    .map(|(name, code)| start_code(&mut host, id, name, &code, Times::default()));
    std::thread::sleep(Duration::from_millis(400));
    storage.clear_fault();
    for (run, x) in runs.into_iter().zip(1..) {
        let answer = host.finish(run);
        assert_eq!(rows_of(&mut host, x), "1", "{x}");
        assert_eq!(json_in(&answer), "1", "{x}");
    }
    host.finish(held);
}

/// An error in the work after a result ends it, but not the queries it called.
#[test]
fn an_error_after_the_result_waits_for_the_queries() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    let throws = |x: u32| {
        format!(
            "setTimeout(() => {{ env.db.query('INSERT INTO t VALUES ({x})'); \
             setTimeout(() => env.db.query('INSERT INTO t VALUES (9)'), 1); \
             throw Error('own') }}, 5);"
        )
    };
    let works = format!(
        "export function f() {{ {} waitUntil(new Promise(() => {{}})); return '<<1>>' }}",
        throws(1)
    );
    let streams = format!(
        "export function f() {{ {} async function* g() {{ yield '<<1>>'; await new Promise(() => {{}}) }} \
         return new Response(g()) }}",
        throws(2)
    );
    let held = hold_the_line(&storage, &mut host, id);
    let runs = [("works", works), ("streams", streams)]
        .map(|(name, code)| start_code(&mut host, id, name, &code, Times::default()));
    for run in runs {
        host.finish(run);
    }
    std::thread::sleep(Duration::from_millis(400));
    storage.clear_fault();
    // Only a throw that ends open `waitUntil` work truncates it.
    for ((run, x), status) in runs.into_iter().zip(1..).zip([TRUNCATED, SETTLED]) {
        let report = host.report(run);
        assert!(report.contains("own"), "{x}: {report}");
        assert!(report.starts_with(status), "{x}: {report:?}");
        assert_eq!(rows_of(&mut host, x), "1", "{x}");
    }
    host.finish(held);
    assert_eq!(rows_of(&mut host, 9), "0", "a timer after the end");
}

/// The grace limit holds for the queries of open `waitUntil` work also while a body
/// streams.
#[test]
fn at_the_grace_limit_a_run_that_streams_leaves_the_line() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    let code = |x: u32| {
        format!(
            "const wait = (ms) => new Promise((r) => setTimeout(r, ms)); \
             export function f() {{ \
               waitUntil(wait(5).then(() => env.db.query('INSERT INTO t VALUES ({x})'))); \
               async function* g() {{ await wait(3000); yield 'x' }} \
               return new Response(g()) }}"
        )
    };
    let grace = Times {
        grace: Some(500),
        ..Times::default()
    };
    // In the line at the limit.
    let held = hold_the_line(&storage, &mut host, id);
    let run = start_code(&mut host, id, "line", &code(1), grace);
    host.finish(run);
    std::thread::sleep(Duration::from_millis(1200));
    storage.clear_fault();
    host.finish(held);
    let started = Instant::now();
    let report = host.report(run);
    assert!(started.elapsed() < Duration::from_secs(15), "it waited");
    assert!(report.starts_with(TRUNCATED), "{report:?}");
    assert!(!report.contains("ERR_DB"), "{report}");
    assert_eq!(rows_of(&mut host, 1), "0");

    // On its way at the limit, there at the end of the body.
    storage.set_fault(Fault::Hang, id);
    let run = start_code(&mut host, id, "saving", &code(2), grace);
    host.finish(run);
    std::thread::sleep(Duration::from_millis(1200));
    storage.clear_fault();
    let report = host.report(run);
    assert!(report.starts_with(TRUNCATED), "{report:?}");
    assert!(report.contains("ERR_DB_OUTCOME_UNKNOWN"), "{report}");
    assert_eq!(rows_of(&mut host, 2), "1");
}

/// The report names a save that is on its way at the grace limit. The end of the
/// body does not wait for it again, but for what the body called since.
#[test]
fn a_save_named_at_the_grace_limit_is_not_waited_for_again() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    let code = |x: u32, last: &str| {
        format!(
            "const wait = (ms) => new Promise((r) => setTimeout(r, ms)); \
             export function f() {{ \
               waitUntil(wait(5).then(() => env.db.query('INSERT INTO t VALUES ({x})'))); \
               async function* g() {{ await wait(1500); {last} yield 'x' }} \
               return new Response(g()) }}"
        )
    };
    let times = Times {
        grace: Some(500),
        wall: Some(12_000),
        ..Times::default()
    };
    storage.set_fault(Fault::Hang, id);
    let run = start_code(&mut host, id, "named", &code(1, ""), times);
    host.finish(run);
    let started = Instant::now();
    let report = host.report(run);
    assert!(started.elapsed() < Duration::from_secs(8), "it waited");
    assert!(report.starts_with(TRUNCATED), "{report:?}");
    assert!(report.contains("ERR_DB_OUTCOME_UNKNOWN"), "{report}");
    storage.clear_fault();
    assert_eq!(rows_of(&mut host, 1), "1");

    storage.set_fault(Fault::Hang, id);
    let last = "env.db.query('INSERT INTO t VALUES (3)');";
    let run = start_code(&mut host, id, "since", &code(2, last), times);
    host.finish(run);
    std::thread::sleep(Duration::from_millis(3000));
    storage.clear_fault();
    let report = host.report(run);
    assert!(report.contains("ERR_DB_OUTCOME_UNKNOWN"), "{report}");
    assert_eq!(rows_of(&mut host, 3), "1");
}

/// New work for `waitUntil` makes the run wait for the queries of that work too.
#[test]
fn a_query_of_work_that_a_query_started_counts() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    let code = "const wait = (ms) => new Promise((r) => setTimeout(r, ms)); \
                const insert = (x) => env.db.query(`INSERT INTO t VALUES (${x})`); \
                export function f() { \
                  waitUntil(wait(5).then(() => { \
                    insert(1).then(() => { waitUntil(wait(5).then(() => { insert(2) })) }) \
                  })); return 1 }";
    let held = hold_the_line(&storage, &mut host, id);
    let run = start_code(&mut host, id, "more work", code, Times::default());
    host.finish(run);
    std::thread::sleep(Duration::from_millis(600));
    // It stands behind the first query, so the second one has to wait, unless this
    // one is done by then.
    let insert = "await env.db.query('INSERT INTO t VALUES (3)')";
    let behind = host.start("p", insert, Times::default());
    std::thread::sleep(Duration::from_millis(600));
    storage.clear_fault();
    let report = host.report(run);
    assert!(report.starts_with(SETTLED), "{report:?}");
    host.finish(held);
    host.finish(behind);
    assert_eq!(rows_of(&mut host, 1), "1");
    assert_eq!(rows_of(&mut host, 2), "1");
}

/// How the work ended is decided before its queries are waited for. Only the time
/// limit of that wait changes it.
#[test]
fn what_ends_the_wait_for_queries_leaves_the_status() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    // The error ends the body.
    let code = |then: &str| {
        format!(
            "export function f() {{ \
               setTimeout(() => {{ env.db.query('INSERT INTO t VALUES (1)').then(() => {{ {then} }}); \
                 throw Error('own') }}, 5); \
               async function* g() {{ await new Promise(() => {{}}); yield 'x' }} \
               return new Response(g()) }}"
        )
    };
    let cpu = Times {
        cpu: Some(200),
        ..Times::default()
    };
    for (name, then, times, status) in [
        ("abort", "", Times::default(), SETTLED),
        ("cpu", "for (;;) {}", cpu, SETTLED),
        ("time", "", wall(2000), TRUNCATED),
    ] {
        storage.set_fault(Fault::Hang, id);
        let run = start_code(&mut host, id, name, &code(then), times);
        host.finish(run);
        std::thread::sleep(Duration::from_millis(800));
        match name {
            "abort" => host.abort(run),
            "cpu" => storage.clear_fault(),
            _ => {}
        }
        let report = host.report(run);
        storage.clear_fault();
        assert!(report.starts_with(status), "{name}: {report:?}");
        let unknown = report.contains("ERR_DB_OUTCOME_UNKNOWN");
        assert_eq!(unknown, name != "cpu", "{name}: {report}");
    }
}

/// The save of a body is on its way when the run is aborted. The report names it,
/// although no `waitUntil` work was open, and the row is there in the end.
#[test]
fn an_abort_of_a_body_names_its_unknown_save() {
    let storage = Storage::start();
    let id = storage.create();
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &[id]);
    let mut host = sandbox.connect();
    host.program("p", Some(id));
    host.json("p", "await env.db.query('CREATE TABLE t (x)')");
    let code = "export function f() { async function* g() { \
                await env.db.query('INSERT INTO t VALUES (1)'); yield 'x' } \
                return new Response(g()) }";
    storage.set_fault(Fault::Hang, id);
    let run = start_code(&mut host, id, "streams", code, Times::default());
    host.finish(run);
    std::thread::sleep(Duration::from_millis(400));
    host.abort(run);
    let report = host.report(run);
    storage.clear_fault();
    assert!(report.contains("ERR_DB_OUTCOME_UNKNOWN"), "{report}");
    assert_eq!(rows_of(&mut host, 1), "1");
}

/// Settling a promise runs a getter for `then`, which can call the next query
/// before the last one returned.
#[cfg(target_os = "linux")]
#[test]
fn queries_inside_each_other_hold_no_copies() {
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
            "const list = Array(32).fill(new Uint8Array(1 << 20)); let left = {depth}; \
             const sql = 'SELECT ' + list.map(() => 'length(?)').join('+'); \
             const next = () => {{ if (left > 0) {{ left--; env.db.query(sql, list) }} }}; \
             Object.defineProperty(Object.prototype, 'then', \
               {{ configurable: true, get() {{ next() }} }}); \
             next(); delete Object.prototype.then; return left"
        )
    };
    assert_eq!(host.json("p", &body(1)), "0");
    let one = most();
    assert_eq!(host.json("p", &body(8)), "0");
    let more = (most() - one) / 1024;
    assert!(more < 64, "{more} MB more");
}
