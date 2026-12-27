//! A process known only by its socket: its pid from the kernel, tied to its
//! start time, so a reused pid is never taken for it.

use std::io::{self, Read as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::UnixStream;
use std::path::Path;

use crate::inspect;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Peer {
    pid: i32,
    start: u64,
}

/// One read of a pid's process record. The start value is only compared for
/// equality on this machine.
#[derive(Debug, PartialEq, Eq)]
enum Record {
    Start(u64),
    /// No such process, or a zombie.
    Dead,
    Unreadable,
}

/// Where a pid and a start time mean anything: this boot of the machine and
/// this pid namespace. A reused namespace number does no harm: the start time
/// counts from the boot, so it differs then. On macOS both are zero, since the
/// start time there is the wall clock and tells boots apart itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Place {
    pub(crate) boot: [u8; BOOT_BYTES],
    pub(crate) namespace: u64,
}

/// The length of Linux's boot id as text.
pub(crate) const BOOT_BYTES: usize = 36;

impl Place {
    pub(crate) fn here() -> io::Result<Self> {
        imp::place()
    }
}

/// What became of a process noted earlier.
#[derive(Debug)]
pub(crate) enum Noted {
    Gone,
    Lives(Peer),
    /// It may live, and it must not be signalled.
    Unclear(io::Error),
}

impl Peer {
    /// A child of this process that is not reaped, or a process that the caller
    /// then sees to be a parent still; `None` if it has ended.
    pub(crate) fn of_child(pid: u32) -> io::Result<Option<Self>> {
        let pid = i32::try_from(pid).map_err(io::Error::other)?;
        match imp::record(pid) {
            Record::Start(start) => Ok(Some(Self { pid, start })),
            Record::Dead => Ok(None),
            Record::Unreadable => Err(io::Error::other(format!("pid {pid} is not readable"))),
        }
    }

    /// `None` for a pid that no child can have.
    pub(crate) fn from_parts(pid: u32, start: u64) -> Option<Self> {
        let pid = i32::try_from(pid).ok().filter(|pid| *pid > 0)?;
        Some(Self { pid, start })
    }

    pub(crate) fn start(&self) -> u64 {
        self.start
    }

    /// Judges a process noted at `place`, seen from `here`.
    pub(crate) fn judge(self, place: &Place, here: &Place) -> Noted {
        if place != here {
            return Noted::Gone;
        }
        match imp::record(self.pid) {
            Record::Start(start) if start == self.start => Noted::Lives(self),
            Record::Start(_) | Record::Dead => Noted::Gone,
            Record::Unreadable => Noted::Unclear(io::Error::other(format!(
                "pid {} is not readable",
                self.pid
            ))),
        }
    }

    /// The process that listens at the other end of `stream`, on which it has
    /// sent nothing yet. `ConnectionReset` if it closed the connection,
    /// `InvalidData` if it did send something, `Unsupported` if its pid is one
    /// that no child has here. Any other error says nothing about it.
    pub(crate) fn of(stream: &UnixStream) -> io::Result<Self> {
        let pid = imp::listener_pid(stream)?;
        // 0: a process of another pid namespace.
        if pid <= 0 || u32::try_from(pid) == Ok(std::process::id()) {
            let text = format!("pid {pid} is no child's");
            return Err(io::Error::new(io::ErrorKind::Unsupported, text));
        }
        match imp::record(pid) {
            Record::Start(start) => {
                // Still connected, so it lives and the start time is its own.
                still_open(stream)?;
                Ok(Self { pid, start })
            }
            Record::Dead => Err(io::ErrorKind::ConnectionReset.into()),
            other => Err(io::Error::other(format!("pid {pid}: {other:?}"))),
        }
    }

    pub(crate) fn pid(&self) -> u32 {
        self.pid.unsigned_abs()
    }

    /// A record that cannot be read counts as alive.
    pub(crate) fn is_gone(&self) -> bool {
        match imp::record(self.pid) {
            Record::Start(start) => start != self.start,
            Record::Dead => true,
            Record::Unreadable => false,
        }
    }

