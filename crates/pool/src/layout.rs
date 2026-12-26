//! The pool directory: `incarnation` (and its `.lock`) at the top, one
//! directory per child holding its `key`, `lock`, `process`, `sock` and `crash` files.

use std::fmt;
use std::fs::{self, DirBuilder, File, TryLockError};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use iso4_wire::frame::MAX_KEY_BYTES;

use crate::log::log;
use crate::peer::{Peer, Place, BOOT_BYTES};

/// Every key file has this size: a locked child can see the size of any file,
/// so it must not tell keys apart.
const KEY_FILE_BYTES: usize = 4 + MAX_KEY_BYTES;
const PROCESS_FILE_BYTES: usize = 4 + 8 + 8 + BOOT_BYTES;

/// A child's id: never reused within a pool directory, because each
/// [`Layout::next_incarnation`] takes a new incarnation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChildId {
    pub incarnation: u64,
    pub n: u64,
}

impl ChildId {
    /// The id as `--id` and `Hello` carry it: the incarnation in the upper 32
    /// bits, `n` in the lower.
    pub fn to_wire(self) -> io::Result<u64> {
        match (u32::try_from(self.incarnation), u32::try_from(self.n)) {
            (Ok(incarnation), Ok(n)) => Ok(u64::from(incarnation) << 32 | u64::from(n)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("child id {self} does not fit the wire"),
            )),
        }
    }
}

impl fmt::Display for ChildId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.incarnation, self.n)
    }
}

/// One incarnation of the pool: its number, and the ids of the children it spawns.
#[derive(Debug)]
pub struct Incarnation {
    number: u64,
    last_child: u64,
}

impl Incarnation {
    pub fn number(&self) -> u64 {
        self.number
    }

    /// The next child id of this incarnation; `n` starts at 1.
    pub fn next_child(&mut self) -> io::Result<ChildId> {
        self.last_child = self
            .last_child
            .checked_add(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "child id overflow"))?;
        Ok(ChildId {
            incarnation: self.number,
            n: self.last_child,
        })
    }
}

/// Paths inside a pool directory. The directory itself is the caller's.
#[derive(Clone, Debug)]
pub struct Layout {
    root: PathBuf,
}

impl Layout {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The supervisor program's socket, `docs/protocol.md` §9.
    pub fn control(&self) -> PathBuf {
        self.root.join("ctl.sock")
    }

    /// Removes the directory of a pool that is over, unless a later incarnation
    /// took it or is just taking it. A child that is left keeps it: only what
    /// the pool itself put there goes.
    pub fn remove(&self, incarnation: u64) -> io::Result<()> {
        let _lock = match self.recorded(|lock| Ok(lock.try_lock()?)) {
            Ok((lock, last)) if last == incarnation => lock,
            Ok(_) => return Ok(()),
            Err(e) if is_absent(&e) || e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(e),
        };
        for name in [
            "ctl.sock",
            "incarnation.tmp",
            "incarnation",
            "incarnation.lock",
        ] {
            match fs::remove_file(self.root.join(name)) {
                Err(e) if !is_absent(&e) => return Err(e),
                _ => {}
            }
        }
        match fs::remove_dir(&self.root) {
            Err(e) if !is_absent(&e) => Err(e),
            _ => Ok(()),
        }
    }

    pub fn child_dir(&self, id: ChildId) -> PathBuf {
        self.root.join(id.to_string())
    }

    pub fn socket(&self, id: ChildId) -> PathBuf {
        self.child_dir(id).join("sock")
    }

    /// Where the child writes its fatal line (`crates/server/src/crash.rs`).
    pub fn crash(&self, id: ChildId) -> PathBuf {
        self.child_dir(id).join("crash")
    }

    /// The key the child was started with, as [`encode_key`] lays it out.
    pub fn key(&self, id: ChildId) -> PathBuf {
        self.child_dir(id).join("key")
    }

    /// Which process the child is, as [`encode_process`] lays it out.
    pub fn process(&self, id: ChildId) -> PathBuf {
        process_in(&self.child_dir(id))
    }

    /// Empty; the child holds its lock as long as it lives.
    pub fn lock(&self, id: ChildId) -> PathBuf {
        lock_in(&self.child_dir(id))
    }

