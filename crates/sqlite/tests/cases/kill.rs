use side::{set_hook, Storage};

use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::Shutdown;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{claim_and_open, Rng, Rows, TempDir};
use iso4_storage::faults::{Answer, Op};
use iso4_storage::{StoreId, WorkerId};
use sha2::{Digest as _, Sha256};

/// So many kills at random moments have to hit a save: after the child said that its first
/// change on disk comes now, before it said that the save is confirmed.
const IN_SAVE: u32 = 100;
/// Most rounds to get there.
const MOST: u32 = 600;
/// After them, kills at one exact moment.
const EXACT: u32 = 3;
/// Longest wait for the next word of a child.
const SILENT: Duration = Duration::from_secs(120);
const ROWS: Rows = Rows { big: 1_000_000 };
const ENV: &str = "ISO4_STORAGE_KILL_TEST";

/// When the child is killed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kill {
    WhileOpening,
    WhileSaving,
    /// Once a save's record is flushed, before the next write to `pages`.
    BeforePages,
}

/// Not a test: the process that gets killed. Says when a save is about to change the
/// disk for the first time, and when it is confirmed.
#[test]
#[ignore = "started by the kill test"]
fn child() {
    let Ok(args) = std::env::var(ENV) else {
        return;
    };
    // The path comes last, it may hold any character.
    let parts = args.splitn(4, '\n').collect::<Vec<_>>();
    let [worker, store, waits, root] = parts.try_into().unwrap();
    // libtest can print a progress line to stdout in the middle of a save.
    let mut events = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned().unwrap());
    events.write_all(b"start\n").unwrap();
    iso4_storage::faults::use_small_sizes();
    let storage = Storage::open(Path::new(root)).unwrap();
    let db = claim_and_open(&storage, worker.parse().unwrap(), store.parse().unwrap()).unwrap();
    let last = common::count(&db, "SELECT ifnull(max(n), 0) FROM t");
    // The next row, until the hook sees its save.
    let next = Arc::new(Mutex::new(None));
    let (reached, waits) = (Arc::clone(&next), waits == "true");
    let mut hook = events.try_clone().unwrap();
    set_hook(Some(Box::new(move |op| {
        if let Some(n) = reached.lock().unwrap().take() {
            hook.write_all(format!("saving {n}\n").as_bytes()).unwrap();
        }
        if waits && matches!(op, Op::Write { path, .. } if path.ends_with("pages")) {
            hook.write_all(b"waiting\n").unwrap();
            // Only the parent holds the writer. If it disappears, nobody will kill us.
            assert_eq!(std::io::stdin().read_line(&mut String::new()).unwrap(), 0);
            std::process::exit(0);
        }
        Answer::Go
    })));
    // Until it is killed, or nobody reads what it says any more.
    for n in last + 1..=i64::MAX {
        *next.lock().unwrap() = Some(n);
        ROWS.insert(&db, n).unwrap();
        events.write_all(format!("saved {n}\n").as_bytes()).unwrap();
    }
}

fn empty_table(root: &Path) -> (WorkerId, StoreId) {
    let storage = Storage::open(root).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    ROWS.create(&claim_and_open(&storage, worker, store).unwrap())
        .unwrap();
    (worker, store)
}

