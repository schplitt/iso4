//! The activity table a supervisor hands this process: its descriptor, mapped
//! before the OS sandbox closes and written with plain memory writes from then on.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, RawFd};
use std::sync::atomic::AtomicU64;

use iso4_types::activity::{Activity, BYTES, WORDS};

/// Maps the table and closes `fd`, whatever comes of it. Without the table the
/// process serves as ever, and only its crash record says less.
pub fn map(fd: RawFd) -> Option<Activity> {
    match try_map(fd) {
        Ok(activity) => Some(activity),
        Err(e) => {
            iso4_core::log!("[iso4-v8] no activity table: {e}");
            None
        }
    }
}

fn try_map(fd: RawFd) -> io::Result<Activity> {
    // SAFETY: plain syscall; a number that is no descriptor fails.
    if fd <= libc::STDERR_FILENO || unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // SAFETY: open, and only the supervisor's `--activity-fd` names it; nothing
    // else is open beyond the first three this early.
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != BYTES as u64 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not a table"));
    }
    // SAFETY: a new shared mapping of a file of this size.
    let start = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            BYTES,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if start == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    // Swapped out, it could have a turn wait for the swap disk.
    // SAFETY: exactly the mapping above.
    #[cfg(target_os = "linux")]
    if unsafe { libc::mlock(start, BYTES) } == -1 {
        let e = io::Error::last_os_error();
        // SAFETY: as above; nothing refers to it yet.
        unsafe { libc::munmap(start, BYTES) };
        return Err(e);
    }
    // SAFETY: page-aligned, `BYTES` long and never unmapped; every access in this
    // process is atomic, the supervisor only reads, and the file keeps its size.
    let words = unsafe { &*start.cast::<[AtomicU64; WORDS]>() };
    Ok(Activity::new(words))
}
