//! A save that is not answered in time. The test plays the storage program.

#![expect(clippy::unwrap_used, reason = "test helpers")]

use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use iso4_storage::{Error, LinkError, OpenStore as _, Save, StoreId, WorkerId, PAGE_SIZE};
use iso4_storage_link::message::{Answer, Request, MAX_ANSWER, VERSION};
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

/// How many open sockets of this process belong to the endpoint at `path`: the
/// one it listens on, and its side of every connection.
#[cfg(target_os = "linux")]
fn sockets_of(path: &std::path::Path) -> usize {
    use std::os::fd::FromRawFd as _;
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|fd| fd.unwrap().file_name().to_str()?.parse::<i32>().ok())
        .filter(|fd| {
            // SAFETY: no pointer. A descriptor that has closed gives EBADF.
            let copy = unsafe { libc::fcntl(*fd, libc::F_DUPFD_CLOEXEC, 0) };
            if copy < 0 {
                return false;
            }
            // SAFETY: a successful duplication gives us a new descriptor.
            let stream = unsafe { UnixStream::from_raw_fd(copy) };
            stream
                .local_addr()
                .is_ok_and(|local| local.as_pathname() == Some(path))
        })
        .count()
}

/// Also when nobody opens those stores again.
#[cfg(target_os = "linux")]
#[test]
fn connections_whose_save_has_ended_are_closed() {
    const STORES: u8 = 20;
    let socket = Socket::new("ended");
    let endpoint = &Endpoint::bind(&socket.0).unwrap();
    let listening = sockets_of(&socket.0);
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
        assert_eq!(sockets_of(&socket.0), listening + usize::from(STORES));
        // One answers late, one is not done yet.
        says(&olds[0], &Answer::Saved(5));
        let mut held = olds.pop().unwrap();
        olds.clear();
        let new = socket.connect();
        let opened = scope.spawn(|| open(endpoint, 100, &within(LONG)).unwrap());
        opens(&new, 100, 0);
        opened.join().unwrap();
        // Only the one that is not done yet is still there.
        assert_eq!(sockets_of(&socket.0), listening + 1);
        held.write_all(&[0]).unwrap();
        let tried = open(endpoint, STORES, &within(Duration::from_millis(50)));
        assert_eq!(link_error(tried), LinkError::TimedOut);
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

#[test]
fn an_answer_has_a_longest_length() {
    let socket = Socket::new("longest");
    let endpoint = &Endpoint::bind(&socket.0).unwrap();
    for (len, expected) in [
        (MAX_ANSWER, LinkError::TimedOut),
        (MAX_ANSWER + 1, LinkError::Lost),
    ] {
        let deadline = &within(LONG);
        let mut stream = socket.connect();
        let session = std::thread::scope(|scope| {
            let opened = scope.spawn(move || open(endpoint, 1, deadline).unwrap());
            opens(&stream, 1, 4);
            opened.join().unwrap()
        });
        // The rest of the answer never comes.
        stream.write_all(&(len as u32).to_le_bytes()).unwrap();
        deadline.set(Instant::now() + Duration::from_millis(500));
        let read = session.read(1, &mut [0; PAGE_SIZE]);
        assert_eq!(link_error(read), expected, "{len}");
    }
}

#[test]
fn closing_waits_until_the_storage_program_has_closed() {
    let socket = Socket::new("close");
    let endpoint = &Endpoint::bind(&socket.0).unwrap();
    for closes in [false, true] {
        let deadline = &within(LONG);
        let stream = socket.connect();
        std::thread::scope(|scope| {
            let opened = scope.spawn(move || open(endpoint, 1, deadline).unwrap());
            opens(&stream, 1, 4);
            let session = opened.join().unwrap();
            if closes {
                let closed = scope.spawn(move || session.close());
                std::thread::sleep(Duration::from_millis(100));
                assert!(!closed.is_finished());
                drop(stream);
                closed.join().unwrap().unwrap();
            } else {
                deadline.set(Instant::now() + Duration::from_millis(200));
                assert_eq!(link_error(session.close()), LinkError::TimedOut);
            }
        });
    }
}

#[cfg(target_os = "linux")]
#[test]
fn nobody_can_connect_to_a_dropped_endpoint() {
    let socket = Socket::new("dropped");
    let endpoint = Endpoint::bind(&socket.0).unwrap();
    socket.connect();
    drop(endpoint);
    let refused = UnixStream::connect(&socket.0).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
}

/// Elsewhere a connect does not wait for a listener that takes none.
#[cfg(target_os = "linux")]
#[test]
fn a_signal_does_not_end_a_connect() {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::thread::JoinHandleExt as _;
    use std::sync::atomic::{AtomicU32, Ordering};

    static CAME: AtomicU32 = AtomicU32::new(0);
    extern "C" fn counts(_: libc::c_int) {
        CAME.fetch_add(1, Ordering::Relaxed);
    }
    let handler: extern "C" fn(libc::c_int) = counts;
    // SAFETY: the handler only counts.
    let before = unsafe { libc::signal(libc::SIGUSR1, handler as libc::sighandler_t) };
    assert_ne!(before, libc::SIG_ERR);
    let socket = Socket::new("signal");
    let listener = std::os::unix::net::UnixListener::bind(&socket.0).unwrap();
    // SAFETY: a valid socket, and no pointers.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
    // Has the only place.
    let _first = socket.connect();
    let deadline = within(LONG);
    let control = iso4_storage_link::Control::new(&socket.0, deadline.clone());
    let (ready, begun) = std::sync::mpsc::sync_channel(0);
    let asks = std::thread::spawn(move || {
        ready.send(()).unwrap();
        link_error(control.create_worker())
    });
    begun.recv().unwrap();
    // Start the short timeout only after the sender and receiver have both run.
    let mut shortened = false;
    while !asks.is_finished() {
        if !shortened && CAME.load(Ordering::Relaxed) >= 2 {
            deadline.set(Instant::now() + Duration::from_millis(500));
            shortened = true;
        }
        // SAFETY: a thread that was not joined yet.
        unsafe { libc::pthread_kill(asks.as_pthread_t(), libc::SIGUSR1) };
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(asks.join().unwrap(), LinkError::TimedOut);
    // Signals can arrive before connect. The unit test forces an interrupted attempt.
    assert!(CAME.load(Ordering::Relaxed) > 1);
}