#[test]
fn a_confirmed_save_survives_a_kill() {
    let dir = TempDir::new("kill");
    let mut rng = Rng::new();
    let (worker, store) = empty_table(&dir.0);
    let files = dir.0.join(format!("data/{worker}/{store}"));

    let mut row = 0;
    let (mut opening, mut torn, mut whole, mut behind, mut other) = (0, 0, 0, 0, 0);
    let (mut round, mut in_save, mut exact) = (0, 0, 0);
    while in_save < IN_SAVE || exact < EXACT {
        assert!(
            round < MOST,
            "{in_save} random kills in a save, {exact} exact ones"
        );
        let kill = if in_save == IN_SAVE {
            exact += 1;
            Kill::BeforePages
        } else if round % 10 == 0 {
            Kill::WhileOpening
        } else {
            Kill::WhileSaving
        };
        let told = kill_one(&dir.0, worker, store, kill, row, &mut rng);
        let confirmed = told.saved;
        let newest = newest_record(&files);

        let storage = Storage::open(&dir.0).unwrap();
        let db = claim_and_open(&storage, worker, store).unwrap();
        row = ROWS.check(&db).unwrap();
        assert!(
            row == confirmed || told.saving && row == confirmed + 1,
            "round {round}: row {row}, {told:?}"
        );
        if let Some(record) = &newest {
            let expected = record.row - i64::from(!record.whole);
            assert_eq!(row, expected, "round {round}: {record:?}");
        }
        if kill == Kill::BeforePages {
            let record = newest.as_ref().unwrap();
            let not_confirmed = record.row == confirmed + 1;
            assert!(record.whole && record.behind && not_confirmed, "{record:?}");
        }
        in_save += u32::from(kill == Kill::WhileSaving && told.saving);
        round += 1;
        match newest {
            _ if kill == Kill::BeforePages => {}
            _ if kill == Kill::WhileOpening => opening += 1,
            Some(record) if !record.whole => torn += 1,
            Some(record) if record.row > confirmed => {
                whole += 1;
                behind += u32::from(record.behind);
            }
            _ => other += 1,
        }
    }
    println!(
        "{round} kills, {EXACT} of them exact, {row} rows: {opening} aimed at the opening, \
         {in_save} at random during a save; of those aimed at a save {torn} left a \
         torn record, {whole} a whole one nobody had confirmed ({behind} of them before all pages were \
         written), {other} neither"
    );
}

/// Ends with the test, also when an assertion fails.
struct Running {
    child: Child,
    _sockets: ChildSockets,
    parent: UnixStream,
}

impl Drop for Running {
    fn drop(&mut self) {
        // Never signal a process group once its leader has been reaped.
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = ChildSockets::kill(&mut self.child);
        }
        let _ = self.child.wait();
    }
}

/// What a child said before it was killed.
#[derive(Debug)]
struct Told {
    /// The last row it confirmed; at first the one it must have found.
    saved: i64,
    /// Whether it said that the save of the next one changes the disk now.
    saving: bool,
}

impl Told {
    fn hear(&mut self, line: &str) {
        let (word, n) = line.split_once(' ').unwrap();
        assert_eq!(n.parse(), Ok(self.saved + 1), "{line} after {self:?}");
        match word {
            "saving" if !self.saving => self.saving = true,
            "saved" if self.saving => {
                self.saved += 1;
                self.saving = false;
            }
            _ => panic!("{line} after {self:?}"),
        }
    }
}

fn start(
    root: &Path,
    worker: WorkerId,
    store: StoreId,
    kill: Kill,
) -> (Running, impl Fn() -> Option<(Instant, String)>) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    let sockets = ChildSockets::new(&mut command, root);
    let (parent, events) = UnixStream::pair().unwrap();
    let child = command
        .process_group(0)
        .args(["child", "--exact", "--ignored", "--nocapture"])
        .env(
            ENV,
            format!(
                "{worker}\n{store}\n{}\n{}",
                kill == Kill::BeforePages,
                root.to_str().unwrap()
            ),
        )
        .stdin(OwnedFd::from(events))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    drop(command);
    let running = Running {
        parent,
        _sockets: sockets,
        child,
    };
    // Read by a thread, so that a child that hangs fails the test. It hands over
    // read errors, which must not look like the end, and when it read each line.
    let (say, said) = mpsc::channel();
    let lines = BufReader::new(running.parent.try_clone().unwrap()).lines();
    std::thread::spawn(move || {
        for line in lines {
            if say.send((Instant::now(), line)).is_err() {
                break;
            }
        }
    });
    let next = move || match said.recv_timeout(SILENT) {
        Ok((at, line)) => Some((at, line.unwrap())),
        Err(mpsc::RecvTimeoutError::Disconnected) => None,
        Err(e) => panic!("the child says nothing: {e}"),
    };
    (running, next)
}

