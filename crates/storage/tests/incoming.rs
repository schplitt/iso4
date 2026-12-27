//! Saves that arrive piece by piece, several at once, or not to their end.

#![expect(clippy::unwrap_used, reason = "test helpers")]

use std::fs;
use std::os::unix::fs::FileExt as _;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use iso4_storage::{
    Error, Incoming, Page, Refusal, SaveHead, Session, Storage, StoreId, WorkerId, PAGE_SIZE,
};

/// More than what is in memory at once.
const PAGES: u32 = 300;
/// The log's head and two slots, and what it may hold before it starts over.
const LOG: u64 = (3 + 1024) * PAGE_SIZE as u64;

struct Setup {
    root: PathBuf,
    storage: Storage,
    worker: WorkerId,
    store: StoreId,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A claimed store with one save of one page.
fn setup(name: &str) -> Setup {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("incoming-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let storage = Storage::open(&root).unwrap();
    let worker = storage.create_worker().unwrap();
    let store = storage.create_store(worker).unwrap();
    storage.claim(worker, store).unwrap();
    let s = Setup {
        root,
        storage,
        worker,
        store,
    };
    assert_eq!(save(&mut s.open(1), 1, 7, |_| ()).unwrap(), 1);
    s
}

impl Setup {
    fn open(&self, owner: u64) -> Session {
        self.storage
            .open_store(self.worker, self.store, owner)
            .unwrap()
    }

    fn log_len(&self) -> u64 {
        let path = format!("data/{}/{}/log", self.worker, self.store);
        fs::metadata(self.root.join(path)).unwrap().len()
    }
}

fn head(session: &Session, count: u32) -> SaveHead {
    SaveHead {
        store: session.store(),
        owner: session.owner(),
        last: session.last(),
        size: count,
        count,
    }
}

fn put(incoming: &mut Incoming<'_>, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        let space = incoming.space();
        let len = space.len().min(bytes.len());
        space[..len].copy_from_slice(&bytes[..len]);
        bytes = &bytes[len..];
        if incoming.filled(len).unwrap() {
            incoming.wait_turn().unwrap();
            incoming.write().unwrap();
        }
    }
}

/// Saves `count` pages filled with `fill`. Calls `between` after each step with
/// the number of bytes that are there.
fn save(
    session: &mut Session,
    count: u32,
    fill: u8,
    mut between: impl FnMut(usize),
) -> Result<u64, Error> {
    let head = head(session, count);
    let mut content: Vec<u8> = (1..=count).flat_map(u32::to_le_bytes).collect();
    content.resize(content.len() + count as usize * PAGE_SIZE, fill);
    let mut at = 0;
    let mut incoming = session.begin_save(head)?;
    loop {
        // Steps that fit neither numbers nor pages.
        let space = incoming.space();
        let len = space.len().min(5003);
        if len == 0 {
            return incoming.finish();
        }
        space[..len].copy_from_slice(&content[at..at + len]);
        at += len;
        if incoming.filled(len)? {
            incoming.wait_turn()?;
            incoming.write()?;
        }
        between(at);
    }
}

#[track_caller]
fn holds(session: &Session, count: u32, fill: u8) {
    assert_eq!(session.size(), count);
    let mut page: Page = [0; PAGE_SIZE];
    for no in 1..=count {
        session.read(no, &mut page).unwrap();
        assert!(page.iter().all(|b| *b == fill), "page {no}");
    }
}

const HALF: usize = PAGES as usize * PAGE_SIZE / 2;

#[test]
fn a_large_save_is_there_after_opening_again() {
    let s = setup("large");
    // The most page numbers that fit one block, one more, and into the second.
    for (i, count) in [999, 1000, 2024, PAGES].into_iter().enumerate() {
        let mut session = s.open(1);
        let fill = 10 + i as u8;
        assert_eq!(
            save(&mut session, count, fill, |_| ()).unwrap(),
            2 + i as u64
        );
        holds(&session, count, fill);
        drop(session);
        holds(&s.open(1), count, fill);
    }
}

#[test]
fn an_unfinished_save_never_happened_and_gives_its_room_back() {
    let s = setup("unfinished");
    let mut session = s.open(1);
    let before = s.log_len();
    let mut other = s.open(1);
    let mut incoming = other.begin_save(head(&session, PAGES)).unwrap();
    // All numbers and a good part of the pages, then the sender is gone.
    for no in 1..=PAGES {
        put(&mut incoming, &no.to_le_bytes());
    }
    put(&mut incoming, &vec![8; HALF]);
    assert!(s.log_len() > before + HALF as u64 / 2);
    drop(incoming);
    assert!(s.log_len() <= before);
    holds(&session, 1, 7);
    assert_eq!(save(&mut session, PAGES, 9, |_| ()).unwrap(), 2);
    holds(&session, PAGES, 9);
    // Also a finished one leaves no more than the log's usual size.
    assert!(s.log_len() <= LOG);
}

/// Runs a large save that stops half way until told to go on.
fn paused(
    session: &mut Session,
    fill: u8,
    half: &mpsc::Sender<()>,
    go_on: &mpsc::Receiver<()>,
) -> Result<u64, Error> {
    let mut told = false;
    save(session, PAGES, fill, |at| {
        if at > HALF && !told {
            told = true;
            half.send(()).unwrap();
            // Fails when the test has seen enough.
            let _ = go_on.recv();
        }
    })
}

#[test]
fn a_second_large_save_waits_for_the_first() {
    let s = setup("two");
    let (mut first, mut second) = (s.open(1), s.open(1));
    let (half, is_half) = mpsc::channel();
    let (go, go_on) = mpsc::channel();
    std::thread::scope(|scope| {
        let first = scope.spawn(move || {
            let saved = paused(&mut first, 8, &half, &go_on);
            (saved, first)
        });
        is_half.recv().unwrap();
        let second = scope.spawn(|| save(&mut second, PAGES, 9, |_| ()));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!second.is_finished());
        go.send(()).unwrap();
        let (saved, first) = first.join().unwrap();
        assert_eq!(saved.unwrap(), 2);
        let refused = second.join().unwrap().unwrap_err();
        assert!(matches!(
            refused,
            Error::Refused(Refusal::WrongLast {
                given: 1,
                current: 2
            })
        ));
        holds(&first, PAGES, 8);
    });
    holds(&s.open(1), PAGES, 8);
}