    /// Creates the child's lock file, which must not exist yet, and takes its
    /// lock: for the child, which gets the open file.
    pub(crate) fn take_lock(&self, id: ChildId) -> io::Result<File> {
        let path = self.lock(id);
        write_new(&path, &[])?;
        // Opened anew: the child's descriptor must not be writable.
        let lock = open_file(&path)?;
        lock.try_lock()?;
        Ok(lock)
    }

    /// Writes the child's key file, which must not exist yet.
    pub(crate) fn write_key(&self, id: ChildId, key: &str) -> io::Result<()> {
        write_new(&self.key(id), &encode_key(key)?)
    }

    /// Writes the child's process file, which must not exist yet.
    pub(crate) fn write_process(&self, id: ChildId, peer: &Peer, at: &Place) -> io::Result<()> {
        write_new(&self.process(id), &encode_process(peer, at))
    }

    /// The key in the child's key file; an error unless the file is exactly as
    /// [`Layout::write_key`] writes it.
    pub(crate) fn read_key(&self, id: ChildId) -> io::Result<String> {
        let file = open_file(&self.key(id))?;
        let mut bytes = Vec::new();
        file.take(KEY_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        decode_key(&bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "the key file is not a whole one",
            )
        })
    }

    /// Creates the child's directory, owner-only. Fails if it exists.
    pub fn create_child_dir(&self, id: ChildId) -> io::Result<PathBuf> {
        let dir = self.child_dir(id);
        DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(dir)
    }

    /// The pool directory itself was deleted.
    pub(crate) fn is_gone(&self) -> bool {
        matches!(self.root.try_exists(), Ok(false))
    }

    /// The children that have a directory, oldest first.
    pub(crate) fn children(&self) -> io::Result<Vec<ChildId>> {
        let mut ids = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let name = entry?.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some((incarnation, n)) = name.split_once('.') else {
                continue;
            };
            if let (Ok(incarnation), Ok(n)) = (incarnation.parse(), n.parse()) {
                let id = ChildId { incarnation, n };
                if name == id.to_string() {
                    ids.push(id);
                }
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    /// The recorded incarnation (0 when none is), and a lock that keeps it from
    /// changing. Many can hold it at once: a kill under it takes up to 5 s.
    /// `WouldBlock` while a supervisor takes the next one: it may stand still.
    pub(crate) fn try_lock_shared(&self) -> io::Result<(File, u64)> {
        self.recorded(|lock| Ok(lock.try_lock_shared()?))
    }

    fn recorded(&self, lock_with: impl FnOnce(&File) -> io::Result<()>) -> io::Result<(File, u64)> {
        let lock_path = self.root.join("incarnation.lock");
        let lock = File::create(&lock_path)?;
        lock_with(&lock)?;
        // An owner that ended meanwhile removed the file, and the lock on it
        // keeps no other out.
        if lock.metadata()?.ino() != fs::metadata(&lock_path)?.ino() {
            return Err(io::ErrorKind::NotFound.into());
        }
        let path = self.root.join("incarnation");
        let last = match fs::read_to_string(&path) {
            Ok(text) => text.trim_end_matches('\n').parse::<u64>().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: {e}", path.display()),
                )
            })?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e),
        };
        Ok((lock, last))
    }

    /// Takes the next incarnation (1 when none is recorded) and records it
    /// durably before returning; if only the sync of the directory fails, that
    /// is logged.
    pub fn next_incarnation(&self) -> io::Result<Incarnation> {
        self.next_incarnation_after(Ok)
    }

    /// Takes the next incarnation once `prepare` succeeded with it. If that
    /// fails nothing is recorded, so the directory stays with its supervisor.
    pub(crate) fn next_incarnation_after<T>(
        &self,
        prepare: impl FnOnce(Incarnation) -> io::Result<T>,
    ) -> io::Result<T> {
        let (lock, last) = self.recorded(File::lock)?;
        let path = self.root.join("incarnation");
        let number = last
            .checked_add(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "incarnation overflow"))?;
        let prepared = prepare(Incarnation {
            number,
            last_child: 0,
        })?;
        write_atomic(&path, format!("{number}\n").as_bytes())?;
        // Not left to the close: a process just being started may have a copy.
        let _ = lock.unlock();
        Ok(prepared)
    }
}

