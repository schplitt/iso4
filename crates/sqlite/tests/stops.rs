//! Stopping a statement: how fast, and what it leaves behind.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;
mod side;

use std::cell::Cell;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use common::{claim_and_open, count, exec, in_four_parts, Rng, TempDir};
use iso4_sqlite::{Counters, Database, Output, QueryError, Refused, Run, Statement, ValueRef};
use iso4_storage::Storage;
use rusqlite::types::Value;

/// How long a statement may run on after it was told to stop. SQLite without
/// optimisation takes several times as long.
const LATE: Duration = Duration::from_millis(if cfg!(debug_assertions) { 1000 } else { 100 });

/// The same for one function with very many large values.
const LATE_MANY: Duration = Duration::from_millis(if cfg!(debug_assertions) { 5000 } else { 1000 });

/// What 2 MB comes to with what SQLite adds to a row.
const LARGE: usize = 2_000_000;

/// What this thread has computed so far, so that other work on the machine does
/// not count; elsewhere than on Linux the time.
fn worked() -> Duration {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let nanos = std::fs::read_to_string("/proc/thread-self/schedstat")
        .ok()
        .and_then(|line| line.split(' ').next()?.parse().ok());
    nanos.map_or_else(
        || START.get_or_init(Instant::now).elapsed(),
        Duration::from_nanos,
    )
}

struct Nothing;

impl Output for Nothing {
    fn columns(&mut self, _: &mut dyn ExactSizeIterator<Item = &str>) -> Result<(), Refused> {
        Ok(())
    }

    fn row(&mut self, _: &mut dyn ExactSizeIterator<Item = ValueRef<'_>>) -> Result<(), Refused> {
        Ok(())
    }
}

fn run(
    db: &Database,
    sql: &str,
    params: &[ValueRef<'_>],
    stop: &dyn Fn() -> bool,
) -> Result<Counters, QueryError> {
    let of = Run {
        now_ms: 0,
        stop,
        last_rowid: &Cell::new(0),
    };
    db.query(&of, sql, params, &mut Nothing)
}

fn with_database(name: &str, test: impl FnOnce(&Database)) {
    let dir = TempDir::new(name);
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    let db = claim_and_open(&storage, worker, store).unwrap();
    // The tests run side by side, and the limit is one for the whole process.
    // SAFETY: takes a number.
    unsafe { rusqlite::ffi::sqlite3_hard_heap_limit64(0) };
    test(&db);
}

/// Runs the statement with a time limit; also how far past it that went.
fn limited(
    db: &Database,
    sql: &str,
    params: &[ValueRef<'_>],
    limit: Duration,
) -> (Result<Counters, QueryError>, Duration) {
    let end = Instant::now() + limit;
    let before = Cell::new(worked());
    let done = run(db, sql, params, &|| {
        let over = Instant::now() >= end;
        if !over {
            before.set(worked());
        }
        over
    });
    // The smaller one, as other work on the machine makes the time longer.
    let late = Instant::now().saturating_duration_since(end);
    (done, late.min(worked() - before.get()))
}

fn interrupted(done: &Result<Counters, QueryError>) -> bool {
    matches!(done, Err(QueryError::Failed { code, .. }) if *code == Some("SQLITE_INTERRUPT"))
}

#[test]
fn endless_and_large_sql_stops() {
    const ENDLESS: &str = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n)";
    with_database("stops-large", |db| {
        for sql in [
            "CREATE TABLE large (x)",
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 15)
             INSERT INTO large SELECT randomblob(1900000) FROM n",
            "CREATE TABLE many (a, b)",
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 30000)
             INSERT INTO many SELECT random(), randomblob(300) FROM n",
            "CREATE VIRTUAL TABLE words USING fts5(x)",
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 30000)
             INSERT INTO words SELECT iif(i % 2, 'aa bb', 'bb cc') FROM n",
            // A second part of the index, for `merge` and `optimize`.
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 30000)
             INSERT INTO words SELECT iif(i % 2, 'aa bb', 'bb cc') FROM n",
        ] {
            exec(db, sql).unwrap();
        }
        for sql in [
            format!("{ENDLESS} SELECT count(*) FROM n"),
            format!("{ENDLESS} INSERT INTO many SELECT i, i FROM n"),
            format!("{ENDLESS} SELECT i FROM n ORDER BY random()"),
            format!("{ENDLESS} SELECT group_concat(i) FROM n"),
            "SELECT count(*) FROM many x, many y, many z WHERE x.a + y.a = z.a".into(),
            "SELECT 1 FROM large ORDER BY x || ''".into(),
            "SELECT sum(length(hex(substr(p.x, 1, 900000)))) FROM large p, large q".into(),
            "UPDATE large SET x = randomblob(1900000)".into(),
            "CREATE INDEX i ON many (b, a)".into(),
            "CREATE TABLE copy AS SELECT * FROM large, many".into(),
            "DELETE FROM large".into(),
            // Larger than any cache, so it takes longer than the limit.
            "DROP TABLE large".into(),
            "VACUUM".into(),
            "PRAGMA integrity_check".into(),
            "INSERT INTO words (words) VALUES ('rebuild')".into(),
            "INSERT INTO words (words) VALUES ('optimize')".into(),
            "INSERT INTO words (words, rank) VALUES ('merge', -500)".into(),
            "INSERT INTO words (words) VALUES ('integrity-check')".into(),
            "SELECT count(*) FROM words WHERE words MATCH '\"aa cc\" OR (aa AND cc)'".into(),
            "SELECT highlight(words, 0, 'a', 'b') FROM words WHERE words MATCH 'b*' ORDER BY rank"
                .into(),
        ] {
            let (done, late) = limited(db, &sql, &[], Duration::from_millis(1));
            println!("{late:>12.3?} {:?} {:.60}", done.as_ref().err(), sql);
            assert!(interrupted(&done), "{sql}: {done:?}");
            assert!(late < LATE, "{late:?}: {sql}");
        }
        assert_eq!(count(db, "SELECT count(*) FROM many"), 30_000);
        assert_eq!(count(db, "SELECT count(*) FROM large"), 15);
        check(db);
    });
}