/// A small save is whole before it touches the log, so it waits for nobody.
#[test]
fn a_small_save_overtakes_a_large_one_that_is_on_its_way() {
    let s = setup("small");
    let (mut large, mut small) = (s.open(1), s.open(1));
    let (half, is_half) = mpsc::channel();
    let (go, go_on) = mpsc::channel();
    std::thread::scope(|scope| {
        let large = scope.spawn(move || paused(&mut large, 8, &half, &go_on));
        is_half.recv().unwrap();
        assert_eq!(save(&mut small, 1, 9, |_| ()).unwrap(), 2);
        go.send(()).unwrap();
        assert!(matches!(
            large.join().unwrap(),
            Err(Error::Refused(Refusal::WrongLast { .. }))
        ));
    });
    holds(&small, 1, 9);
    drop(small);
    holds(&s.open(1), 1, 9);
}

#[test]
fn a_claim_ends_a_save_of_the_old_owner_at_once() {
    let s = setup("claim");
    let mut old = s.open(1);
    let (half, is_half) = mpsc::channel();
    let (go, go_on) = mpsc::channel();
    std::thread::scope(|scope| {
        let old = scope.spawn(move || paused(&mut old, 8, &half, &go_on));
        is_half.recv().unwrap();
        assert_eq!(s.storage.claim(s.worker, s.store).unwrap(), 2);
        let mut new = s.open(2);
        // The old one is still half way and must not hold this one up.
        assert_eq!(save(&mut new, PAGES, 9, |_| ()).unwrap(), 2);
        go.send(()).unwrap();
        assert!(matches!(
            old.join().unwrap(),
            Err(Error::Refused(Refusal::OldOwner { .. }))
        ));
        holds(&new, PAGES, 9);
    });
    holds(&s.open(2), PAGES, 9);
}