#[test]
fn waiting_child_exits_when_parent_pipe_closes() {
    let dir = TempDir::new("parent");
    let (worker, store) = empty_table(&dir.0);
    let (mut running, next) = start(&dir.0, worker, store, Kill::BeforePages);
    let deadline = Instant::now() + SILENT;
    while next().unwrap().1 != "waiting" {
        assert!(Instant::now() < deadline, "child never waited");
    }
    assert!(running.child.try_wait().unwrap().is_none());
    running.parent.shutdown(Shutdown::Write).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(ended) = running.child.try_wait().unwrap() {
            assert!(ended.success(), "{ended}");
            break;
        }
        assert!(Instant::now() < deadline, "child stayed alive after EOF");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Starts a child on a table that ends with `row`, and kills it.
fn kill_one(
    root: &Path,
    worker: WorkerId,
    store: StoreId,
    kill: Kill,
    row: i64,
    rng: &mut Rng,
) -> Told {
    let (mut running, next) = start(root, worker, store, kill);
    let (mut came, line) = next().unwrap();
    assert_eq!(line, "start");

    let mut told = Told {
        saved: row,
        saving: false,
    };
    let wait = if kill == Kill::WhileOpening {
        Duration::from_micros(rng.below(10_000))
    } else if kill == Kill::BeforePages {
        loop {
            let line = next().unwrap().1;
            if line == "waiting" {
                break Duration::ZERO;
            }
            told.hear(&line);
        }
    } else {
        // After a few saves, a random moment of the next one, or shortly after:
        // rows of the same kind take about the same time.
        let mut took = [Duration::ZERO; 3];
        let saves = 4 + rng.below(6);
        let mut hear = || {
            let (at, line) = next().unwrap();
            told.hear(&line);
            at
        };
        came = hear();
        for i in 0..saves {
            let saved = hear();
            took[((row + 1 + i as i64) % 3) as usize] = saved - came;
            came = hear();
        }
        let of_next = took[((told.saved + 1) % 3) as usize];
        Duration::from_nanos(rng.below((of_next.as_nanos() as u64 * 5 / 4).max(1)))
    };
    while came.elapsed() < wait {
        std::hint::spin_loop();
    }
    ChildSockets::kill(&mut running.child).unwrap();
    // It did not end by itself before.
    let ended = running.child.wait().unwrap();
    assert_eq!(ended.signal(), Some(9), "{ended}");
    while let Some((_, line)) = next() {
        told.hear(&line);
    }
    told
}

#[derive(Debug)]
struct Record {
    /// The table is save 1, row n is save n + 1.
    row: i64,
    whole: bool,
    /// Whether one of its pages is not the same in `pages`.
    behind: bool,
}

/// The last save this finds in the newest round of the log; it may be torn.
fn newest_record(files: &Path) -> Option<Record> {
    const BLOCK: usize = iso4_storage::PAGE_SIZE;
    let log = fs::read(files.join("log")).unwrap();
    let pages = fs::read(files.join("pages")).unwrap();
    let u64_at = |at: usize| u64::from_le_bytes(log[at..at + 8].try_into().unwrap());
    let u32_at = |at: usize| u32::from_le_bytes(log[at..at + 4].try_into().unwrap()) as usize;
    assert_eq!(u32_at(0), 1, "this test reads format 1 of the log");
    let slot = [BLOCK, 2 * BLOCK]
        .into_iter()
        .max_by_key(|at| u64_at(*at))?;
    let salt = &log[slot + 20..slot + 36];

    let mut newest = None;
    let mut at = 4 * BLOCK;
    while at + BLOCK <= log.len() && log[at..at + 4] == *b"SAVE" && log[at + 44..at + 60] == *salt {
        let count = u32_at(at + 64);
        let row = u64_at(at + 28) as i64 - 1;
        let mut from = at + (100 + 4 * count).next_multiple_of(BLOCK);
        if log.len() < at + 100 + 4 * count {
            return Some(Record {
                row,
                whole: false,
                behind: false,
            });
        }
        let mut behind = false;
        for i in 0..count {
            let to = u32_at(at + 100 + 4 * i) * BLOCK;
            behind |= log.get(from..from + BLOCK) != pages.get(to..to + BLOCK);
            from += BLOCK;
        }
        // A mark has no pages.
        if count > 0 {
            // The checksum covers the whole record with zeros in its own place.
            let whole = log.get(at..from).is_some_and(|record| {
                let mut hash = Sha256::new();
                hash.update(&record[..68]);
                hash.update([0; 32]);
                hash.update(&record[100..]);
                hash.finalize()[..] == record[68..100]
            });
            newest = Some(Record { row, whole, behind });
        }
        at = from;
    }
    newest
}