fn check(db: &Database) {
    let sound: String = db
        .run(|c| c.query_row("PRAGMA integrity_check", [], |r| r.get(0)))
        .unwrap();
    assert_eq!(sound, "ok");
}

/// Stops each statement when it asks for the first time, the second, and so on
/// until it gets through.
#[test]
fn a_stop_at_any_moment_leaves_nothing_half_done() {
    with_database("stops-moments", |db| {
        exec(
            db,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, x, y UNIQUE);
             CREATE INDEX t_x ON t (x);
             CREATE TABLE log (x, y);
             CREATE TRIGGER g AFTER UPDATE ON t BEGIN INSERT INTO log (x) VALUES (new.id); END;
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000)
             INSERT INTO t SELECT i, 0, randomblob(200) FROM n;",
        )
        .unwrap();
        let state = || {
            (
                count(db, "SELECT sum(x) + 10000000 * count(*) FROM t"),
                count(db, "SELECT count(*) FROM log"),
                count(db, "SELECT count(*) FROM sqlite_schema"),
            )
        };
        let mut stops = 0;
        for sql in [
            "UPDATE t SET x = x + 1",
            "UPDATE t SET x = x + 1, y = randomblob(200) RETURNING id",
            "INSERT INTO t (x, y) SELECT x, randomblob(200) FROM t",
            "DELETE FROM t WHERE id % 2",
            "CREATE INDEX t_xy ON t (y, x)",
            "ALTER TABLE log DROP COLUMN y",
            "VACUUM",
            "DELETE FROM log",
            "DROP TABLE t",
        ] {
            let mut moment = 0_u32;
            loop {
                let before = state();
                let left = Cell::new(moment);
                let stop = || left.replace(left.get().saturating_sub(1)) == 0;
                match run(db, sql, &[], &stop) {
                    Ok(_) => break,
                    done => assert!(interrupted(&done), "{sql} at {moment}: {done:?}"),
                }
                assert_eq!(state(), before, "{sql} at {moment}");
                if moment.is_multiple_of(16) {
                    check(db);
                }
                stops += 1;
                // Every early moment, and some of the many later ones.
                moment += 1 + moment / 8;
            }
            check(db);
        }
        println!("{stops} stops");
        assert!(stops > 100, "{stops}");
    });
}