/// What a crash leaves of an unfinished save: its pieces without the start.
#[test]
fn pieces_left_by_a_crash_are_no_save() {
    let s = setup("crash");
    let crashed = s.root.join("crashed");
    let mut session = s.open(1);
    let mut copied = false;
    let copy = |from: &std::path::Path| {
        let to = crashed.join(from.strip_prefix(&s.root).unwrap());
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::copy(from, to).unwrap();
    };
    let saved = save(&mut session, PAGES, 8, |at| {
        if at > HALF && !copied {
            copied = true;
            for name in ["owner", "pages", "log"] {
                copy(&s.root.join(format!("data/{}/{}/{name}", s.worker, s.store)));
            }
        }
    });
    assert_eq!(saved.unwrap(), 2);
    let storage = Storage::open(&crashed).unwrap();
    let mut session = storage.open_store(s.worker, s.store, 1).unwrap();
    assert_eq!(session.last(), 1);
    holds(&session, 1, 7);
    assert_eq!(save(&mut session, PAGES, 9, |_| ()).unwrap(), 2);
    drop(session);
    holds(&storage.open_store(s.worker, s.store, 1).unwrap(), PAGES, 9);
}

/// So large that its pages are copied at once, and slow enough for the disk to
/// damage what is there already.
#[test]
fn a_large_save_damaged_while_it_arrives_never_happened() {
    let start = 3 * PAGE_SIZE as u64;
    // A page number in the second block, and a byte of a page.
    for at in [start + 4096 + 4, start + 100 * 4096 + 5] {
        let s = setup("damaged");
        let mut session = s.open(1);
        let path = format!("data/{}/{}/log", s.worker, s.store);
        let log = fs::File::options()
            .read(true)
            .write(true)
            .open(s.root.join(path))
            .unwrap();
        let mut done = false;
        let saved = save(&mut session, 1100, 8, |there| {
            if there > 500 * PAGE_SIZE && !done {
                done = true;
                let mut byte = [0];
                log.read_exact_at(&mut byte, at).unwrap();
                log.write_all_at(&[byte[0] ^ 1], at).unwrap();
            }
        });
        assert!(matches!(saved, Err(Error::Io(_))), "{saved:?}");
        drop(session);
        let mut session = s.open(1);
        assert_eq!(session.last(), 1);
        holds(&session, 1, 7);
        assert_eq!(save(&mut session, 1100, 9, |_| ()).unwrap(), 2);
        holds(&session, 1100, 9);
    }
}

/// Every full piece has to be written before the save can end.
#[test]
fn a_save_with_a_piece_that_was_not_written_is_not_whole() {
    let s = setup("not-written");
    let mut session = s.open(1);
    for written in 0..2 {
        let head = head(&session, PAGES);
        let mut incoming = session.begin_save(head).unwrap();
        let mut full = 0;
        while full <= written {
            let space = incoming.space();
            // Page number 1 everywhere, which is valid.
            space
                .iter_mut()
                .zip([1, 0, 0, 0].into_iter().cycle())
                .for_each(|(to, from)| *to = from);
            let len = space.len();
            if incoming.filled(len).unwrap() {
                if full < written {
                    incoming.wait_turn().unwrap();
                    incoming.write().unwrap();
                }
                full += 1;
            }
        }
        assert!(incoming.space().is_empty());
        assert!(matches!(
            incoming.finish(),
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof
        ));
        holds(&session, 1, 7);
    }
    drop(session);
    holds(&s.open(1), 1, 7);
}

#[test]
fn more_bytes_than_there_is_space_for_are_refused() {
    let s = setup("too-many");
    let mut session = s.open(1);
    let head = head(&session, 2);
    let mut incoming = session.begin_save(head).unwrap();
    let refuses = |incoming: &mut Incoming<'_>| {
        let len = incoming.space().len();
        for len in [len + 1, usize::MAX] {
            assert!(matches!(
                incoming.filled(len),
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput
            ));
        }
    };
    // Among the numbers, among the pages, and at the end.
    refuses(&mut incoming);
    put(&mut incoming, &[1, 0, 0, 0, 2, 0, 0, 0]);
    refuses(&mut incoming);
    put(&mut incoming, &[8; 2 * PAGE_SIZE]);
    refuses(&mut incoming);
    assert_eq!(incoming.finish().unwrap(), 2);
    holds(&session, 2, 8);
}

