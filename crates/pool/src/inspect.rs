//! What the system knows of another process. The caller makes sure that the pid
//! was still the same process afterwards.

use std::ffi::OsString;
use std::io;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;

/// The pid of its parent; 0 if that is in another pid namespace.
pub(crate) fn parent(pid: u32) -> io::Result<u32> {
    imp::parent(pid)
}

/// Its command line. A process that changed its title shows that instead.
pub(crate) fn arguments(pid: u32) -> io::Result<Vec<OsString>> {
    imp::arguments(pid)
}

/// The environment it was started with, each entry as `name=value`.
pub(crate) fn start_environment(pid: u32) -> io::Result<Vec<OsString>> {
    imp::start_environment(pid)
}

pub(crate) fn working_directory(pid: u32) -> io::Result<PathBuf> {
    imp::working_directory(pid)
}

/// The file it runs, by device and inode.
pub(crate) fn program(pid: u32) -> io::Result<(u64, u64)> {
    let meta = std::fs::metadata(imp::program(pid)?)?;
    Ok((meta.dev(), meta.ino()))
}

/// Strings that each end with a zero byte.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn strings(bytes: &[u8]) -> Vec<OsString> {
    let mut parts: Vec<_> = bytes.split(|b| *b == 0).collect();
    // What follows the last zero.
    if parts.last().is_some_and(|last| last.is_empty()) {
        parts.pop();
    }
    let owned = |part: &[u8]| OsString::from_vec(part.to_vec());
    parts.into_iter().map(owned).collect()
}