/// The same for statements that are saved together.
#[test]
fn a_stop_takes_back_what_is_saved_together() {
    with_database("stops-together", |db| {
        let sql = [
            "INSERT INTO t SELECT i, randomblob(200) FROM n",
            "CREATE INDEX t_x ON t (x)",
            "UPDATE t SET x = randomblob(100) RETURNING id",
            "SELECT count(*) FROM t",
            "DROP TABLE n",
        ];
        let statements = sql.map(|sql| Statement { sql, params: &[] });
        let text = sql.join(";");
        let all = |of: &Run<'_>, batch: bool| {
            if batch {
                let done = db.batch_unsaved(of, &statements, &mut Nothing);
                done.map(|_| ()).map_err(|e| e.error)
            } else {
                db.exec_unsaved(of, &text)
            }
        };
        let fill = "CREATE TABLE t (id INTEGER PRIMARY KEY, x); CREATE TABLE n (i);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500)
             INSERT INTO main.n SELECT i FROM n;";
        exec(db, fill).unwrap();
        let state = || {
            (
                count(db, "SELECT count(*) FROM t"),
                count(db, "SELECT group_concat(name) = 't,n' FROM sqlite_schema"),
            )
        };
        for batch in [true, false] {
            let mut moment = 0_u32;
            loop {
                let left = Cell::new(moment);
                let of = Run {
                    now_ms: 0,
                    stop: &|| left.replace(left.get().saturating_sub(1)) == 0,
                    last_rowid: &Cell::new(0),
                };
                let done = all(&of, batch);
                if done.is_ok() {
                    break;
                }
                let stopped = matches!(&done, Err(QueryError::Failed { code, .. })
                    if *code == Some("SQLITE_INTERRUPT"));
                assert!(stopped, "at {moment}: {done:?}");
                assert!(!db.is_unsaved());
                assert_eq!(state(), (0, 1), "at {moment}");
                moment += 1 + moment / 16;
            }
            assert!(moment > 100, "{moment}");
            assert!(db.is_unsaved());
            db.save().unwrap();
            check(db);
            exec(db, "DROP TABLE t").unwrap();
            exec(db, fill).unwrap();
        }
    });
}

/// SQLite goes on without some of the memory it asks for. A stop must not get
/// lost there, least of all in a statement that is one long step.
#[test]
fn no_stop_gets_lost() {
    with_database("stops-lost", |db| {
        exec(
            db,
            "CREATE TABLE large (x);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3)
             INSERT INTO large SELECT randomblob(1900000) FROM n;
             CREATE TABLE many (a, b);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000)
             INSERT INTO many SELECT i, randomblob(300) FROM n;",
        )
        .unwrap();
        for sql in [
            "DELETE FROM large",
            "DROP TABLE large",
            "DROP TABLE many",
            "UPDATE many SET a = a + 1",
            "SELECT * FROM many ORDER BY b",
        ] {
            let at = |moment: u32| {
                let asked = Cell::new(0_u32);
                let stop = || asked.replace(asked.get() + 1) >= moment;
                db.run(|c| c.execute_batch("PRAGMA shrink_memory; BEGIN"))
                    .unwrap();
                let done = run(db, sql, &[], &stop);
                if !db.run(|c| Ok(c.is_autocommit())).unwrap() {
                    db.run(|c| c.execute_batch("ROLLBACK")).unwrap();
                }
                (done, asked.get())
            };
            let (done, all) = at(u32::MAX);
            assert!(done.is_ok(), "{sql}: {done:?}");
            let step = 1 + all as usize / 300;
            // The last few are asked when all is done.
            let lost: Vec<_> = (0..all.saturating_sub(10))
                .step_by(step)
                .filter(|moment| !interrupted(&at(*moment).0))
                .collect();
            println!("{sql}: asked {all} times, lost at {lost:?}");
            assert!(lost.is_empty(), "{sql}: {lost:?} of {all}");
        }
    });
}