/// Whether a host can name this key. Inside the crate the empty one stands for
/// the child without a key.
pub(crate) fn check_key(key: &str) -> io::Result<()> {
    let problem = if key.is_empty() || key.len() > MAX_KEY_BYTES {
        format!(
            "a key must be 1 to {MAX_KEY_BYTES} bytes, got {}",
            key.len()
        )
    } else if key.contains('\0') {
        "a key must not hold a zero byte".to_string()
    } else {
        return Ok(());
    };
    Err(io::Error::new(io::ErrorKind::InvalidInput, problem))
}

fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    File::options()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(path)?
        .write_all(bytes)
}

fn process_in(dir: &Path) -> PathBuf {
    dir.join("process")
}

fn lock_in(dir: &Path) -> PathBuf {
    dir.join("lock")
}

/// Whether a process holds the lock of this child directory: that of the child,
/// from before its start until it is gone. Without the file no child was started.
pub(crate) fn is_locked(dir: &Path) -> io::Result<bool> {
    let lock = match open_file(&lock_in(dir)) {
        Ok(lock) => lock,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    match lock.try_lock() {
        // Not left to the close: a process just being started may have a copy.
        Ok(()) => lock.unlock().map(|()| false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// The process noted in this child directory; an error unless the file is
/// exactly as [`Layout::write_process`] writes it.
pub(crate) fn read_process(dir: &Path) -> io::Result<(Peer, Place)> {
    let mut bytes = Vec::new();
    open_file(&process_in(dir))?
        .take(PROCESS_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    decode_process(&bytes).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "the process file is not a whole one",
        )
    })
}

/// Big-endian: `u32` pid, `u64` start time, `u64` pid namespace; the boot id.
fn encode_process(peer: &Peer, at: &Place) -> Vec<u8> {
    let mut bytes = peer.pid().to_be_bytes().to_vec();
    bytes.extend_from_slice(&peer.start().to_be_bytes());
    bytes.extend_from_slice(&at.namespace.to_be_bytes());
    bytes.extend_from_slice(&at.boot);
    bytes
}

fn decode_process(bytes: &[u8]) -> Option<(Peer, Place)> {
    let (pid, rest) = bytes.split_first_chunk()?;
    let (start, rest) = rest.split_first_chunk()?;
    let (namespace, boot) = rest.split_first_chunk()?;
    let boot: [u8; BOOT_BYTES] = boot.try_into().ok()?;
    let text = |b: &u8| b.is_ascii_hexdigit() || *b == b'-';
    if boot != [0; BOOT_BYTES] && !boot.iter().all(text) {
        return None;
    }
    let peer = Peer::from_parts(u32::from_be_bytes(*pid), u64::from_be_bytes(*start))?;
    let namespace = u64::from_be_bytes(*namespace);
    Some((peer, Place { boot, namespace }))
}

/// `u32` big-endian length, the key, zeros up to [`KEY_FILE_BYTES`]. Length 0
/// is a child without a key.
fn encode_key(key: &str) -> io::Result<Vec<u8>> {
    if !key.is_empty() {
        check_key(key)?;
    }
    let mut bytes = (key.len() as u32).to_be_bytes().to_vec();
    bytes.extend_from_slice(key.as_bytes());
    bytes.resize(KEY_FILE_BYTES, 0);
    Ok(bytes)
}

fn decode_key(bytes: &[u8]) -> Option<String> {
    let (len, rest) = bytes.split_first_chunk::<4>()?;
    let (key, padding) = rest.split_at_checked(u32::from_be_bytes(*len) as usize)?;
    let key = std::str::from_utf8(key).ok()?;
    let whole = bytes.len() == KEY_FILE_BYTES && padding.iter().all(|b| *b == 0);
    (whole && (key.is_empty() || check_key(key).is_ok())).then(|| key.to_string())
}

/// Opens a file in a child's directory, where anything could have been put:
/// no link is followed and nothing blocks. `InvalidData` if it is no plain file.
pub(crate) fn open_file(path: &Path) -> io::Result<File> {
    let not_a_file = || io::Error::new(io::ErrorKind::InvalidData, "not a file");
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| match fs::symlink_metadata(path) {
            Ok(meta) if !meta.is_file() => not_a_file(),
            _ => e,
        })?;
    if !file.metadata()?.is_file() {
        return Err(not_a_file());
    }
    Ok(file)
}

/// Whether reading a key or process file failed because there is none that is
/// plain and whole. Any other error may pass.
pub(crate) fn is_absent(error: &io::Error) -> bool {
    use io::ErrorKind::{InvalidData, NotADirectory, NotFound};
    matches!(error.kind(), NotFound | NotADirectory | InvalidData)
}

/// Writes a temporary file and renames it over `path`, both synced, so a
/// crash leaves the old contents or the new, never a torn file. After an error
/// the old contents are still there.
fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp = dir.join(tmp_name);
    let mut file = File::create(&tmp)?;
    file.write_all(contents)?;
    file.sync_all()?;
    // Before the rename: after it only the sync can fail.
    let dir = File::open(dir)?;
    fs::rename(&tmp, path)?;
    // The new contents are in force already: only a crash of the machine could
    // still undo them.
    let synced = dir.sync_all();
    #[cfg(test)]
    let synced = synced.and(tests::refuse_sync(path));
    if let Err(e) = synced {
        log(format_args!("cannot sync after {}: {e}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    /// A fresh empty directory, removed on drop. A name left by an earlier
    /// run (a reused pid) is skipped, never cleaned.
    pub(crate) struct TempDir(pub(crate) PathBuf);

    impl TempDir {
        pub(crate) fn new(name: &str) -> Self {
            let mut n = 0u32;
            loop {
                let dir = std::env::temp_dir()
                    .join(format!("iso4-pool-{name}-{}-{n}", std::process::id()));
                match fs::create_dir(&dir) {
                    Ok(()) => return Self(dir),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
                    Err(e) => panic!("create {}: {e}", dir.display()),
                }
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The sync of the directory fails while `path` has a neighbour `refuse`.
    pub(super) fn refuse_sync(path: &Path) -> io::Result<()> {
        match path.with_file_name("refuse").exists() {
            true => Err(io::Error::from_raw_os_error(libc::EIO)),
            false => Ok(()),
        }
    }

    #[test]
    fn a_failed_sync_of_the_directory_fails_no_start() {
        let tmp = TempDir::new("nosync");
        let layout = Layout::new(&tmp.0);
        let refuse = tmp.0.join("refuse");
        fs::write(&refuse, "").unwrap();
        assert!(refuse_sync(&tmp.0.join("incarnation")).is_err());
        let limits = crate::PoolLimits {
            max_children: 1,
            fixed_ceiling_bytes: 0,
        };
        let (events, _) = std::sync::mpsc::channel();
        crate::Pool::start(layout.clone(), PathBuf::new(), limits, events).unwrap();
        // The number stands.
        let text = fs::read_to_string(tmp.0.join("incarnation")).unwrap();
        assert_eq!(text, "1\n");
        fs::remove_file(refuse).unwrap();
        assert_eq!(layout.next_incarnation().unwrap().number(), 2);
    }

    #[test]
    fn child_paths_sit_in_one_directory_per_id() {
        let layout = Layout::new("/pool");
        let id = ChildId {
            incarnation: 3,
            n: 7,
        };
        assert_eq!(layout.child_dir(id), Path::new("/pool/3.7"));
        assert_eq!(layout.socket(id), Path::new("/pool/3.7/sock"));
        assert_eq!(layout.crash(id), Path::new("/pool/3.7/crash"));
        assert_eq!(layout.key(id), Path::new("/pool/3.7/key"));
        assert_eq!(layout.process(id), Path::new("/pool/3.7/process"));
        assert_eq!(layout.lock(id), Path::new("/pool/3.7/lock"));
    }

    #[test]
    fn a_wire_id_holds_both_numbers_or_is_an_error() {
        let wire = |incarnation, n| ChildId { incarnation, n }.to_wire();
        assert_eq!(wire(3, 2).unwrap(), 0x0000_0003_0000_0002);
        let max = u64::from(u32::MAX);
        assert_eq!(wire(max, max).unwrap(), u64::MAX);
        assert!(wire(max + 1, 1).is_err());
        assert!(wire(1, max + 1).is_err());
    }

    #[test]
    fn incarnations_count_up_and_persist() {
        let tmp = TempDir::new("incarnation");
        let layout = Layout::new(&tmp.0);
        assert_eq!(layout.next_incarnation().unwrap().number(), 1);
        assert_eq!(layout.next_incarnation().unwrap().number(), 2);
        // A new Layout over the same directory continues: the number is on disk.
        let again = Layout::new(&tmp.0);
        assert_eq!(again.next_incarnation().unwrap().number(), 3);
        assert_eq!(
            fs::read_to_string(tmp.0.join("incarnation")).unwrap(),
            "3\n"
        );
        assert!(!tmp.0.join("incarnation.tmp").exists());
    }

    #[test]
    fn only_the_owner_removes_the_directory() {
        let tmp = TempDir::new("remove");
        let root = tmp.0.join("pool");
        fs::create_dir(&root).unwrap();
        let layout = Layout::new(&root);
        let old = layout.next_incarnation().unwrap().number();
        let new = layout.next_incarnation().unwrap().number();
        fs::write(layout.control(), "").unwrap();
        layout.remove(old).unwrap();
        assert!(layout.control().exists());
        assert_eq!(layout.recorded(|_| Ok(())).unwrap().1, new);
        // One that waits while it is removed gets nothing.
        let waiting = layout.recorded(|_| {
            fs::rename(root.join("incarnation.lock"), root.join("gone")).unwrap();
            fs::write(root.join("incarnation.lock"), "").unwrap();
            fs::remove_file(root.join("gone")).unwrap();
            Ok(())
        });
        assert_eq!(waiting.unwrap_err().kind(), io::ErrorKind::NotFound);
        // Another one is just taking it.
        let taking = File::open(root.join("incarnation.lock")).unwrap();
        taking.lock().unwrap();
        layout.remove(new).unwrap();
        assert!(layout.control().exists());
        taking.unlock().unwrap();
        layout.remove(new).unwrap();
        assert!(!root.exists());
        layout.remove(new).unwrap();
    }

    #[test]
    fn a_temporary_file_left_by_a_crash_is_never_read() {
        let tmp = TempDir::new("staletmp");
        fs::write(tmp.0.join("incarnation"), "4\n").unwrap();
        fs::write(tmp.0.join("incarnation.tmp"), "999999\ntorn").unwrap();
        assert_eq!(Layout::new(&tmp.0).next_incarnation().unwrap().number(), 5);
        assert_eq!(
            fs::read_to_string(tmp.0.join("incarnation")).unwrap(),
            "5\n"
        );
        assert!(!tmp.0.join("incarnation.tmp").exists());
    }

    #[test]
    fn concurrent_callers_never_share_an_incarnation() {
        let tmp = TempDir::new("concurrent");
        let mut got: Vec<u64> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| s.spawn(|| Layout::new(&tmp.0).next_incarnation().unwrap().number()))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        got.sort_unstable();
        assert_eq!(got, (1..=8).collect::<Vec<_>>());
    }

    #[test]
    fn child_ids_start_at_one_inside_an_incarnation() {
        let tmp = TempDir::new("ids");
        let layout = Layout::new(&tmp.0);
        let mut first = layout.next_incarnation().unwrap();
        assert_eq!(first.next_child().unwrap().to_string(), "1.1");
        assert_eq!(first.next_child().unwrap().to_string(), "1.2");
        let mut second = layout.next_incarnation().unwrap();
        assert_eq!(second.next_child().unwrap().to_string(), "2.1");
    }

    #[test]
    fn the_last_child_id_does_not_wrap() {
        let mut inc = Incarnation {
            number: 1,
            last_child: u64::MAX,
        };
        let err = inc.next_child().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn an_unreadable_incarnation_is_an_error_and_stays_on_disk() {
        let tmp = TempDir::new("corrupt");
        fs::write(tmp.0.join("incarnation"), "x\n").unwrap();
        let err = Layout::new(&tmp.0).next_incarnation().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            fs::read_to_string(tmp.0.join("incarnation")).unwrap(),
            "x\n"
        );
    }

    #[test]
    fn the_last_incarnation_does_not_wrap() {
        let tmp = TempDir::new("overflow");
        fs::write(tmp.0.join("incarnation"), format!("{}\n", u64::MAX)).unwrap();
        let err = Layout::new(&tmp.0).next_incarnation().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn only_child_directories_are_listed_oldest_first() {
        let tmp = TempDir::new("list");
        for name in [
            "10.1",
            "2.11",
            "2.2",
            "02.3",
            "2.x",
            "2",
            "1.1.1",
            "incarnation",
        ] {
            fs::create_dir(tmp.0.join(name)).unwrap();
        }
        let ids = Layout::new(&tmp.0).children().unwrap();
        let names: Vec<String> = ids.iter().map(ToString::to_string).collect();
        assert_eq!(names, ["2.2", "2.11", "10.1"]);
    }

    #[test]
    fn a_child_directory_is_owner_only_and_never_reused() {
        let tmp = TempDir::new("childdir");
        let layout = Layout::new(&tmp.0);
        let id = layout.next_incarnation().unwrap().next_child().unwrap();
        let dir = layout.create_child_dir(id).unwrap();
        assert_eq!(dir, tmp.0.join("1.1"));
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let err = layout.create_child_dir(id).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    }

    /// A child directory without a key file.
    fn child_dir(name: &str) -> (TempDir, Layout, ChildId) {
        let tmp = TempDir::new(name);
        let layout = Layout::new(&tmp.0);
        let id = layout.next_incarnation().unwrap().next_child().unwrap();
        layout.create_child_dir(id).unwrap();
        (tmp, layout, id)
    }

    #[test]
    fn a_key_file_reads_back_and_has_one_size_and_mode_for_all_keys() {
        let longest = "k".repeat(MAX_KEY_BYTES);
        let two_byte = "\u{e9}".repeat(MAX_KEY_BYTES / 2);
        for key in ["", "a", "a b\"c\n", &two_byte, &longest] {
            let (_tmp, layout, id) = child_dir("key");
            layout.write_key(id, key).unwrap();
            assert_eq!(layout.read_key(id).unwrap(), key);
            let meta = fs::metadata(layout.key(id)).unwrap();
            assert_eq!(meta.len(), 204);
            assert_eq!(meta.permissions().mode() & 0o777, 0o400);
            let again = layout.write_key(id, "b").unwrap_err();
            assert_eq!(again.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(layout.read_key(id).unwrap(), key);
        }
    }

    #[test]
    fn a_key_that_does_not_fit_is_refused_and_leaves_no_file() {
        let (_tmp, layout, id) = child_dir("badkey");
        let long = "k".repeat(MAX_KEY_BYTES + 1);
        for key in ["a\0b", &long] {
            let err = layout.write_key(id, key).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            assert!(!layout.key(id).exists());
        }
    }

    #[test]
    fn a_key_file_that_is_not_whole_is_an_error() {
        let whole = encode_key("ab").unwrap();
        assert_eq!(decode_key(&whole).as_deref(), Some("ab"));
        let with = |at: usize, byte: u8| {
            let mut bytes = whole.clone();
            bytes[at] = byte;
            bytes
        };
        let longer = [&whole[..], &[0]].concat();
        let too_long = [&201u32.to_be_bytes()[..], &[b'k'; 200]].concat();
        for (what, bytes) in [
            ("empty file", vec![]),
            ("torn in the length", whole[..3].to_vec()),
            ("torn in the key", whole[..5].to_vec()),
            ("torn in the padding", whole[..203].to_vec()),
            ("too large", longer),
            ("no length", with(3, 0)),
            ("a length over the file", too_long),
            ("a huge length", with(0, 0xFF)),
            ("a length short of the key", with(3, 1)),
            ("a length past the key", with(3, 3)),
            ("a padding byte", with(203, 1)),
            ("not UTF-8", with(4, 0xFF)),
        ] {
            let (_tmp, layout, id) = child_dir("notwhole");
            fs::write(layout.key(id), bytes).unwrap();
            let err = layout.read_key(id).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{what}");
        }
    }

    #[test]
    fn a_process_file_reads_back_and_only_a_whole_one_is_read() {
        let here = Place::here().unwrap();
        let peer = Peer::from_parts(77, 1 << 40).unwrap();
        let (_tmp, layout, id) = child_dir("process");
        let dir = layout.child_dir(id);
        let missing = read_process(&dir).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        layout.write_process(id, &peer, &here).unwrap();
        assert_eq!(read_process(&dir).unwrap(), (peer.clone(), here.clone()));
        let meta = fs::metadata(layout.process(id)).unwrap();
        assert_eq!(meta.len(), PROCESS_FILE_BYTES as u64);
        assert_eq!(meta.permissions().mode() & 0o777, 0o400);
        let again = layout.write_process(id, &peer, &here).unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::AlreadyExists);

        let whole = encode_process(&peer, &here);
        let with = |at: usize, byte: u8| {
            let mut bytes = whole.clone();
            bytes[at] = byte;
            bytes
        };
        for (what, bytes) in [
            ("empty file", vec![]),
            ("torn", whole[..PROCESS_FILE_BYTES - 1].to_vec()),
            ("too large", [&whole[..], b"0"].concat()),
            ("no pid", with(3, 0)),
            ("a pid out of range", with(0, 0xFF)),
            ("no boot id", with(PROCESS_FILE_BYTES - 1, b' ')),
        ] {
            fs::remove_file(layout.process(id)).unwrap();
            fs::write(layout.process(id), bytes).unwrap();
            let err = read_process(&dir).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{what}");
        }
    }

    #[test]
    fn only_a_plain_file_is_read_as_a_key_process_or_lock() {
        let here = Place::here().unwrap();
        let peer = Peer::from_parts(77, 1).unwrap();
        type Read = fn(&Layout, ChildId) -> io::Result<()>;
        let cases: [(&str, Vec<u8>, Read); 3] = [
            ("key", encode_key("ab").unwrap(), |l, id| {
                l.read_key(id).map(drop)
            }),
            ("process", encode_process(&peer, &here), |l, id| {
                read_process(&l.child_dir(id)).map(drop)
            }),
            ("lock", vec![], |l, id| {
                is_locked(&l.child_dir(id)).map(drop)
            }),
        ];
        for (name, whole, read) in cases {
            let (tmp, layout, id) = child_dir("links");
            let path = layout.child_dir(id).join(name);
            let kind = || read(&layout, id).map_err(|e| e.kind());
            if name != "lock" {
                assert_eq!(kind(), Err(io::ErrorKind::NotFound), "{name}");
            }
            fs::write(&path, &whole).unwrap();
            assert_eq!(kind(), Ok(()), "{name}");

            fs::remove_file(&path).unwrap();
            let target = tmp.0.join("target");
            fs::write(&target, whole).unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
            assert_eq!(kind(), Err(io::ErrorKind::InvalidData), "{name}");

            // A pipe without a writer would block a plain open.
            fs::remove_file(&path).unwrap();
            let pipe = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
            // SAFETY: `pipe` is a valid C string for the call.
            assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
            assert_eq!(kind(), Err(io::ErrorKind::InvalidData), "{name}");
        }
    }

    #[test]
    fn a_lock_is_held_until_its_holder_lets_go() {
        let (_tmp, layout, id) = child_dir("lock");
        let dir = layout.child_dir(id);
        assert!(!is_locked(&dir).unwrap(), "no file");
        let mut held = layout.take_lock(id).unwrap();
        assert!(is_locked(&dir).unwrap());
        // The child could fill a writable file.
        assert!(held.write(b"x").is_err());
        let meta = fs::metadata(layout.lock(id)).unwrap();
        assert_eq!((meta.len(), meta.permissions().mode() & 0o777), (0, 0o400));
        let again = layout.take_lock(id).unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::AlreadyExists);
        held.unlock().unwrap();
        assert!(!is_locked(&dir).unwrap());
        // Looking does not take it.
        assert!(!is_locked(&dir).unwrap());
    }
}
