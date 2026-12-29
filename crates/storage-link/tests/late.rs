//! A save that is not answered in time. The test plays the storage program.

#![expect(clippy::unwrap_used, reason = "test helpers")]

use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use iso4_storage::{Error, LinkError, OpenStore as _, Save, StoreId, WorkerId, PAGE_SIZE};
use iso4_storage_link::message::{Answer, Request, VERSION};
use iso4_storage_link::{Deadline, Endpoint, RemoteSession};

const WORKER: [u8; 16] = [1; 16];

/// Its path must be short.
struct Socket(PathBuf);

impl Socket {
    fn new(name: &str) -> Self {
        let name = format!("iso4-{name}-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_file(&path);
        Self(path)
    }

    fn connect(&self) -> UnixStream {
        UnixStream::connect(&self.0).unwrap()
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn within(limit: Duration) -> Deadline {
    Deadline::new(Instant::now() + limit)
}

const LONG: Duration = Duration::from_secs(20);

fn open(endpoint: &Endpoint, store: u8, deadline: &Deadline) -> Result<RemoteSession, Error> {
    let store = StoreId::from_bytes([store; 16]);
    endpoint.open_store(WorkerId::from_bytes(WORKER), store, 1, deadline)
}

fn save(session: &mut RemoteSession) -> Result<u64, Error> {
    session.save(&Save {
        store: session.store(),
        owner: 1,
        last: session.last(),
        size: 1,
        pages: vec![(1, &[7; PAGE_SIZE])],
    })
}

/// Takes the request that opens `store` and answers it.
fn opens(mut stream: &UnixStream, store: u8, last: u64) {
    let mut wanted = VERSION.to_vec();
    Request::Open {
        worker: WorkerId::from_bytes(WORKER),
        store: StoreId::from_bytes([store; 16]),
        owner: 1,
    }
    .encode(&mut wanted);
    let mut request = vec![0; wanted.len()];
    stream.set_read_timeout(Some(LONG)).unwrap();
    stream.read_exact(&mut request).unwrap();
    assert_eq!(request, wanted);
    says(stream, &Answer::Opened { last, size: 0 });
}

fn says(mut stream: &UnixStream, answer: &Answer) {
    let mut bytes = Vec::new();
    answer.encode(&mut bytes);
    stream.write_all(&bytes).unwrap();
}

/// Nothing comes for a while, and the other side has not closed.
fn silent(mut stream: &UnixStream) -> bool {
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    matches!(stream.read(&mut [0]), Err(e) if e.kind() == ErrorKind::WouldBlock)
}

fn link_error<T>(result: Result<T, Error>) -> LinkError {
    match result {
        Err(Error::Link(e)) => e,
        Err(e) => panic!("no link error: {e}"),
        Ok(_) => panic!("no error"),
    }
}

/// Else the save could happen after the store was opened, and whoever opened it
/// would work on with the state before.
#[test]
fn a_store_opens_again_only_after_the_old_connection_has_ended() {
    let socket = Socket::new("late");
    let endpoint = &Endpoint::bind(&socket.0).unwrap();
    let deadline = &within(LONG);
    std::thread::scope(|scope| {
        let mut old = socket.connect();
        let opened = scope.spawn(move || open(endpoint, 1, deadline).unwrap());
        opens(&old, 1, 4);
        let mut session = opened.join().unwrap();
        // Enough to send it; the answer comes much later.
        deadline.set(Instant::now() + Duration::from_millis(200));
        let unknown = link_error(save(&mut session));
        assert_eq!(unknown, LinkError::Unconfirmed { save: 5 });
        // The old session is of no use, and using it changes nothing.
        deadline.set(Instant::now() + LONG);
        assert_eq!(link_error(save(&mut session)), LinkError::Lost);
        let read = session.read(1, &mut [0; PAGE_SIZE]);
        assert_eq!(link_error(read), LinkError::Lost);
        drop(session);

        // All of the save is here, and after it the end.
        old.set_read_timeout(Some(LONG)).unwrap();
        let mut sent = Vec::new();
        old.read_to_end(&mut sent).unwrap();
        assert!(sent.len() > PAGE_SIZE);

        // Nobody opens the store by now, however often it is tried.
        let new = socket.connect();
        for _ in 0..2 {
            let limit = Duration::from_millis(150);
            let start = Instant::now();
            let tried = open(endpoint, 1, &within(limit));
            assert_eq!(link_error(tried), LinkError::TimedOut);
            let took = start.elapsed();
            assert!(took >= limit && took < LONG / 4, "{took:?}");
        }
        let opened = [(); 2].map(|()| scope.spawn(|| open(endpoint, 1, &within(LONG)).unwrap()));
        assert!(silent(&new));

        // Another store does not wait.
        let other = scope.spawn(|| open(endpoint, 2, &within(LONG)).unwrap());
        opens(&new, 2, 0);
        assert_eq!(other.join().unwrap().last(), 0);
        let mut news = vec![socket.connect()];
        assert!(silent(&news[0]));

        // The answer comes late, and is taken for nothing else.
        says(&old, &Answer::Saved(5));
        assert!(silent(&news[0]));
        drop(old);
        opens(&news[0], 1, 5);
        news.push(socket.connect());
        opens(&news[1], 1, 5);
        assert_eq!(opened.map(|o| o.join().unwrap().last()), [5, 5]);
    });
}

/// How many sockets this process has open.
#[cfg(target_os = "linux")]
fn sockets() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|fd| std::fs::read_link(fd.unwrap().path()).ok())
        .filter(|to| to.to_string_lossy().starts_with("socket:"))
        .count()
}

/// Also when nobody opens those stores again.
#[cfg(target_os = "linux")]
#[test]
fn connections_whose_save_has_ended_are_closed() {
    const STORES: u8 = 20;
    let socket = Socket::new("ended");
    let endpoint = &Endpoint::bind(&socket.0).unwrap();
    let mut olds = Vec::new();
    std::thread::scope(|scope| {
        for store in 1..=STORES {
            let old = socket.connect();
            let opened = scope.spawn(move || {
                let deadline = within(LONG);
                (open(endpoint, store, &deadline).unwrap(), deadline)
            });
            opens(&old, store, 4);
            let (mut session, deadline) = opened.join().unwrap();
            deadline.set(Instant::now() + Duration::from_millis(200));
            let unknown = link_error(save(&mut session));
            assert_eq!(unknown, LinkError::Unconfirmed { save: 5 });
            olds.push(old);
        }
        let before = sockets();
        // One answers late, one is not done yet.
        says(&olds[0], &Answer::Saved(5));
        let held = olds.pop();
        olds.clear();
        let new = socket.connect();
        let opened = scope.spawn(|| open(endpoint, 100, &within(LONG)).unwrap());
        opens(&new, 100, 0);
        opened.join().unwrap();
        // Both ends of the others are gone. Other tests have a few open.
        let closed = before.saturating_sub(sockets());
        assert!(closed > usize::from(STORES) * 3 / 2, "{closed}");
        let tried = open(endpoint, STORES, &within(Duration::from_millis(50)));
        assert_eq!(link_error(tried), LinkError::TimedOut);
        drop(held);
    });
}

/// Setting the time while somebody waits ends the wait soon.
#[test]
fn a_wait_ends_when_its_time_is_taken_away() {
    let socket = Socket::new("ends");
    let endpoint = &Endpoint::bind(&socket.0).unwrap();
    let deadline = &within(LONG);
    let ends = |wait: &(dyn Fn() -> LinkError + Sync), expected: LinkError| {
        std::thread::scope(|scope| {
            deadline.set(Instant::now() + LONG);
            let waits = scope.spawn(wait);
            std::thread::sleep(Duration::from_millis(50));
            let start = Instant::now();
            deadline.set(start);
            assert_eq!(waits.join().unwrap(), expected);
            let took = start.elapsed();
            assert!(took < LONG / 4, "{took:?}");
        });
    };
    // Nobody connects, and then nobody answers.
    ends(
        &|| link_error(open(endpoint, 1, deadline)),
        LinkError::TimedOut,
    );
    let _silent = socket.connect();
    ends(
        &|| link_error(open(endpoint, 1, deadline)),
        LinkError::TimedOut,
    );
}