    /// What it holds in memory now; 0 once it is gone, `None` if that cannot be read.
    pub(crate) fn rss_bytes(&self) -> Option<u64> {
        let rss_bytes = imp::rss_bytes(self.pid);
        // After the reading: so it was the process with this start time.
        match imp::record(self.pid) {
            Record::Start(start) if start == self.start => rss_bytes,
            Record::Start(_) | Record::Dead => Some(0),
            Record::Unreadable => None,
        }
    }

    /// Sends `signal` if the pid is still the process's own.
    pub(crate) fn signal(&self, signal: i32) {
        if imp::record(self.pid) == Record::Start(self.start) {
            // SAFETY: plain syscall; the pid was just seen with its start time.
            unsafe { libc::kill(self.pid, signal) };
        }
    }
}

/// The process whose end ends a pool, by its pid and start time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostProcess(Peer);

impl HostProcess {
    /// The process that started this one; `None` if that has ended.
    pub fn parent() -> io::Result<Option<Self>> {
        // SAFETY: plain syscall.
        let parent = || unsafe { libc::getppid() }.unsigned_abs();
        let pid = parent();
        let found = Peer::of_child(pid)?;
        // Still the parent, so the start time is its own.
        Ok(found.filter(|_| parent() == pid).map(Self))
    }

    /// The process that started this host; `None` if that has ended.
    pub(crate) fn parent_of(&self) -> io::Result<Option<Self>> {
        let pid = inspect::parent(self.pid())?;
        // 0: a process of another pid namespace.
        if pid == 0 {
            return Ok(None);
        }
        let found = Peer::of_child(pid)?;
        // Still the parent, so the start time is its own.
        let still = inspect::parent(self.pid())? == pid;
        Ok(found.filter(|_| still).map(Self))
    }

    /// One identified earlier, by its pid and start time; `None` for a pid that
    /// no process can have.
    pub fn noted(pid: u32, start: u64) -> Option<Self> {
        Peer::from_parts(pid, start).map(Self)
    }

    pub fn pid(&self) -> u32 {
        self.0.pid()
    }

    /// Only for a comparison on this machine.
    pub fn start(&self) -> u64 {
        self.0.start()
    }

    /// False if it cannot be told.
    pub fn is_gone(&self) -> bool {
        self.0.is_gone()
    }
}