/// Compares every function that was written again with SQLite's own.
#[test]
fn own_functions_give_what_sqlite_gives() {
    fn value(rng: &mut Rng) -> Value {
        const PARTS: [&[u8]; 28] = [
            b"a",
            b"b",
            b"ab",
            b"aab",
            b" ",
            b"4",
            b"41",
            b"fF",
            b"\0",
            "ü".as_bytes(),
            "€".as_bytes(),
            "😀".as_bytes(),
            b"\xff",
            b"\x80",
            b"\xc3",
            b"\xf0\x9f",
            b"A",
            b"%",
            b"_",
            b"*",
            b"?",
            b"[",
            b"]",
            b"^",
            b"-",
            b"[a-b]",
            b"\\",
            "Ü".as_bytes(),
        ];
        let bytes = |rng: &mut Rng| {
            let longest = if rng.below(4) == 0 { 40 } else { 4 };
            let kinds = 1 + rng.below(PARTS.len() as u64);
            (0..rng.below(longest))
                .flat_map(|_| PARTS[rng.below(kinds) as usize])
                .copied()
                .collect::<Vec<u8>>()
        };
        match rng.below(12) {
            0 => Value::Null,
            1 => Value::Integer(rng.next() as i64 >> rng.below(64)),
            2 => Value::Real(rng.next() as i64 as f64 / 1e15),
            3..=5 => Value::Blob(bytes(rng)),
            // Marks what is bound as text, which may be broken UTF-8.
            _ => Value::Blob([b"T", bytes(rng).as_slice()].concat()),
        }
    }
    with_database("stops-same", |db| {
        let theirs = rusqlite::Connection::open_in_memory().unwrap();
        let limit = rusqlite::ffi::SQLITE_LIMIT_LIKE_PATTERN_LENGTH;
        // SAFETY: the connection is open.
        unsafe { rusqlite::ffi::sqlite3_limit(theirs.handle(), limit, 50) };
        let mut rng = Rng::new();
        for (call, params) in [
            ("instr(?1, ?2)", 2),
            ("replace(?1, ?2, ?3)", 3),
            ("trim(?1)", 1),
            ("trim(?1, ?2)", 2),
            ("ltrim(?1)", 1),
            ("ltrim(?1, ?2)", 2),
            ("rtrim(?1)", 1),
            ("rtrim(?1, ?2)", 2),
            ("unhex(?1)", 1),
            ("unhex(?1, ?2)", 2),
            ("?1 LIKE ?2", 2),
            ("?1 LIKE ?2 ESCAPE ?3", 3),
            ("?1 GLOB ?2", 2),
        ] {
            let list: Vec<_> = (1..=params)
                .map(|i| format!("typeof(?{i}), quote(?{i})"))
                .collect();
            let sql = format!("SELECT {call} AS r, typeof({call}), {}", list.join(", "));
            let run = |statement: &mut rusqlite::Statement<'_>, values: &[Value]| {
                for (i, value) in values.iter().enumerate() {
                    let value = match value {
                        Value::Blob(b) if b.first() == Some(&b'T') => ValueRef::Text(&b[1..]),
                        value => value.into(),
                    };
                    statement.raw_bind_parameter(i + 1, value).unwrap();
                }
                let columns = statement.column_count();
                let mut rows = statement.raw_query();
                match rows.next() {
                    Ok(row) => (0..columns)
                        .map(|i| format!("{:?}", row.unwrap().get_ref(i).unwrap()))
                        .collect::<Vec<_>>(),
                    Err(error) => vec![error.to_string()],
                }
            };
            let mut theirs = theirs.prepare(&sql).unwrap();
            db.run(|c| {
                let mut ours = c.prepare(&sql)?;
                for _ in 0..20_000 {
                    let values: Vec<_> = (0..params).map(|_| value(&mut rng)).collect();
                    assert_eq!(
                        run(&mut ours, &values),
                        run(&mut theirs, &values),
                        "{call} {values:?}"
                    );
                }
                Ok(())
            })
            .unwrap();
        }
        // The largest result, and one that is too large.
        let long = "a".repeat(1_000_000);
        for (sql, fits) in [
            ("SELECT length(replace(?, 'a', 'bb'))", true),
            ("SELECT length(replace(?, 'a', 'bbb'))", false),
        ] {
            let done = limited(db, sql, &[ValueRef::Text(long.as_bytes())], LATE * 10).0;
            assert_eq!(done.is_ok(), fits, "{sql}: {done:?}");
        }
    });
}

