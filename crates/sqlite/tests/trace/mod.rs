//! The paths that one thread asks the system to open with [`CALLS`], also when the C
//! library asks and when the call then fails. A second thread writes them down.

use std::ffi::{c_int, c_long, CStr};
use std::fs::File;
use std::mem::offset_of;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::fs::FileExt as _;
use std::sync::{Arc, Mutex};

use libc::{sock_filter, sock_fprog};

pub struct Trace(Arc<Mutex<Vec<String>>>);

impl Trace {
    pub fn start() -> Self {
        let (tell, told) = std::sync::mpsc::channel();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let into = Arc::clone(&seen);
        // Started before the watch, which new threads would inherit.
        std::thread::spawn(move || {
            let calls = told.recv().unwrap();
            let memory = File::open("/proc/self/mem").unwrap();
            while let_go_on(&calls, &memory, &into) {}
        });
        tell.send(watch_this_thread()).unwrap();
        Self(seen)
    }

    /// The paths since the last time.
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

/// The calls that open a file by its path, and which argument is the path. ARM64 has
/// only the last two.
const CALLS: &[(c_long, usize)] = &[
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_open, 0),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_creat, 0),
    (libc::SYS_openat, 1),
    (libc::SYS_openat2, 1),
];

/// Where the stopped calls can be read. Once it is closed, such a call fails.
fn watch_this_thread() -> OwnedFd {
    let step = |code: u32, k: u32, jt: u8| sock_filter {
        code: code as u16,
        jt,
        jf: 0,
        k,
    };
    let number = offset_of!(libc::seccomp_data, nr) as u32;
    let mut steps = vec![step(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, number, 0)];
    for (i, (call, _)) in CALLS.iter().enumerate() {
        // To the last step, past the calls after this one and the step that allows.
        let to_last = (CALLS.len() - i) as u8;
        let equal = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
        steps.push(step(equal, *call as u32, to_last));
    }
    let end = libc::BPF_RET | libc::BPF_K;
    steps.push(step(end, libc::SECCOMP_RET_ALLOW, 0));
    steps.push(step(end, libc::SECCOMP_RET_USER_NOTIF, 0));
    let program = sock_fprog {
        len: steps.len() as u16,
        filter: steps.as_mut_ptr(),
    };
    // SAFETY: takes numbers; without new rights a process may set a filter for itself.
    let set = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: `program` points to `steps`; the system copies both.
    let calls = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
            &raw const program,
        )
    };
    // Red on such a system, so that nobody believes the paths were seen.
    assert!(
        calls >= 0,
        "this system or container does not let the test watch its own calls: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: the system just made it, for us alone.
    unsafe { OwnedFd::from_raw_fd(calls as c_int) }
}

/// Waits for one stopped call, writes down its path or why it cannot be read, and lets the
/// call go on. `false` if the system answers `NotFound`.
fn let_go_on(calls: &OwnedFd, memory: &File, seen: &Mutex<Vec<String>>) -> bool {
    let calls = calls.as_raw_fd();
    // SAFETY: plain numbers; the system wants them zero.
    let mut call: libc::seccomp_notif = unsafe { std::mem::zeroed() };
    // SAFETY: the system fills `call`.
    if unsafe { libc::ioctl(calls, libc::SECCOMP_IOCTL_NOTIF_RECV, &raw mut call) } != 0 {
        let error = std::io::Error::last_os_error();
        match error.kind() {
            std::io::ErrorKind::Interrupted => return true,
            std::io::ErrorKind::NotFound => return false,
            _ => panic!("{error}"),
        }
    }
    let number = c_long::from(call.data.nr);
    let (_, path) = CALLS.iter().find(|(n, _)| *n == number).unwrap();
    // Read by the system, so that a bad address is an error here and not a crash.
    let mut bytes = [0; libc::PATH_MAX as usize];
    let path = match memory.read_at(&mut bytes, call.data.args[*path]) {
        Ok(read) => CStr::from_bytes_until_nul(&bytes[..read])
            .map_or("a path without an end".into(), |path| {
                path.to_string_lossy()
            }),
        Err(e) => format!("an unreadable path: {e}").into(),
    };
    seen.lock().unwrap().push(path.into_owned());
    let answer = libc::seccomp_notif_resp {
        id: call.id,
        val: 0,
        error: 0,
        flags: libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32,
    };
    // SAFETY: the system reads `answer`.
    let sent = unsafe { libc::ioctl(calls, libc::SECCOMP_IOCTL_NOTIF_SEND, &raw const answer) };
    assert_eq!(sent, 0, "{}", std::io::Error::last_os_error());
    true
}
