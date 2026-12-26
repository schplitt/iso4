//! `env.db` from customer code down to the files: the real sandbox process,
//! and the storage program in another one.

#![expect(clippy::unwrap_used, reason = "test helpers")]

mod common;
#[path = "common/database.rs"]
mod database;

use std::time::{Duration, Instant};

use database::{code, json_in, Sandbox, Storage, Times};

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