/// Calls every function of the list with large values of many kinds.
#[test]
fn no_function_runs_on_after_a_stop() {
    const LIMIT: Duration = Duration::from_millis(2);
    const ARRAY: usize = 5;
    const PATH: usize = 11;
    const KEYS: usize = 6;
    const KEY: usize = 12;
    const PERCENT: usize = 9;
    in_four_parts(|part| {
        with_database(&format!("stops-functions{part}"), |db| {
            let list: Vec<(String, i32, String)> = db
                .run(|c| {
                    c.prepare(
                        "SELECT DISTINCT name, narg, type FROM pragma_function_list ORDER BY 1, 2",
                    )?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect()
                })
                .unwrap();
            assert!(list.len() > 100, "{}", list.len());

            let keys = |c: char| {
                let list: Vec<_> = (0..110_000).map(|i| format!("\"{c}{i}\":{i}")).collect();
                format!("{{{}}}", list.join(","))
            };
            let texts = [
                "a".repeat(LARGE),
                "b".repeat(LARGE / 2) + "a",
                "%a".repeat(20),
                "z".repeat(LARGE),
                "4".repeat(LARGE),
                format!("[{}1]", "1,".repeat(LARGE / 2 - 2)),
                keys('k'),
                keys('q'),
                format!("{}1{}", "[".repeat(900), "]".repeat(900)),
                "%J".repeat(80_000),
                "\\u0041".repeat(LARGE / 6),
                "$[999990]".into(),
                "$.k109999".into(),
            ];
            let mut values: Vec<_> = texts.iter().map(|t| ValueRef::Text(t.as_bytes())).collect();
            assert!(texts[ARRAY].starts_with("[1,") && texts[PATH].starts_with("$["));
            assert!(texts[KEYS].starts_with("{\"k") && texts[KEY].starts_with("$.k"));
            assert!(texts[PERCENT].starts_with("%J"));
            let blob = vec![0; LARGE];
            values.extend([
                ValueRef::Blob(&blob),
                ValueRef::Integer(1_900_000),
                ValueRef::Real(0.5),
            ]);

            let mut rng = Rng::new();
            let began = Instant::now();
            let mut worst = BTreeMap::new();
            let mut refused = Vec::new();
            for (name, takes, kind) in list.iter().skip(part).step_by(4) {
                // A negative number is how many it takes at least, less one.
                let counts = match *takes {
                    n if n >= 0 => vec![n as usize],
                    -1 => vec![1, 2, 3, 4, 127],
                    n => vec![(-n - 1).max(1) as usize, 4, 127],
                };
                for count in counts {
                    // The first, then two in turn: paths and values, for example.
                    let marks: Vec<_> = (0..count)
                        .map(|i| format!("?{}", if i < 3 { i + 1 } else { 3 - i % 2 }))
                        .collect();
                    let marks = marks.join(", ");
                    let over = if kind == "w" && !db_aggregate(name) {
                        " OVER ()"
                    } else {
                        ""
                    };
                    let sql = if ["->", "->>"].contains(&name.as_str()) {
                        format!("SELECT ?1 {name} ?2")
                    } else {
                        format!("SELECT \"{name}\"({marks}){over}")
                    };
                    let given = count.min(3);
                    let kinds = values.len();
                    // With more, first those that are slow, then any.
                    let patterns: Vec<[usize; 3]> = (0..kinds)
                        .flat_map(|v| [[v; 3], [ARRAY, PATH, v], [KEYS, KEY, v], [PERCENT, v, v]])
                        .collect();
                    let calls = if count <= 2 {
                        kinds.pow(count as u32)
                    } else {
                        patterns.len() + 20
                    };
                    for call in 0..calls {
                        let params: Vec<_> = (0..given)
                            .map(|i| match patterns.get(call) {
                                _ if count <= 2 => call / kinds.pow(i as u32) % kinds,
                                Some(pattern) => pattern[i],
                                None => rng.below(kinds as u64) as usize,
                            })
                            .map(|kind| values[kind])
                            .collect();
                        // From the last parameter on: the calls before it are not
                        // to end while the large values are handed over.
                        let (asked, from) = (Cell::new(0), Cell::new((Instant::now(), worked())));
                        let stop = || {
                            asked.set(asked.get() + 1);
                            if asked.get() <= params.len() {
                                from.set((Instant::now(), worked()));
                            }
                            from.get().0.elapsed() >= LIMIT
                        };
                        let done = run(db, &sql, &params, &stop);
                        let late = (worked() - from.get().1).saturating_sub(LIMIT);
                        match done {
                            Err(QueryError::Blocked(_)) => {
                                refused.push(name.clone());
                                break;
                            }
                            _ => {
                                let most = worst.entry(format!("{name}/{count}")).or_default();
                                let first: Vec<_> = params.iter().take(3).map(short).collect();
                                *most = (late, first).max(std::mem::take(most));
                            }
                        }
                    }
                }
            }
            refused.dedup();
            println!("refused: {refused:?} in {:?}", began.elapsed());
            let mut worst: Vec<_> = worst.into_iter().collect();
            worst.sort_by_key(|(_, (late, _))| std::cmp::Reverse(*late));
            for (name, (late, first)) in worst.iter().take(6) {
                println!("{late:>12.3?} {name} {first:?}");
            }
            for (name, (late, _)) in worst {
                let most = if name.ends_with("/127") {
                    LATE_MANY
                } else {
                    LATE
                };
                assert!(late < most, "{name}: {late:?}");
            }
        })
    });
}

