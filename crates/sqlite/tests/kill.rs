//! Kills a process while it saves. That shows what a killed process leaves
//! behind; a power loss is `power.rs`.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

use std::fs;
use std::io::{BufRead as _, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{claim_and_open, Rng, Rows, TempDir};
use iso4_storage::{Storage, StoreId, WorkerId};

const ROUNDS: u32 = 120;
const ROWS: Rows = Rows { big: 1_000_000 };
const ENV: &str = "ISO4_STORAGE_KILL_TEST";

/// Not a test: the process that gets killed. Says before and after each save.
#[test]
#[ignore = "started by the kill test"]
fn child() {
    let Ok(args) = std::env::var(ENV) else {
        return;
    };
    let [root, worker, store] = args.split('\n').collect::<Vec<_>>().try_into().unwrap();
    println!("\nstart");
    let storage = Storage::open(Path::new(root)).unwrap();
    let db = claim_and_open(&storage, worker.parse().unwrap(), store.parse().unwrap()).unwrap();
    let last = common::count(&db, "SELECT ifnull(max(n), 0) FROM t");
    for n in last + 1..last + 1000 {
        ROWS.insert_and(&db, n, || println!("saving {n}")).unwrap();
        println!("saved {n}");
    }
}

#[test]
fn a_confirmed_save_survives_a_kill() {
    let dir = TempDir::new("kill");
    let mut rng = Rng::new();
    let storage = Storage::open(&dir.0).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    ROWS.create(&claim_and_open(&storage, worker, store).unwrap())
        .unwrap();
    drop(storage);
    let files = dir.0.join(format!("data/{worker}/{store}"));

    let mut confirmed = 0;
    let (mut opening, mut torn, mut whole, mut behind, mut between) = (0, 0, 0, 0, 0);
    for round in 0..ROUNDS {
        let killed_while_opening = round % 10 == 0;
        let last = kill_one(&dir.0, worker, store, killed_while_opening, &mut rng);
        confirmed = last.unwrap_or(confirmed);
        let newest = newest_record(&files);

        let storage = Storage::open(&dir.0).unwrap();
        let db = claim_and_open(&storage, worker, store).unwrap();
        let row = ROWS.check(&db).unwrap();
        assert!(
            row == confirmed || row == confirmed + 1,
            "round {round}: row {row}, confirmed {confirmed}"
        );
        // The table is save 1, row n is save n + 1.
        let row_of_record = newest.map(|(number, _)| number as i64 - 1);
        match row_of_record {
            _ if killed_while_opening => opening += 1,
            Some(n) if n > row => torn += 1,
            Some(n) if n > confirmed => {
                whole += 1;
                behind += u32::from(newest.is_some_and(|(_, behind)| behind));
            }
            _ => between += 1,
        }
        confirmed = row;
    }
    println!(
        "{ROUNDS} kills, {confirmed} rows: {opening} while opening, {torn} left a torn record, \
         {whole} a whole one nobody had confirmed ({behind} of them before all pages were \
         written), {between} between two saves or before a record was written"
    );
    assert!(behind > 0, "no kill left the pages behind the log");
}

/// Starts a child, kills it at a random moment and returns the last row it
/// confirmed.
fn kill_one(
    root: &Path,
    worker: WorkerId,
    store: StoreId,
    while_opening: bool,
    rng: &mut Rng,
) -> Option<i64> {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["child", "--exact", "--ignored", "--nocapture"])
        .env(ENV, format!("{}\n{worker}\n{store}", root.display()))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut next = || lines.next().map(Result::unwrap);
    while next().unwrap() != "start" {}

    let saved = |line: &str| line.strip_prefix("saved ").map(|n| n.parse().unwrap());
    let mut last = None;
    let wait = if while_opening {
        Duration::from_micros(rng.below(10_000))
    } else {
        // After a few saves, a random moment of the next one, or shortly after:
        // rows of the same kind take about the same time.
        let mut took = [Duration::ZERO; 3];
        let saves = 4 + rng.below(6);
        next().unwrap();
        for _ in 0..saves {
            let start = Instant::now();
            last = saved(&next().unwrap());
            let n: i64 = last.unwrap();
            took[(n % 3) as usize] = start.elapsed();
            next().unwrap();
        }
        let of_next = took[((last.unwrap() + 1) % 3) as usize];
        Duration::from_nanos(rng.below(of_next.as_nanos() as u64 * 5 / 4))
    };
    let start = Instant::now();
    while start.elapsed() < wait {
        std::hint::spin_loop();
    }
    child.kill().unwrap();
    child.wait().unwrap();
    while let Some(line) = next() {
        last = saved(&line).or(last);
    }
    last
}

/// The save number of the newest record in the log, whole or not, and whether
/// one of its pages is not in `pages` yet.
fn newest_record(files: &Path) -> Option<(u64, bool)> {
    const BLOCK: usize = iso4_storage::PAGE_SIZE;
    let log = fs::read(files.join("log")).unwrap();
    let pages = fs::read(files.join("pages")).unwrap();
    let u64_at = |at: usize| u64::from_le_bytes(log[at..at + 8].try_into().unwrap());
    let u32_at = |at: usize| u32::from_le_bytes(log[at..at + 4].try_into().unwrap()) as usize;
    let slot = [BLOCK, 2 * BLOCK]
        .into_iter()
        .max_by_key(|at| u64_at(*at))?;
    let salt = &log[slot + 20..slot + 36];

    let mut newest = None;
    let mut at = 3 * BLOCK;
    while at + BLOCK <= log.len() && log[at..at + 4] == *b"SAVE" && log[at + 44..at + 60] == *salt {
        let count = u32_at(at + 64);
        let mut from = at + (100 + 4 * count).next_multiple_of(BLOCK);
        let mut behind = false;
        for i in 0..count {
            let to = u32_at(at + 100 + 4 * i) * BLOCK;
            behind |= log.get(from..from + BLOCK) != pages.get(to..to + BLOCK);
            from += BLOCK;
        }
        newest = Some((u64_at(at + 28), behind));
        at = from;
    }
    newest
}