#[test]
fn a_piece_is_not_written_before_it_is_full_or_before_its_turn() {
    let s = setup("early");
    let (mut first, mut second) = (s.open(1), s.open(1));
    let (one, two) = (head(&first, PAGES), head(&second, PAGES));
    let numbers: Vec<u8> = (1..=PAGES).flat_map(u32::to_le_bytes).collect();
    let mut ahead = first.begin_save(one).unwrap();
    assert!(matches!(ahead.write(), Err(Error::Io(_))));
    put(&mut ahead, &numbers);
    put(&mut ahead, &[8; 100 * PAGE_SIZE]);
    std::thread::scope(|scope| {
        let behind = scope.spawn(|| {
            let mut behind = second.begin_save(two).unwrap();
            let mut content = numbers.clone();
            content.resize(content.len() + PAGES as usize * PAGE_SIZE, 9);
            let mut content = &content[..];
            while !content.is_empty() {
                let space = behind.space();
                let len = space.len();
                space.copy_from_slice(&content[..len]);
                content = &content[len..];
                if behind.filled(len).unwrap() {
                    behind.write().unwrap();
                }
            }
            behind.finish().unwrap()
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!behind.is_finished());
        drop(ahead);
        assert_eq!(behind.join().unwrap(), 2);
    });
    drop((first, second));
    holds(&s.open(1), PAGES, 9);
}

/// Only with the feature `faults`, which a build of the whole workspace has.
#[cfg(feature = "faults")]
mod faults {
    use iso4_storage::faults::{set_hook, Answer, Op};

    use super::*;

    #[test]
    fn a_piece_can_be_written_again_after_an_error() {
        let s = setup("again");
        for (i, answer) in [Answer::Fail, Answer::Half].into_iter().enumerate() {
            let mut session = s.open(1);
            let fill = 8 + i as u8;
            let mut content: Vec<u8> = (1..=PAGES).flat_map(u32::to_le_bytes).collect();
            content.resize(content.len() + PAGES as usize * PAGE_SIZE, fill);
            let mut content = &content[..];
            let head = head(&session, PAGES);
            let mut incoming = session.begin_save(head).unwrap();
            let mut failed = 0;
            while !content.is_empty() {
                let space = incoming.space();
                let len = space.len();
                space.copy_from_slice(&content[..len]);
                content = &content[len..];
                if incoming.filled(len).unwrap() {
                    incoming.wait_turn().unwrap();
                    set_hook(Some(Box::new(move |_| answer)));
                    assert!(matches!(incoming.write(), Err(Error::Io(_))));
                    set_hook(None);
                    incoming.write().unwrap();
                    failed += 1;
                }
            }
            assert!(failed > 1);
            assert_eq!(incoming.finish().unwrap(), 2 + i as u64);
            holds(&session, PAGES, fill);
            drop(session);
            holds(&s.open(1), PAGES, fill);
        }
    }

    #[test]
    fn a_failed_flush_of_the_pieces_gives_their_room_back_at_once() {
        let s = setup("flush");
        let mut session = s.open(1);
        let before = s.log_len();
        set_hook(Some(Box::new(|op| match op {
            Op::Flush(_) => Answer::Fail,
            _ => Answer::Go,
        })));
        // More than what is written before the first flush.
        let mut most = 0;
        let saved = save(&mut session, 1100, 8, |_| most = most.max(s.log_len()));
        set_hook(None);
        assert!(matches!(saved, Err(Error::Io(_))));
        assert!(most > before + 1000 * PAGE_SIZE as u64 / 2);
        assert!(s.log_len() <= before);
        drop(session);
        holds(&s.open(1), 1, 7);
    }
}