/// The start of a value.
fn short(value: &ValueRef<'_>) -> String {
    match value {
        ValueRef::Text(text) => String::from_utf8_lossy(&text[..text.len().min(8)]).into_owned(),
        ValueRef::Blob(_) => "blob".into(),
        other => format!("{other:?}"),
    }
}

fn db_aggregate(name: &str) -> bool {
    [
        "avg",
        "count",
        "group_concat",
        "json_group_array",
        "json_group_object",
        "jsonb_group_array",
        "jsonb_group_object",
        "max",
        "min",
        "string_agg",
        "sum",
        "total",
    ]
    .contains(&name)
}

/// Slow functions in one row, or one slow function for many rows, take no
/// longer to stop than a single one.
#[test]
fn slow_functions_do_not_add_up() {
    with_database("stops-add-up", |db| {
        exec(
            db,
            "CREATE TABLE j (x, a, d);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 40)
             INSERT INTO j SELECT '[' || replace(hex(zeroblob(300000)), '00', '1,') || '1]',
               replace(hex(zeroblob(400000)), '0', 'a'), replace(hex(zeroblob(250000)), '0', '4')
             FROM n",
        )
        .unwrap();
        let paths = format!("json_extract(x{})", ",'$[299990]'".repeat(126));
        let array = format!("jsonb_array({})", vec!["x"; 127].join(","));
        let like = "a LIKE '%aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaab'";
        for (name, call, columns) in [
            ("json_extract", paths.as_str(), 40),
            ("jsonb_array", array.as_str(), 40),
            ("hex", "hex(substr(x, 1, 500000))", 90),
            ("LIKE", like, 90),
            ("number", "d + a", 90),
            (
                "glob",
                "a GLOB '*aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaab'",
                90,
            ),
        ] {
            let calls = |n| vec![call; n].join(", ");
            for (what, sql) in [
                ("one", format!("SELECT {} FROM j LIMIT 1", calls(1))),
                (
                    "one row",
                    format!("SELECT {} FROM j LIMIT 1", calls(columns)),
                ),
                ("many rows", format!("SELECT {} FROM j", calls(1))),
            ] {
                let end = Instant::now() + Duration::from_millis(5);
                let interrupter = db.interrupter();
                let before = worked();
                let done = std::thread::scope(|s| {
                    s.spawn(|| {
                        std::thread::sleep(Duration::from_millis(5));
                        interrupter.interrupt();
                    });
                    run(db, &sql, &[], &|| Instant::now() >= end)
                });
                let took = worked() - before;
                println!("{name:14} {what:10} {took:>10.3?} {}", done.is_ok());
                let most = if name.starts_with("json") {
                    LATE_MANY
                } else {
                    LATE
                };
                assert!(took < most, "{name}, {what}: {took:?}");
            }
        }
    });
}