/// Like `UnixStream::connect`, but `WouldBlock` where that waits without end:
/// the listener's queue is full.
pub(crate) fn connect(path: &Path) -> io::Result<UnixStream> {
    // SAFETY: plain syscall.
    let fd = unsafe { libc::socket(libc::AF_UNIX, imp::SOCKET_TYPE, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a new socket that nothing else owns.
    let stream = UnixStream::from(unsafe { OwnedFd::from_raw_fd(fd) });
    // SAFETY: plain syscall on an open descriptor.
    if unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    stream.set_nonblocking(true)?;
    // SAFETY: sockaddr_un is integers and bytes; all zeros is valid.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let path = path.as_os_str().as_bytes();
    // One byte stays for the final zero.
    if path.len() >= address.sun_path.len() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    for (to, from) in address.sun_path.iter_mut().zip(path) {
        *to = *from as libc::c_char;
    }
    let len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    // SAFETY: `address` is an initialized sockaddr_un of `len` bytes.
    if unsafe { libc::connect(stream.as_raw_fd(), (&raw const address).cast(), len) } != 0 {
        return Err(io::Error::last_os_error());
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn still_open(mut stream: &UnixStream) -> io::Result<()> {
    stream.set_nonblocking(true)?;
    let read = stream.read(&mut [0]);
    stream.set_nonblocking(false)?;
    match read {
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
        Ok(0) => Err(io::ErrorKind::ConnectionReset.into()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "it spoke before the handshake",
        )),
        Err(e) => Err(e),
    }
}

/// `getsockopt` for a plain value.
fn socket_option<T>(stream: &UnixStream, level: i32, name: i32, mut value: T) -> io::Result<T> {
    let mut len = std::mem::size_of::<T>() as libc::socklen_t;
    // SAFETY: `value` is writable for `len` bytes and any bytes are valid for
    // the integer types this is called with.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            level,
            name,
            (&raw mut value).cast(),
            &raw mut len,
        )
    };
    match result {
        0 => Ok(value),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{io, Place, Record, UnixStream};
    use std::os::unix::fs::MetadataExt as _;

    pub(super) fn place() -> io::Result<Place> {
        let boot = std::fs::read("/proc/sys/kernel/random/boot_id")?;
        Ok(Place {
            boot: boot
                .trim_ascii_end()
                .try_into()
                .map_err(|_| io::Error::other("the boot id has an unknown form"))?,
            namespace: std::fs::metadata("/proc/self/ns/pid")?.ino(),
        })
    }

    pub(super) const SOCKET_TYPE: i32 = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;

    pub(super) fn listener_pid(stream: &UnixStream) -> io::Result<i32> {
        let none = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        super::socket_option(stream, libc::SOL_SOCKET, libc::SO_PEERCRED, none).map(|c| c.pid)
    }

    pub(super) fn record(pid: i32) -> Record {
        match std::fs::read(format!("/proc/{pid}/stat")) {
            Ok(line) => parse_stat(&String::from_utf8_lossy(&line)).unwrap_or(Record::Unreadable),
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => Record::Dead,
            Err(_) => Record::Unreadable,
        }
    }

    /// From the file a child reads its own number from.
    pub(super) fn rss_bytes(pid: i32) -> Option<u64> {
        let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        let pages: u64 = statm.split(' ').nth(1)?.parse().ok()?;
        // SAFETY: `sysconf` has no preconditions.
        let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
        pages.checked_mul(page)
    }

    /// State (field 3) and start time (field 22), counted from the last `)`
    /// since comm may hold spaces and `)`.
    fn parse_stat(line: &str) -> Option<Record> {
        let mut fields = line.rsplit_once(')')?.1.split_ascii_whitespace();
        if matches!(fields.next()?, "Z" | "X") {
            return Some(Record::Dead);
        }
        fields.nth(18)?.parse().ok().map(Record::Start)
    }

    #[test]
    fn a_stat_line_gives_the_start_time_or_a_dead_process() {
        let line = |state| {
            let filler: Vec<String> = (4..=21).map(|n| n.to_string()).collect();
            format!("7 (a) b) {state} {} 4242 999\n", filler.join(" "))
        };
        assert_eq!(parse_stat(&line("S")), Some(Record::Start(4242)));
        assert_eq!(parse_stat(&line("Z")), Some(Record::Dead));
        assert_eq!(parse_stat("7 (a) S 1 2"), None);
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::{io, Place, Record, UnixStream, BOOT_BYTES};

    pub(super) fn place() -> io::Result<Place> {
        Ok(Place {
            boot: [0; BOOT_BYTES],
            namespace: 0,
        })
    }

    pub(super) const SOCKET_TYPE: i32 = libc::SOCK_STREAM;

    pub(super) fn listener_pid(stream: &UnixStream) -> io::Result<i32> {
        super::socket_option(stream, libc::SOL_LOCAL, libc::LOCAL_PEERPID, 0)
    }

    pub(super) fn record(pid: i32) -> Record {
        // SAFETY: proc_bsdinfo is plain integers and byte arrays; all zeros is valid.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: `info` is a writable buffer of exactly `size` bytes.
        let n = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
        };
        if n == size {
            return Record::Start(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec);
        }
        // A zombie has no BSD info either.
        match io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => Record::Dead,
            _ => Record::Unreadable,
        }
    }

    /// Not read: only a container's limit asks for it, and there is none here.
    pub(super) fn rss_bytes(_pid: i32) -> Option<u64> {
        None
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::{io, Place, Record, UnixStream};

    pub(super) fn place() -> io::Result<Place> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) const SOCKET_TYPE: i32 = libc::SOCK_STREAM;

    pub(super) fn listener_pid(_stream: &UnixStream) -> io::Result<i32> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn record(_pid: i32) -> Record {
        Record::Unreadable
    }

    pub(super) fn rss_bytes(_pid: i32) -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    /// A process that ends with 7 once its stdin closes, and its start time.
    fn process() -> (Child, i32, u64) {
        let child = Command::new("sh")
            .args(["-c", "read line; exit 7"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        match imp::record(pid) {
            Record::Start(start) => (child, pid, start),
            other => panic!("no start time: {other:?}"),
        }
    }

    #[test]
    fn a_process_that_only_reuses_the_pid_is_not_killed() {
        let (mut child, pid, start) = process();
        let earlier = Peer {
            pid,
            start: start - 1,
        };
        earlier.signal(libc::SIGABRT);
        earlier.signal(libc::SIGKILL);
        assert!(earlier.is_gone());
        // Its own exit, not a signal's. `wait` closes stdin.
        assert_eq!(child.wait().unwrap().code(), Some(7));
    }

    #[test]
    fn a_process_with_the_same_start_time_is_killed() {
        let (mut child, pid, start) = process();
        let peer = Peer { pid, start };
        assert!(!peer.is_gone());
        peer.signal(libc::SIGKILL);
        // Dead as soon as it is a zombie: nobody has to reap it first.
        let deadline = Instant::now() + Duration::from_secs(30);
        while !peer.is_gone() {
            assert!(Instant::now() < deadline, "still there");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert_eq!(imp::record(pid), Record::Dead);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn the_memory_of_a_process_is_read_only_if_it_is_the_same_one() {
        let (mut child, pid, start) = process();
        let peer = Peer { pid, start };
        let deadline = Instant::now() + Duration::from_secs(30);
        // It may just be starting its program.
        while peer.rss_bytes().unwrap() < 100_000 {
            assert!(Instant::now() < deadline, "a shell holds more");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(peer.rss_bytes().unwrap() < 100_000_000);
        let earlier = Peer {
            pid,
            start: start - 1,
        };
        assert_eq!(earlier.rss_bytes(), Some(0));
        drop(child.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(30);
        while !peer.is_gone() {
            assert!(Instant::now() < deadline, "still there");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(peer.rss_bytes(), Some(0), "a zombie holds nothing");
        child.wait().unwrap();
        assert_eq!(peer.rss_bytes(), Some(0));
    }

    #[test]
    fn a_noted_process_lives_only_with_its_start_time_in_its_place() {
        let (mut child, pid, start) = process();
        let here = Place::here().unwrap();
        let judge = |start: u64, place: &Place| Peer { pid, start }.judge(place, &here);
        assert!(matches!(judge(start, &here), Noted::Lives(p) if p == Peer { pid, start }));
        assert!(matches!(judge(start - 1, &here), Noted::Gone));
        let mut other = here.clone();
        other.boot[0] ^= 1;
        assert!(matches!(judge(start, &other), Noted::Gone));
        let mut other = here.clone();
        other.namespace += 1;
        assert!(matches!(judge(start, &other), Noted::Gone));
        child.wait().unwrap();
        assert!(matches!(judge(start, &here), Noted::Gone));
        assert_eq!(Peer::from_parts(0, 1), None);
        assert_eq!(Peer::from_parts(u32::MAX, 1), None);
    }

    #[test]
    fn a_peer_that_speaks_first_and_one_that_is_no_child_are_told_apart() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        still_open(&stream).unwrap();
        io::Write::write_all(&mut peer, b"x").unwrap();
        let spoke = still_open(&stream).unwrap_err();
        assert_eq!(spoke.kind(), io::ErrorKind::InvalidData);
        let own = Peer::of(&stream).unwrap_err();
        assert_eq!(own.kind(), io::ErrorKind::Unsupported);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_connect_to_a_full_queue_returns_at_once() {
        let dir = crate::layout::tests::TempDir::new("queue");
        let path = dir.0.join("sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        // SAFETY: plain syscall; a second listen only shortens the queue.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let first = connect(&path).unwrap();
        let full = connect(&path).unwrap_err();
        assert_eq!(full.kind(), io::ErrorKind::WouldBlock);
        still_open(&first).unwrap();
        drop(listener);
        // A process another test is just starting may hold a copy for a moment.
        let deadline = Instant::now() + Duration::from_secs(30);
        while still_open(&first).is_ok() {
            assert!(Instant::now() < deadline, "still open");
            std::thread::sleep(Duration::from_millis(5));
        }
        let refused = connect(&path).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::ConnectionRefused);
    }
}
