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
/// The log's head, two slots and done sign, and what it may hold before it starts over.
const LOG: u64 = (4 + 1024) * PAGE_SIZE as u64;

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

fn put(incoming: &mut Incoming<'_>, bytes: &[u8]) {
    put_told(incoming, bytes, || ());
}

/// Calls `full` each time right before it waits for its turn.
fn put_told(incoming: &mut Incoming<'_>, mut bytes: &[u8], mut full: impl FnMut()) {
    while !bytes.is_empty() {
        let space = incoming.space();
        let len = space.len().min(bytes.len());
        space[..len].copy_from_slice(&bytes[..len]);
        bytes = &bytes[len..];
        if incoming.filled(len).unwrap() {
            full();
            incoming.wait_turn().unwrap();
            incoming.write().unwrap();
        }
    }
}

/// A save of all pages, each filled with `fill`.
fn whole(fill: u8) -> Vec<u8> {
    let mut content: Vec<u8> = (1..=PAGES).flat_map(u32::to_le_bytes).collect();
    content.resize(content.len() + PAGES as usize * PAGE_SIZE, fill);
    content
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

/// Its pieces take the place of saves that only the older slot would need.
#[test]
fn one_damaged_slot_costs_nothing_after_an_unfinished_save() {
    for given_up in [true, false] {
        for slot in [1, 2] {
            let s = setup("slot");
            // Opening repairs the one save and writes its mark.
            let mut session = s.open(1);
            let head = head(&session, PAGES);
            let mut incoming = session.begin_save(head).unwrap();
            for no in 1..=PAGES {
                put(&mut incoming, &no.to_le_bytes());
            }
            put(&mut incoming, &vec![8; HALF]);
            let path = s.root.join(format!("data/{}/{}/log", s.worker, s.store));
            let crashed = fs::read(&path).unwrap();
            drop(incoming);
            drop(session);
            let mut log = if given_up {
                fs::read(&path).unwrap()
            } else {
                crashed
            };
            log[slot * PAGE_SIZE + 5] ^= 1;
            fs::write(&path, log).unwrap();
            let session = s.open(1);
            assert_eq!(session.last(), 1);
            holds(&session, 1, 7);
        }
    }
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
    std::thread::scope(|scope| {
        let (go, go_on) = mpsc::channel();
        let first = scope.spawn(move || {
            let saved = paused(&mut first, 8, &half, &go_on);
            (saved, first)
        });
        is_half.recv().unwrap();
        let (full, is_full) = mpsc::channel();
        let (turn, has_turn) = mpsc::channel();
        let second = scope.spawn(move || {
            let head = head(&second, PAGES);
            let mut incoming = second.begin_save(head).unwrap();
            let content = whole(9);
            let mut content = &content[..];
            loop {
                let space = incoming.space();
                let len = space.len();
                space.copy_from_slice(&content[..len]);
                content = &content[len..];
                if incoming.filled(len).unwrap() {
                    full.send(()).unwrap();
                    let waited = incoming.wait_turn();
                    turn.send(()).unwrap();
                    return waited.unwrap_err();
                }
            }
        });
        is_full.recv().unwrap();
        has_turn
            .recv_timeout(Duration::from_millis(100))
            .unwrap_err();
        go.send(()).unwrap();
        let (saved, first) = first.join().unwrap();
        assert_eq!(saved.unwrap(), 2);
        let refused = second.join().unwrap();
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
    std::thread::scope(|scope| {
        let (go, go_on) = mpsc::channel();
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
    std::thread::scope(|scope| {
        let (go, go_on) = mpsc::channel();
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

/// What the old owner's save leaves behind when it ends does not touch the one
/// that has its place by now.
#[test]
fn the_end_of_an_old_save_leaves_the_present_one_alone() {
    let s = setup("old-end");
    let mut old = s.open(1);
    let old_head = head(&old, PAGES);
    let content = whole(9);
    let (first, second) = content.split_at(HALF);
    let mut ended = old.begin_save(old_head).unwrap();
    put(&mut ended, first);
    assert_eq!(s.storage.claim(s.worker, s.store).unwrap(), 2);
    let mut new = s.open(2);
    let new_head = head(&new, PAGES);
    let mut incoming = new.begin_save(new_head).unwrap();
    put(&mut incoming, first);
    drop(ended);
    put(&mut incoming, second);
    assert_eq!(incoming.finish().unwrap(), 2);
    drop(new);
    holds(&s.open(2), PAGES, 9);
}

/// The first number is right, a later one is not.
#[test]
fn every_page_number_is_checked() {
    let s = setup("numbers");
    let mut session = s.open(1);
    let head = head(&session, 3);
    for wrong in [0u32, 4] {
        for before in [1, 2] {
            let mut incoming = session.begin_save(head).unwrap();
            for no in 1..=before {
                put(&mut incoming, &u32::to_le_bytes(no));
            }
            incoming.space()[..4].copy_from_slice(&wrong.to_le_bytes());
            assert!(matches!(
                incoming.filled(4),
                Err(Error::Refused(Refusal::PageOutOfRange { page, size: 3 })) if page == wrong
            ));
        }
    }
}

/// So large that its pages are copied at once, and slow enough for the disk to
/// damage what is there already.
#[test]
fn a_large_save_damaged_while_it_arrives_never_happened() {
    // A page number in the second block, and a byte of a page.
    for offset in [4096 + 4, 100 * 4096 + 5] {
        let s = setup("damaged");
        let mut session = s.open(1);
        let at = s.log_len() + offset;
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
        assert!(done);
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
        let (full, is_full) = mpsc::channel();
        let (wrote, has_written) = mpsc::channel();
        let second = &mut second;
        let behind = scope.spawn(move || {
            let mut behind = second.begin_save(two).unwrap();
            let content = whole(9);
            let mut content = &content[..];
            while !content.is_empty() {
                let space = behind.space();
                let len = space.len();
                space.copy_from_slice(&content[..len]);
                content = &content[len..];
                if behind.filled(len).unwrap() {
                    full.send(()).unwrap();
                    behind.write().unwrap();
                    wrote.send(()).unwrap();
                }
            }
            behind.finish().unwrap()
        });
        is_full.recv().unwrap();
        has_written
            .recv_timeout(Duration::from_millis(100))
            .unwrap_err();
        drop(ahead);
        assert_eq!(behind.join().unwrap(), 2);
    });
    drop((first, second));
    holds(&s.open(1), PAGES, 9);
}

/// Not only the first one.
#[test]
fn a_later_piece_is_not_written_before_it_is_full() {
    let s = setup("later");
    let mut session = s.open(1);
    let head = head(&session, PAGES);
    let content = whole(9);
    let (first, second) = content.split_at(HALF);
    let mut incoming = session.begin_save(head).unwrap();
    put(&mut incoming, first);
    assert!(matches!(
        incoming.write(),
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof
    ));
    put(&mut incoming, second);
    assert_eq!(incoming.finish().unwrap(), 2);
    holds(&session, PAGES, 9);
}

#[test]
fn incoming_debug_omits_record_bytes_and_pages() {
    let s = setup("debug");
    let mut session = s.open(1);
    let mut incoming = session.begin_save(head(&session, PAGES)).unwrap();
    put(&mut incoming, &whole(197));
    for text in [format!("{incoming:?}"), format!("{incoming:#?}")] {
        assert!(!text.contains("piece:"));
        assert!(!text.contains("start:"));
        assert!(!text.contains("197, 197, 197"));
    }
}

mod faults {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    use iso4_storage::faults::{set_hook, Answer, Op};

    use super::*;

    #[test]
    fn damaged_numbers_cannot_redirect_a_confirmed_page() {
        let s = setup("redirect");
        let mut session = s.open(1);
        assert_eq!(save(&mut session, 1, 6, |_| ()).unwrap(), 2);
        let mut incoming = session.begin_save(head(&session, 2)).unwrap();
        put(&mut incoming, &2u32.to_le_bytes());
        put(&mut incoming, &2u32.to_le_bytes());
        put(&mut incoming, &[8; PAGE_SIZE]);
        put(&mut incoming, &[9; PAGE_SIZE]);

        let changed = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&changed);
        let mut number = None;
        set_hook(Some(Box::new(move |op| {
            match op {
                Op::Write { path, at, data } if data.starts_with(b"SAVE") => {
                    // The second number follows the 100-byte header and the first number.
                    number = Some((path.to_path_buf(), at + 104));
                }
                // Applying save 2 comes after the flush of save 3.
                Op::Write { path, .. } if path.ends_with("pages") => {
                    let (log, at) = number.take().unwrap();
                    let file = fs::File::options().write(true).open(log).unwrap();
                    file.write_all_at(&1u32.to_le_bytes(), at).unwrap();
                    seen.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
            Answer::Go
        })));
        let saved = incoming.finish();
        set_hook(None);
        assert_eq!(saved.unwrap(), 3);
        assert_eq!(changed.load(Ordering::Relaxed), 1);
        let mut page = [0; PAGE_SIZE];
        for (no, expected) in [(1, 6), (2, 9)] {
            session.read(no, &mut page).unwrap();
            assert!(
                page.iter().all(|&b| b == expected),
                "page {no} has {}",
                page[0]
            );
        }
        assert!(matches!(
            save(&mut session, 1, 5, |_| ()),
            Err(Error::Io(_))
        ));
    }

    /// Whoever wrote the last piece already must not fail for an empty one.
    #[test]
    fn nothing_empty_is_written() {
        let s = setup("empty");
        let mut session = s.open(1);
        let head = head(&session, PAGES);
        let content = whole(9);
        let mut incoming = session.begin_save(head).unwrap();
        put(&mut incoming, &content);
        incoming.write().unwrap();
        set_hook(Some(Box::new(|op| match op {
            Op::Write { data: [], .. } => Answer::Fail,
            _ => Answer::Go,
        })));
        let saved = incoming.finish();
        set_hook(None);
        assert_eq!(saved.unwrap(), 2);
        holds(&session, PAGES, 9);
    }

    #[test]
    fn a_piece_can_be_written_again_after_an_error() {
        let s = setup("again");
        for (i, answer) in [Answer::Fail, Answer::Half].into_iter().enumerate() {
            let mut session = s.open(1);
            let fill = 8 + i as u8;
            let content = whole(fill);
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
        let failed = Arc::new(AtomicU32::new(0));
        let counts = Arc::clone(&failed);
        set_hook(Some(Box::new(move |op| match op {
            Op::Flush(_) => {
                counts.fetch_add(1, Ordering::Relaxed);
                Answer::Fail
            }
            _ => Answer::Go,
        })));
        // More than what is written before the first flush.
        let mut most = 0;
        let saved = save(&mut session, 1100, 8, |_| most = most.max(s.log_len()));
        set_hook(None);
        assert!(matches!(saved, Err(Error::Io(_))));
        assert!(failed.load(Ordering::Relaxed) > 0);
        assert!(most > before + 1000 * PAGE_SIZE as u64 / 2);
        assert!(s.log_len() <= before);
        drop(session);
        holds(&s.open(1), 1, 7);
    }
}
