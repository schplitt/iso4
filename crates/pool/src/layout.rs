//! The pool directory: `incarnation` (and its `.lock`) at the top, one
//! directory per child holding its `key`, `sock` and `crash` files.

use std::fmt;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use iso4_wire::frame::MAX_KEY_BYTES;

/// Every key file has this size: a locked child can see the size of any file,
/// so it must not tell keys apart.
const KEY_FILE_BYTES: usize = 4 + MAX_KEY_BYTES;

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

    /// Writes the child's key file, which must not exist yet.
    pub(crate) fn write_key(&self, id: ChildId, key: &str) -> io::Result<()> {
        let bytes = encode_key(key)?;
        File::options()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(self.key(id))?
            .write_all(&bytes)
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

    /// Takes the socket's name: a child that has not bound yet no longer can.
    /// `AlreadyExists` if it has.
    pub(crate) fn block_socket(&self, id: ChildId) -> io::Result<()> {
        File::create_new(self.socket(id)).map(drop)
    }

    /// Where a child's directory goes before its removal; [`Layout::children`]
    /// does not list it.
    pub(crate) fn dead_dir(&self, id: ChildId) -> PathBuf {
        self.root.join(format!("{id}.dead"))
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
            let Some((incarnation, n)) = name.to_str().and_then(|s| s.split_once('.')) else {
                continue;
            };
            if let (Ok(incarnation), Ok(n)) = (incarnation.parse(), n.parse()) {
                let id = ChildId { incarnation, n };
                if name.to_str() == Some(&id.to_string()) {
                    ids.push(id);
                }
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    /// The recorded incarnation (0 when none is), and the lock that keeps it
    /// from changing.
    pub(crate) fn lock(&self) -> io::Result<(File, u64)> {
        let lock = File::create(self.root.join("incarnation.lock"))?;
        lock.lock()?;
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
    /// durably before returning.
    pub fn next_incarnation(&self) -> io::Result<Incarnation> {
        let (_lock, last) = self.lock()?;
        let path = self.root.join("incarnation");
        let number = last
            .checked_add(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "incarnation overflow"))?;
        write_atomic(&path, format!("{number}\n").as_bytes())?;
        Ok(Incarnation {
            number,
            last_child: 0,
        })
    }
}

/// Whether a child can be started with this key and name it in its `Hello`.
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

/// `u32` big-endian length, the key, zeros up to [`KEY_FILE_BYTES`].
fn encode_key(key: &str) -> io::Result<Vec<u8>> {
    check_key(key)?;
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
    (whole && check_key(key).is_ok()).then(|| key.to_string())
}

/// Opens a file in a child's directory, where anything could have been put:
/// no link is followed and nothing blocks.
pub(crate) fn open_file(path: &Path) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not a file"));
    }
    Ok(file)
}

/// Writes a temporary file and renames it over `path`, both synced, so a
/// crash leaves the old contents or the new, never a torn file.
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
    fs::rename(&tmp, path)?;
    File::open(dir)?.sync_all()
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
            "1.1.dead",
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
        for key in ["a", "a b\"c\n", &two_byte, &longest] {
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
    fn a_bind_after_the_socket_name_is_taken_fails() {
        use std::os::unix::net::UnixListener;
        let (_tmp, layout, id) = child_dir("latebind");
        layout.block_socket(id).unwrap();
        let bind = || UnixListener::bind(layout.socket(id)).map(drop);
        assert_eq!(bind().unwrap_err().kind(), io::ErrorKind::AddrInUse);
        fs::rename(layout.child_dir(id), layout.dead_dir(id)).unwrap();
        assert_eq!(bind().unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_child_that_bound_first_keeps_its_directory_and_key_file() {
        use std::os::unix::net::{UnixListener, UnixStream};
        let (_tmp, layout, id) = child_dir("boundfirst");
        layout.write_key(id, "ab").unwrap();
        let _listener = UnixListener::bind(layout.socket(id)).unwrap();
        let err = layout.block_socket(id).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(layout.read_key(id).unwrap(), "ab");
        UnixStream::connect(layout.socket(id)).unwrap();
    }

    #[test]
    fn a_key_that_does_not_fit_is_refused_and_leaves_no_file() {
        let (_tmp, layout, id) = child_dir("badkey");
        let long = "k".repeat(MAX_KEY_BYTES + 1);
        for key in ["", "a\0b", &long] {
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
    fn only_a_plain_file_is_read_as_a_key() {
        let (tmp, layout, id) = child_dir("keylink");
        assert_eq!(
            layout.read_key(id).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let target = tmp.0.join("target");
        fs::write(&target, encode_key("ab").unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, layout.key(id)).unwrap();
        assert!(layout.read_key(id).is_err());

        // A pipe without a writer would block a plain open.
        fs::remove_file(layout.key(id)).unwrap();
        let path = std::ffi::CString::new(layout.key(id).to_str().unwrap()).unwrap();
        // SAFETY: `path` is a valid C string for the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        assert!(layout.read_key(id).is_err());
    }
}