/// A stop refuses the next memory SQLite asks for. That is no "out of memory"
/// for the caller, and nobody else in the process notices.
#[test]
fn a_stop_refuses_memory_to_its_own_statement_only() {
    const SORT: &str = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n
         WHERE i < 1000) SELECT i, randomblob(300) AS x FROM n ORDER BY x";
    let over = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        let others: Vec<_> = (0..3)
            .map(|i| {
                let over = &over;
                s.spawn(move || {
                    with_database(&format!("stops-other{i}"), |db| {
                        let mut runs = 0;
                        while !over.load(std::sync::atomic::Ordering::Relaxed) {
                            let done = run(db, SORT, &[], &|| false);
                            assert!(done.is_ok(), "{done:?}");
                            runs += 1;
                        }
                        assert!(runs > 0);
                    });
                })
            })
            .collect();
        with_database("stops-own", |stopped| {
            with_database("stops-next", |next| {
                for moment in (0..400_u32).step_by(3) {
                    let left = Cell::new(moment);
                    let stop = || left.replace(left.get().saturating_sub(1)) == 0;
                    let done = run(stopped, SORT, &[], &stop);
                    assert!(interrupted(&done), "{moment}: {done:?}");
                    // The same thread goes on, here and with another database.
                    for db in [stopped, next] {
                        let done = run(db, SORT, &[], &|| false);
                        assert!(done.is_ok(), "{moment}: {done:?}");
                    }
                }
            });
        });
        over.store(true, std::sync::atomic::Ordering::Relaxed);
        for other in others {
            other.join().unwrap();
        }
    });
}

/// A stop at the commit, and the interrupt for it, which comes from another
/// thread a moment later and so hits the rollback.
#[test]
fn an_interrupt_leaves_no_transaction_open() {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    with_database("stops-rollback", |db| {
        exec(db, "CREATE TABLE t (x)").unwrap();
        let (told, over) = (AtomicBool::new(false), AtomicBool::new(false));
        let interrupter = db.interrupter();
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut rng = Rng::new();
                while !over.load(Relaxed) {
                    if told.swap(false, Relaxed) {
                        (0..rng.below(300)).for_each(|_| std::hint::spin_loop());
                        interrupter.interrupt();
                    }
                }
            });
            let sql = "INSERT INTO t VALUES (1), (2), (3) RETURNING x";
            let asked = Cell::new(0_u32);
            let count = || {
                asked.set(asked.get() + 1);
                false
            };
            run(db, sql, &[], &count).unwrap();
            let all = asked.get();
            let (mut stopped, mut open) = (0, 0);
            for n in 0..30_000 {
                // The last moments are those of the commit.
                let left = Cell::new(all - 1 - n % 12);
                let stop = || {
                    let now = left.replace(left.get().saturating_sub(1)) == 0;
                    told.fetch_or(now, Relaxed);
                    now
                };
                if run(db, sql, &[], &stop).is_err() {
                    stopped += 1;
                    if !db.run(|c| Ok(c.is_autocommit())).unwrap() {
                        open += 1;
                        while db.run(|c| c.execute_batch("ROLLBACK")).is_err() {}
                    }
                }
            }
            over.store(true, Relaxed);
            println!("{stopped} stopped, {open} left open");
            assert!(stopped > 1000);
            assert_eq!(open, 0);
        });
    });
}

/// Refuses each single piece of memory that a function written again wants.
#[test]
fn own_functions_do_without_memory() {
    with_database("stops-refused", |db| {
        let long = "ab%".repeat(1000);
        let values = [
            ValueRef::Text(long.as_bytes()),
            ValueRef::Blob(b"b"),
            ValueRef::Real(0.5),
        ];
        for call in [
            "instr(?1, ?2)",
            "instr(?2, ?1)",
            "instr(?1, ?3)",
            "replace(?1, ?2, ?3)",
            "trim(?1, ?2)",
            "unhex(?1, ?2)",
            "?1 LIKE ?2 ESCAPE substr(?2, 1, 1)",
            "?1 GLOB ?2",
            "?3 LIKE ?2",
        ] {
            let sql = format!("SELECT {call}, ?1, ?2, ?3");
            let mut moment = 0_u32;
            loop {
                let left = Cell::new(moment);
                let stop = || left.replace(left.get().saturating_sub(1)) == 0;
                match run(db, &sql, &values, &stop) {
                    Ok(_) => break,
                    done => assert!(interrupted(&done), "{call} at {moment}: {done:?}"),
                }
                moment += 1;
            }
            assert!(moment > 3, "{call}: {moment}");
        }
    });
}