/// macOS's `KERN_PROCARGS2`: the count of arguments, the program's path, zeros,
/// the arguments, the environment, an empty string. Returns the last two.
#[cfg(any(target_os = "macos", test))]
fn split_procargs(bytes: &[u8]) -> Option<(Vec<OsString>, Vec<OsString>)> {
    let (count, rest) = bytes.split_first_chunk()?;
    let count = usize::try_from(i32::from_ne_bytes(*count)).ok()?;
    let path_end = rest.iter().position(|b| *b == 0)?;
    let rest = &rest[path_end..];
    let first = rest.iter().position(|b| *b != 0)?;
    let mut arguments = strings(&rest[first..]);
    if arguments.len() < count {
        return None;
    }
    let mut environment = arguments.split_off(count);
    let end = environment.iter().position(|entry| entry.is_empty());
    environment.truncate(end.unwrap_or(environment.len()));
    Some((arguments, environment))
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{io, strings, OsString, PathBuf};

    pub(super) fn parent(pid: u32) -> io::Result<u32> {
        let line = std::fs::read(format!("/proc/{pid}/stat"))?;
        // Field 4, counted from the last `)`: comm may hold spaces and `)`.
        let line = String::from_utf8_lossy(&line);
        line.rsplit_once(')')
            .and_then(|(_, rest)| rest.split_ascii_whitespace().nth(1)?.parse().ok())
            .ok_or_else(|| io::Error::other("the process record has an unknown form"))
    }

    pub(super) fn arguments(pid: u32) -> io::Result<Vec<OsString>> {
        std::fs::read(format!("/proc/{pid}/cmdline")).map(|bytes| strings(&bytes))
    }

    pub(super) fn start_environment(pid: u32) -> io::Result<Vec<OsString>> {
        std::fs::read(format!("/proc/{pid}/environ")).map(|bytes| strings(&bytes))
    }

    pub(super) fn working_directory(pid: u32) -> io::Result<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd"))
    }

    /// Leads to the file itself, also one that is deleted by now.
    pub(super) fn program(pid: u32) -> io::Result<PathBuf> {
        Ok(format!("/proc/{pid}/exe").into())
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::{io, split_procargs, OsString, PathBuf};
    use std::os::unix::ffi::OsStringExt as _;

    fn pid_info<T>(pid: u32, flavor: libc::c_int, mut info: T) -> io::Result<T> {
        let pid = libc::c_int::try_from(pid).map_err(io::Error::other)?;
        let size = std::mem::size_of::<T>() as libc::c_int;
        // SAFETY: `info` is a writable buffer of exactly `size` bytes, and any
        // bytes are valid for the two types this is called with.
        let n = unsafe { libc::proc_pidinfo(pid, flavor, 0, (&raw mut info).cast(), size) };
        if n == size {
            Ok(info)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub(super) fn parent(pid: u32) -> io::Result<u32> {
        // SAFETY: proc_bsdinfo is plain integers and byte arrays; all zeros is valid.
        let info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        pid_info(pid, libc::PROC_PIDTBSDINFO, info).map(|info| info.pbi_ppid)
    }

    fn procargs(pid: u32) -> io::Result<(Vec<OsString>, Vec<OsString>)> {
        let pid = libc::c_int::try_from(pid).map_err(io::Error::other)?;
        let mut longest: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        let mut name = [libc::CTL_KERN, libc::KERN_ARGMAX];
        // SAFETY: `longest` is writable for `len` bytes, and `name` holds two numbers.
        let result = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                2,
                (&raw mut longest).cast(),
                &raw mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut bytes = vec![0u8; usize::try_from(longest).map_err(io::Error::other)?];
        let mut len = bytes.len();
        let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        // SAFETY: `bytes` is writable for `len` bytes, and `name` holds three numbers.
        let result = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                3,
                bytes.as_mut_ptr().cast(),
                &raw mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        bytes.truncate(len);
        split_procargs(&bytes)
            .ok_or_else(|| io::Error::other("the command line has an unknown form"))
    }

    pub(super) fn arguments(pid: u32) -> io::Result<Vec<OsString>> {
        procargs(pid).map(|(arguments, _)| arguments)
    }

    pub(super) fn start_environment(pid: u32) -> io::Result<Vec<OsString>> {
        procargs(pid).map(|(_, environment)| environment)
    }

    pub(super) fn working_directory(pid: u32) -> io::Result<PathBuf> {
        // SAFETY: proc_vnodepathinfo is plain integers and byte arrays; all zeros
        // is valid.
        let info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let info = pid_info(pid, libc::PROC_PIDVNODEPATHINFO, info)?;
        let path = info.pvi_cdir.vip_path.iter().flatten();
        let path: Vec<u8> = path.map(|c| *c as u8).take_while(|b| *b != 0).collect();
        if path.is_empty() {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(PathBuf::from(OsString::from_vec(path)))
    }

    pub(super) fn program(pid: u32) -> io::Result<PathBuf> {
        let pid = libc::c_int::try_from(pid).map_err(io::Error::other)?;
        let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: `path` is writable for the length that is passed.
        let n = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
        match usize::try_from(n) {
            Ok(n) if n > 0 => path.truncate(n),
            _ => return Err(io::Error::last_os_error()),
        }
        Ok(PathBuf::from(OsString::from_vec(path)))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::{io, OsString, PathBuf};

    pub(super) fn parent(_pid: u32) -> io::Result<u32> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn arguments(_pid: u32) -> io::Result<Vec<OsString>> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn start_environment(_pid: u32) -> io::Result<Vec<OsString>> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn working_directory(_pid: u32) -> io::Result<PathBuf> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn program(_pid: u32) -> io::Result<PathBuf> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn another_process_is_read_as_it_was_started() {
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "echo; read line; exit", "a b", ""])
            .env_clear()
            .env("ONE", "a=b c")
            .current_dir(&dir)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // Right after its start its command line may still be empty.
        let mut said = child.stdout.take().unwrap();
        std::io::Read::read_exact(&mut said, &mut [0]).unwrap();
        let pid = child.id();
        let expected = ["/bin/sh", "-c", "echo; read line; exit", "a b", ""];
        assert_eq!(arguments(pid).unwrap(), expected);
        assert_eq!(start_environment(pid).unwrap(), ["ONE=a=b c"]);
        assert_eq!(working_directory(pid).unwrap(), dir);
        assert_eq!(parent(pid).unwrap(), std::process::id());
        // On macOS `/bin/sh` only starts the shell that this link names.
        let shell = if cfg!(target_os = "macos") {
            "/private/var/select/sh"
        } else {
            "/bin/sh"
        };
        let shell = std::fs::metadata(shell).unwrap();
        assert_eq!(program(pid).unwrap(), (shell.dev(), shell.ino()));
        assert_ne!(program(std::process::id()).unwrap(), program(pid).unwrap());
        child.wait().unwrap();
        assert!(arguments(pid).is_err());
        assert!(program(pid).is_err());
    }

    #[test]
    fn the_bytes_of_macos_are_split_by_the_count_of_arguments() {
        let with = |count: i32, rest: &[u8]| [&count.to_ne_bytes()[..], rest].concat();
        let split = |bytes: &[u8]| split_procargs(bytes);
        let whole = with(3, b"/bin/node\0\0\0\0node\0a b\0\0X=1\0Y=\0\0junk\0");
        let (arguments, environment) = split(&whole).unwrap();
        assert_eq!(arguments, ["node", "a b", ""]);
        assert_eq!(environment, ["X=1", "Y="]);
        assert_eq!(split(&with(3, b"/bin/node\0node\0a\0")), None);
        assert_eq!(split(&with(-1, b"/bin/node\0node\0")), None);
        assert_eq!(split(b"\0"), None);
    }
}