/// SQLite uses an index for its own LIKE and GLOB only: these queries read the
/// whole table here, and the ranges next to them do not.
#[test]
fn like_and_glob_use_no_index() {
    with_database("stops-plans", |db| {
        let theirs = rusqlite::Connection::open_in_memory().unwrap();
        let tables = "CREATE TABLE t (x TEXT, y TEXT COLLATE NOCASE);
             CREATE INDEX t_x ON t (x); CREATE INDEX t_y ON t (y);
             CREATE VIRTUAL TABLE f USING fts5(x, tokenize = 'trigram')";
        theirs.execute_batch(tables).unwrap();
        exec(db, tables).unwrap();
        let plan = |c: &rusqlite::Connection, test: &str| {
            let sql = format!("EXPLAIN QUERY PLAN SELECT rowid FROM {test}");
            c.query_row(&sql, [], |r| r.get::<_, String>(3))
        };
        for (test, own, sqlite) in [
            ("t WHERE x LIKE 'abc%'", "SCAN", "SCAN"),
            ("t WHERE y LIKE 'abc%'", "SCAN", "SEARCH"),
            ("t WHERE x GLOB 'abc*'", "SCAN", "SEARCH"),
            ("t WHERE x >= 'abc' AND x < 'abd'", "SEARCH", "SEARCH"),
            ("t WHERE y >= 'abc' AND y < 'abd'", "SEARCH", "SEARCH"),
            (
                "f WHERE x LIKE '%abc%'",
                "SCAN f VIRTUAL TABLE INDEX 0:L0",
                "SCAN f VIRTUAL TABLE INDEX 0:L0",
            ),
            (
                "f WHERE x GLOB '*abc*'",
                "SCAN f VIRTUAL TABLE INDEX 0:G0",
                "SCAN f VIRTUAL TABLE INDEX 0:G0",
            ),
        ] {
            let ours = db.run(|c| plan(c, test)).unwrap();
            let theirs = plan(&theirs, test).unwrap();
            println!("{test:34} own {ours:60} sqlite {theirs}");
            assert!(ours.starts_with(own), "{test}: {ours}");
            assert!(theirs.starts_with(sqlite), "{test}: {theirs}");
        }
    });
}

/// Prints what LIKE costs for many short rows, next to SQLite's own.
#[test]
#[ignore = "a measurement"]
fn like_next_to_sqlite() {
    const ROUNDS: usize = 40;
    let compare = |ours: &Database, theirs: &Database| {
        for db in [ours, theirs] {
            exec(
                db,
                "CREATE TABLE t (x);
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100000)
                 INSERT INTO t SELECT 'customer number ' || i || ' of the list' FROM n",
            )
            .unwrap();
        }
        // Registers SQLite's own LIKE again.
        exec(theirs, "PRAGMA case_sensitive_like = OFF").unwrap();
        for test in [
            "x LIKE 'customer%'",
            "x LIKE '%99%'",
            "x LIKE '%LIST'",
            "x LIKE '%number%of%'",
            "x LIKE 'c_stomer%' ESCAPE '!'",
            "x = 'customer'",
        ] {
            let sql = format!("SELECT count(*) FROM t WHERE {test}");
            let mut best = [Duration::MAX; 2];
            let mut found = [0; 2];
            for _ in 0..ROUNDS {
                for (i, db) in [ours, theirs].into_iter().enumerate() {
                    let start = Instant::now();
                    found[i] = count(db, &sql);
                    best[i] = best[i].min(start.elapsed());
                }
            }
            assert_eq!(found[0], found[1]);
            let ratio = best[0].as_secs_f64() / best[1].as_secs_f64();
            println!(
                "{test:32} own {:>9.2?} sqlite {:>9.2?} {ratio:.2}",
                best[0], best[1]
            );
        }
    };
    with_database("stops-cost", |ours| {
        with_database("stops-cost-own", |theirs| compare(ours, theirs));
    });
}
