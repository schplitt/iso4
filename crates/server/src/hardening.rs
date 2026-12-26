//! OS sandbox for the child on Linux: Landlock file rules, no core dumps,
//! and a seccomp allow list (DESIGN.md §1.2). Nothing is applied elsewhere.

/// Set to exactly `1`, the child applies none of this.
const OFF_SWITCH: &str = "ISO4_NO_OS_SANDBOX";

/// What `lock_files` applied; `lock_syscalls` finishes it.
pub enum Sandbox {
    Off,
    #[cfg(not(target_os = "linux"))]
    NotLinux,
    #[cfg(target_os = "linux")]
    On {
        landlock_abi: i32,
        filters: [seccompiler::BpfProgram; 3],
    },
}

#[cfg(target_os = "linux")]
fn fatal(reason: &str) -> ! {
    iso4_core::log!("[iso4-v8] fatal: {reason}; {OFF_SWITCH}=1 turns the OS sandbox off");
    std::process::exit(1);
}

/// Landlock and the core-dump limit; call before any thread exists. Builds
/// the syscall filters too, so a build error ends the child before its socket.
pub fn lock_files(socket_path: &str) -> Sandbox {
    if std::env::var_os(OFF_SWITCH).is_some_and(|v| v == "1") {
        return Sandbox::Off;
    }
    #[cfg(target_os = "linux")]
    {
        let dir = std::path::Path::new(socket_path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        linux::check_seccomp().unwrap_or_else(|e| fatal(&e));
        let filters = linux::filters().unwrap_or_else(|e| fatal(&e));
        let landlock_abi = linux::restrict_files(dir).unwrap_or_else(|e| fatal(&e));
        Sandbox::On {
            landlock_abi,
            filters,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = socket_path;
        Sandbox::NotLinux
    }
}

/// The seccomp filters on every thread, then the startup line.
pub fn lock_syscalls(sandbox: Sandbox) {
    match sandbox {
        #[cfg(target_os = "linux")]
        Sandbox::On {
            landlock_abi,
            filters,
        } => {
            linux::restrict_syscalls(filters).unwrap_or_else(|e| fatal(&e));
            iso4_core::log!("[iso4-v8] sandbox landlock=abi{landlock_abi} seccomp=on");
        }
        Sandbox::Off => iso4_core::log!("[iso4-v8] sandbox off ({OFF_SWITCH})"),
        #[cfg(not(target_os = "linux"))]
        Sandbox::NotLinux => iso4_core::log!("[iso4-v8] sandbox off (not linux)"),
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use landlock::{
        Access, AccessFs, BitFlags, CompatLevel, Compatible, PathBeneath, PathFd, PathFdError,
        Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus, ABI,
    };
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
        SeccompRule, TargetArch,
    };
    use std::collections::BTreeMap;
    use std::io;
    use std::path::Path;

    /// Files opened after the lock. A path missing on this system is skipped.
    const READ_ONLY: &[(&str, bool)] = &[
        // glibc's online-CPU count (V8's platform pool size).
        ("/sys/devices/system/cpu/online", false),
        // glibc malloc's heap-shrink check.
        ("/proc/sys/vm/overcommit_memory", false),
        // glibc and ICU local time zone.
        ("/etc/localtime", false),
        ("/usr/share/zoneinfo", true),
    ];

    pub(super) fn restrict_files(socket_dir: &Path) -> Result<i32, String> {
        // SAFETY: zeroed rlimit, filled by the kernel.
        let mut core: libc::rlimit = unsafe { std::mem::zeroed() };
        // SAFETY: valid pointer to a local rlimit.
        if unsafe { libc::getrlimit(libc::RLIMIT_CORE, &mut core) } != 0 {
            return Err(format!(
                "core dumps: getrlimit failed ({})",
                io::Error::last_os_error()
            ));
        }
        // 1, not 0: the kernel skips piped dumps only at 1. A hard limit of 0 cannot be raised.
        core.rlim_max = core.rlim_max.min(1);
        core.rlim_cur = core.rlim_max;
        // SAFETY: plain syscall on a valid struct.
        if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &core) } != 0 {
            return Err(format!(
                "core dumps: setrlimit failed ({})",
                io::Error::last_os_error()
            ));
        }

        // SAFETY: the version query takes no attribute pointer.
        let abi = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<libc::c_void>(),
                0usize,
                1u32, // LANDLOCK_CREATE_RULESET_VERSION
            )
        };
        if abi < 0 {
            return Err(format!(
                "landlock not available ({}); it needs Linux 5.13+ with landlock in the LSM list, \
                 and a container seccomp profile that allows the landlock calls",
                io::Error::last_os_error()
            ));
        }

        let err = |e: &dyn std::fmt::Display| format!("landlock: {e}");
        let mut ruleset = Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_all(ABI::V1))
            .map_err(|e| err(&e))?
            .create()
            .map_err(|e| err(&e))?
            .add_rule(PathBeneath::new(
                PathFd::new(socket_dir)
                    .map_err(|e| format!("socket directory {}: {e}", socket_dir.display()))?,
                AccessFs::MakeSock,
            ))
            .map_err(|e| err(&e))?;
        for &(path, is_dir) in READ_ONLY {
            let fd = match PathFd::new(path) {
                Ok(fd) => fd,
                Err(PathFdError::OpenCall { source, .. })
                    if source.kind() == io::ErrorKind::NotFound =>
                {
                    continue
                }
                Err(e) => return Err(err(&e)),
            };
            let access: BitFlags<AccessFs> = if is_dir {
                AccessFs::ReadFile | AccessFs::ReadDir
            } else {
                AccessFs::ReadFile.into()
            };
            ruleset = ruleset
                .add_rule(PathBeneath::new(fd, access))
                .map_err(|e| err(&e))?;
        }
        let status = ruleset.restrict_self().map_err(|e| err(&e))?;
        if status.ruleset != RulesetStatus::FullyEnforced {
            return Err("landlock: rules only partly enforced".to_string());
        }
        Ok(abi as i32)
    }

    /// Fails early, before the socket exists, when filters are unsupported.
    pub(super) fn check_seccomp() -> Result<(), String> {
        // EFAULT on the NULL filter means filters are supported (as Chromium and systemd probe).
        // SAFETY: the kernel rejects the NULL filter before installing anything.
        let probe = unsafe {
            libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                0usize,
                0usize,
                0usize,
            )
        };
        let probe_err = io::Error::last_os_error();
        if probe != -1 || probe_err.raw_os_error() != Some(libc::EFAULT) {
            return Err(format!(
                "seccomp filters not supported by this kernel ({probe_err})"
            ));
        }
        Ok(())
    }

    pub(super) fn restrict_syscalls(filters: [BpfProgram; 3]) -> Result<(), String> {
        // SAFETY: all zeros is a valid sigaction; the fields are set below.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = on_sigsys as *const () as libc::sighandler_t;
        // Thread stack: abort's SIGABRT handler would nest on the small alternate stack.
        action.sa_flags = libc::SA_SIGINFO;
        // A crash signal nesting mid-line would wait ~100 ms in report() for the
        // suspended writer below it, then die by that signal: the line would be lost.
        crate::crash::block_listed(&mut action.sa_mask);
        // SAFETY: a valid sigaction.
        let installed = unsafe { libc::sigaction(libc::SIGSYS, &action, std::ptr::null_mut()) };
        if installed != 0 {
            return Err(format!(
                "seccomp: SIGSYS handler not installed ({})",
                io::Error::last_os_error()
            ));
        }
        for filter in &filters {
            seccompiler::apply_filter_all_threads(filter)
                .map_err(|e| format!("seccomp: install failed ({e})"))?;
        }
        Ok(())
    }

    /// The allow list (anything else traps); `clone3` gets ENOSYS so glibc
    /// falls back to `clone`, an unlisted `madvise` advice gets EINVAL.
    pub(super) fn filters() -> Result<[BpfProgram; 3], String> {
        let arch =
            TargetArch::try_from(std::env::consts::ARCH).map_err(|e| format!("seccomp: {e}"))?;
        let err = |e: seccompiler::BackendError| format!("seccomp: {e}");
        let dword = |arg, op, value| {
            SeccompCondition::new(arg, SeccompCmpArgLen::Dword, op, value).map_err(err)
        };
        let any_of = |arg: u8, values: &[i32]| -> Result<Vec<SeccompRule>, String> {
            values
                .iter()
                .map(|&v| {
                    SeccompRule::new(vec![dword(arg, SeccompCmpOp::Eq, v as u32 as u64)?])
                        .map_err(err)
                })
                .collect()
        };
        let only_bits =
            |arg, allowed: i32| dword(arg, SeccompCmpOp::MaskedEq(!allowed as u32 as u64), 0);

        let mut rules: BTreeMap<i64, Vec<SeccompRule>> = ALLOWED
            .iter()
            .chain(ALLOWED_ARCH)
            .map(|&nr| (nr, vec![]))
            .collect();
        let prot = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
        let map_flags = libc::MAP_PRIVATE
            | libc::MAP_ANONYMOUS
            | libc::MAP_FIXED
            | libc::MAP_FIXED_NOREPLACE
            | libc::MAP_NORESERVE
            | libc::MAP_STACK
            // glibc 2.41+ getrandom state.
            | libc::MAP_DROPPABLE;
        let anonymous = libc::MAP_ANONYMOUS as u64;
        rules.insert(
            libc::SYS_mmap,
            vec![SeccompRule::new(vec![
                only_bits(2, prot)?,
                only_bits(3, map_flags)?,
                dword(3, SeccompCmpOp::MaskedEq(anonymous), anonymous)?,
            ])
            .map_err(err)?],
        );
        rules.insert(
            libc::SYS_mprotect,
            vec![SeccompRule::new(vec![only_bits(2, prot)?]).map_err(err)?],
        );
        // V8 tags its code pages on CPUs with memory protection keys.
        #[cfg(target_arch = "x86_64")]
        rules.insert(
            libc::SYS_pkey_mprotect,
            vec![SeccompRule::new(vec![only_bits(2, prot)?]).map_err(err)?],
        );
        // Unlisted advice gets EINVAL from the madvise filter, the second of three.
        rules.insert(libc::SYS_madvise, vec![]);
        // glibc's pthread_create flags; fork and friends do not match.
        let thread = libc::CLONE_VM
            | libc::CLONE_FS
            | libc::CLONE_FILES
            | libc::CLONE_SIGHAND
            | libc::CLONE_THREAD
            | libc::CLONE_SYSVSEM
            | libc::CLONE_SETTLS
            | libc::CLONE_PARENT_SETTID
            | libc::CLONE_CHILD_CLEARTID;
        rules.insert(
            libc::SYS_clone,
            vec![
                SeccompRule::new(vec![dword(0, SeccompCmpOp::Eq, thread as u32 as u64)?])
                    .map_err(err)?,
            ],
        );
        // Signals only to this process (abort, V8's thread wakeups).
        // SAFETY: getpid has no preconditions.
        let pid = unsafe { libc::getpid() } as u32 as u64;
        rules.insert(
            libc::SYS_tgkill,
            vec![SeccompRule::new(vec![dword(0, SeccompCmpOp::Eq, pid)?]).map_err(err)?],
        );
        // Keeps the SIGSYS handler in place.
        rules.insert(
            libc::SYS_rt_sigaction,
            vec![
                SeccompRule::new(vec![dword(0, SeccompCmpOp::Ne, libc::SIGSYS as u64)?])
                    .map_err(err)?,
            ],
        );
        // F_SETOWN and F_SETSIG would let I/O signal another process.
        rules.insert(
            libc::SYS_fcntl,
            any_of(1, &[libc::F_DUPFD_CLOEXEC, libc::F_GETFD])?,
        );
        // Read-only opens; Landlock's ABI 1 rights do not cover truncation.
        let write_flags = libc::O_ACCMODE
            | libc::O_TRUNC
            | libc::O_CREAT
            | (libc::O_TMPFILE & !libc::O_DIRECTORY);
        rules.insert(
            libc::SYS_openat,
            vec![SeccompRule::new(vec![dword(
                2,
                SeccompCmpOp::MaskedEq(write_flags as u64),
                0,
            )?])
            .map_err(err)?],
        );
        rules.insert(
            libc::SYS_prctl,
            any_of(0, &[libc::PR_SET_NAME, libc::PR_SET_VMA])?,
        );
        rules.insert(
            libc::SYS_setsockopt,
            [libc::SO_RCVTIMEO, libc::SO_SNDTIMEO]
                .iter()
                .map(|&opt| {
                    SeccompRule::new(vec![
                        dword(1, SeccompCmpOp::Eq, libc::SOL_SOCKET as u64)?,
                        dword(2, SeccompCmpOp::Eq, opt as u64)?,
                    ])
                    .map_err(err)
                })
                .collect::<Result<_, _>>()?,
        );
        rules.insert(libc::SYS_clone3, vec![]);

        let allow_list = SeccompFilter::new(rules, SeccompAction::Trap, SeccompAction::Allow, arch)
            .map_err(err)?;
        let clone3 = SeccompFilter::new(
            BTreeMap::from([(libc::SYS_clone3, vec![])]),
            SeccompAction::Allow,
            SeccompAction::Errno(libc::ENOSYS as u32),
            arch,
        )
        .map_err(err)?;
        let unlisted_advice = MADVISE
            .iter()
            .map(|&advice| dword(2, SeccompCmpOp::Ne, advice as u64))
            .collect::<Result<_, _>>()?;
        let madvise = SeccompFilter::new(
            BTreeMap::from([(
                libc::SYS_madvise,
                vec![SeccompRule::new(unlisted_advice).map_err(err)?],
            )]),
            SeccompAction::Allow,
            SeccompAction::Errno(libc::EINVAL as u32),
            arch,
        )
        .map_err(err)?;
        // Allow list last: installing a filter makes prctl and seccomp calls that it traps.
        Ok([
            clone3.try_into().map_err(err)?,
            madvise.try_into().map_err(err)?,
            allow_list.try_into().map_err(err)?,
        ])
    }

    const MADVISE: &[i32] = &[
        libc::MADV_NORMAL,
        libc::MADV_RANDOM,
        libc::MADV_SEQUENTIAL,
        libc::MADV_WILLNEED,
        libc::MADV_DONTNEED,
        libc::MADV_FREE,
        libc::MADV_DONTFORK,
        libc::MADV_DONTDUMP,
        libc::MADV_DODUMP,
        libc::MADV_HUGEPAGE,
        libc::MADV_NOHUGEPAGE,
        // MADV_GUARD_INSTALL and MADV_GUARD_REMOVE: glibc 2.42+ thread stacks.
        102,
        103,
    ];

    /// Calls without argument checks, on every architecture.
    const ALLOWED: &[i64] = &[
        libc::SYS_read,
        libc::SYS_write,
        libc::SYS_writev,
        libc::SYS_pread64,
        libc::SYS_close,
        libc::SYS_lseek,
        libc::SYS_fstat,
        libc::SYS_newfstatat,
        libc::SYS_readlinkat,
        // ICU's zoneinfo search when /etc/localtime is not a symlink.
        libc::SYS_getdents64,
        libc::SYS_munmap,
        libc::SYS_mremap,
        libc::SYS_brk,
        libc::SYS_futex,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigreturn,
        libc::SYS_sigaltstack,
        libc::SYS_set_robust_list,
        libc::SYS_rseq,
        libc::SYS_exit,
        libc::SYS_exit_group,
        libc::SYS_getpid,
        libc::SYS_gettid,
        libc::SYS_sched_yield,
        libc::SYS_sched_getaffinity,
        libc::SYS_sched_getparam,
        libc::SYS_sched_getscheduler,
        libc::SYS_clock_nanosleep,
        libc::SYS_clock_gettime,
        // vDSO fallbacks where the clock source has no vDSO support.
        libc::SYS_gettimeofday,
        // std's panic backtrace (RUST_BACKTRACE).
        libc::SYS_getcwd,
        libc::SYS_getrandom,
        libc::SYS_accept4,
        libc::SYS_recvfrom,
        libc::SYS_sendto,
        libc::SYS_shutdown,
        libc::SYS_restart_syscall,
    ];

    /// glibc's readlink, which ICU uses for /etc/localtime, and ICU's
    /// `time`, a vDSO call that falls back to the syscall.
    #[cfg(target_arch = "x86_64")]
    const ALLOWED_ARCH: &[i64] = &[libc::SYS_readlink, libc::SYS_time];

    #[cfg(target_arch = "aarch64")]
    const ALLOWED_ARCH: &[i64] = &[];

    /// The kernel's SIGSYS siginfo layout on 64-bit Linux.
    #[repr(C)]
    struct SigsysInfo {
        _signo: i32,
        _errno: i32,
        code: i32,
        _pad: i32,
        _call_addr: *mut libc::c_void,
        syscall: i32,
        _arch: u32,
    }

    /// `si_code` of a SIGSYS the filter sent.
    const SYS_SECCOMP: i32 = 1;

    /// Async-signal-safe: crash.rs's one line, then abort.
    extern "C" fn on_sigsys(_: libc::c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
        // SAFETY: the kernel passes a siginfo to an SA_SIGINFO handler.
        let info = unsafe { &*info.cast::<SigsysInfo>() };
        crate::crash::on_seccomp((info.code == SYS_SECCOMP).then_some(info.syscall));
        // SAFETY: abort is async-signal-safe and never returns.
        unsafe { libc::abort() }
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
    use iso4_core::{Engine, EngineOptions};
    use iso4_pool::{ChildId, Layout};
    use iso4_wire::frame::MAX_KEY_BYTES;
    use std::io::{Read, Write};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::process::ExitStatusExt;
    use std::sync::atomic::{AtomicI32, Ordering};

    const CHILD: &str = "ISO4_TEST_HARDENING_CHILD";
    const DIR: &str = "ISO4_TEST_HARDENING_DIR";
    const NEIGHBOUR: &str = "ISO4_TEST_HARDENING_NEIGHBOUR";
    const TEST: &str = "a_sandboxed_child_reads_no_files_and_keeps_its_threads";

    /// The files of a child that nothing but the pool may touch.
    fn files(layout: &Layout, id: ChildId) -> [std::path::PathBuf; 3] {
        [layout.key(id), layout.process(id), layout.lock(id)]
    }

    /// A child's directory as the pool makes it, and what [`files`] hold.
    fn child_dir(layout: &Layout, id: ChildId, key: &str) -> (std::path::PathBuf, [Vec<u8>; 3]) {
        let dir = layout.create_child_dir(id).expect("child dir");
        let mut held = (key.len() as u32).to_be_bytes().to_vec();
        held.extend(key.as_bytes());
        held.resize(4 + MAX_KEY_BYTES, 0);
        let process = vec![b'0' + id.n as u8; 56];
        let held = [held, process, vec![]];
        for (path, held) in files(layout, id).iter().zip(&held) {
            let mut options = std::fs::File::options();
            let file = options.write(true).create_new(true).mode(0o400);
            let mut file = file.open(path).expect("read-only file");
            file.write_all(held).expect("read-only file");
        }
        std::fs::File::create(layout.crash(id)).expect("crash file");
        (dir, held)
    }

    /// Runs `TEST` alone in a fresh copy of this test binary with `CHILD=mode`.
    /// Returns its status, stdout, stderr and crash file.
    fn run_child(mode: &str) -> (std::process::ExitStatus, String, String, String) {
        let pool =
            std::env::temp_dir().join(format!("iso4-hardening-{}-{mode}", std::process::id()));
        std::fs::create_dir_all(&pool).expect("pool dir");
        let layout = Layout::new(&pool);
        let mut incarnation = layout.next_incarnation().expect("incarnation");
        let id = incarnation.next_child().expect("child id");
        let (dir, own) = child_dir(&layout, id, "k");
        let their_id = incarnation.next_child().expect("child id");
        let (neighbour, their) = child_dir(&layout, their_id, "another, longer key");
        let theirs = std::os::unix::net::UnixListener::bind(layout.socket(their_id))
            .expect("neighbour socket");
        theirs.set_nonblocking(true).expect("nonblocking");
        let name = format!("hardening::tests::{TEST}");
        let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
        command
            .args([name.as_str(), "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, mode)
            .env(DIR, &dir)
            .env(NEIGHBOUR, &neighbour);
        if mode == "off" {
            command.env(super::OFF_SWITCH, "1");
        } else {
            command.env_remove(super::OFF_SWITCH);
        }
        let lock = std::fs::File::open(layout.lock(id)).expect("lock file");
        lock.try_lock().expect("a free lock");
        let out = command.stdin(lock).output();
        let crash = std::fs::read_to_string(layout.crash(id)).unwrap_or_default();
        let reached = theirs.accept().map(|_| ()).map_err(|e| e.kind());
        let files = [id, their_id].map(|id| {
            files(&layout, id).map(|path| {
                let mode = std::fs::metadata(&path).map(|m| m.permissions().mode() & 0o777);
                (std::fs::read(&path).ok(), mode.ok())
            })
        });
        // Before the asserts: a failed one leaves nothing behind.
        std::fs::remove_dir_all(&pool).ok();
        let out = out.expect("child runs");
        assert_eq!(reached, Err(std::io::ErrorKind::WouldBlock), "{mode}");
        let written = [own, their].map(|held| held.map(|held| (Some(held), Some(0o400))));
        assert_eq!(files, written, "{mode}");
        (
            out.status,
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            crash,
        )
    }

    fn core_limit() -> (u64, u64) {
        // SAFETY: zeroed rlimit, filled by the kernel.
        let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
        // SAFETY: valid pointer to a local rlimit.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_CORE, &mut limit) }, 0);
        (limit.rlim_cur, limit.rlim_max)
    }

    fn no_new_privs() -> i32 {
        // SAFETY: plain prctl query.
        unsafe { libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) }
    }

    fn open_err(path: &str) -> Result<(), Option<i32>> {
        std::fs::File::open(path)
            .map(|_| ())
            .map_err(|e| e.raw_os_error())
    }

    /// The errno of the last probe's open of `/etc/passwd`; -1 = no answer yet.
    static PROBE: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn probe_passwd(_: libc::c_int) {
        // SAFETY: open, close and errno are async-signal-safe.
        let errno = unsafe {
            let fd = libc::open(c"/etc/passwd".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
            if fd >= 0 {
                libc::close(fd);
                0
            } else {
                *libc::__errno_location()
            }
        };
        PROBE.store(errno, Ordering::SeqCst);
    }

    /// This process's thread ids, read through a `/proc/self/task` fd opened before the lock.
    fn tids(task_dir: i32) -> Vec<i32> {
        let mut out = vec![];
        // SAFETY: `task_dir` is an open directory; the dup is closed by closedir.
        unsafe {
            let stream = libc::fdopendir(libc::dup(task_dir));
            assert!(!stream.is_null(), "fdopendir");
            libc::rewinddir(stream);
            loop {
                let entry = libc::readdir(stream);
                if entry.is_null() {
                    break;
                }
                let name = std::ffi::CStr::from_ptr((*entry).d_name.as_ptr());
                if let Some(tid) = name.to_str().ok().and_then(|n| n.parse().ok()) {
                    out.push(tid);
                }
            }
            libc::closedir(stream);
        }
        out
    }

    /// Opens `/etc/passwd` on each thread in `after` but not in `before`, from a
    /// signal handler; returns how many threads there were and how many got EACCES.
    fn probe_new_threads(before: &[i32], after: &[i32]) -> (usize, usize) {
        // SAFETY: zeroed sigaction plus a valid handler.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = probe_passwd as *const () as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            assert_eq!(
                libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut()),
                0
            );
        }
        // SAFETY: getpid has no preconditions.
        let pid = unsafe { libc::getpid() };
        let new: Vec<i32> = after
            .iter()
            .copied()
            .filter(|t| !before.contains(t))
            .collect();
        let mut denied = 0;
        for &tid in &new {
            PROBE.store(-1, Ordering::SeqCst);
            // SAFETY: a signal to a thread of this process, with a handler installed.
            unsafe { libc::syscall(libc::SYS_tgkill, pid, tid, libc::SIGUSR1) };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while PROBE.load(Ordering::SeqCst) == -1 && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            if PROBE.load(Ordering::SeqCst) == libc::EACCES {
                denied += 1;
            }
        }
        (new.len(), denied)
    }

    /// Runs the server's startup order (crash file, preload, lock_files, start,
    /// bind, lock_syscalls), then the mode's checks; ends with `_exit`.
    #[test]
    fn a_sandboxed_child_reads_no_files_and_keeps_its_threads() {
        if let Ok(mode) = std::env::var(CHILD) {
            let dir = std::path::PathBuf::from(std::env::var_os(DIR).expect("dir"));
            let socket = dir.join("sock");
            let socket_path = socket.to_str().expect("utf-8 path");
            crate::crash::install(socket_path, Some("k"));
            let preloaded = Engine::preload(EngineOptions {
                on_fatal: Some(crate::crash::on_fatal),
                ..EngineOptions::default()
            })
            .expect("preload");
            // SAFETY: a valid path; the fd stays open for the process's life.
            let task_dir = unsafe {
                libc::open(
                    c"/proc/self/task".as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            assert!(task_dir >= 0, "open /proc/self/task");
            let threads_before = tids(task_dir);
            if mode == "core0" {
                let zero = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                // SAFETY: plain syscall on a valid struct; lowering needs no privilege.
                assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_CORE, &zero) }, 0);
            }
            let core_before = core_limit();
            let no_new_privs_before = no_new_privs();
            let sandbox = super::lock_files(socket_path);
            if mode == "off" {
                super::lock_syscalls(sandbox);
                println!(
                    "off no_new_privs kept {}",
                    no_new_privs() == no_new_privs_before
                );
                println!("off core limit kept {}", core_limit() == core_before);
                std::io::stdout().flush().ok();
                // SAFETY: ends the process; nothing after this runs.
                unsafe { libc::_exit(0) }
            }
            if mode == "core0" {
                println!("core0 limit {:?}", core_limit());
                std::io::stdout().flush().ok();
                // SAFETY: ends the process; nothing after this runs.
                unsafe { libc::_exit(0) }
            }
            let engine = preloaded.start().expect("start");
            if mode == "files" {
                let (threads, denied) = probe_new_threads(&threads_before, &tids(task_dir));
                println!("start threads {threads} denied {denied}");
                println!(
                    "start threads all denied {}",
                    threads > 0 && denied == threads
                );
                println!(
                    "capacity limit read {}",
                    engine.capacity().container_limit_bytes.is_some()
                );
                println!("no_new_privs {}", no_new_privs());
                let core = core_limit();
                println!("core limit {core:?} from {core_before:?}");
                println!(
                    "core limit ok {}",
                    core.1 == core_before.1.min(1) && core.0 == core.1
                );
                println!("passwd {:?}", open_err("/etc/passwd"));
                let reg = std::fs::File::create(dir.join("file")).map(|_| ());
                println!("regular file {:?}", reg.map_err(|e| e.raw_os_error()));
                let later = std::thread::spawn(|| open_err("/etc/passwd")).join();
                println!("later thread passwd {later:?}");
                let localtime = std::path::Path::new("/etc/localtime").exists();
                println!(
                    "localtime readable {}",
                    !localtime || open_err("/etc/localtime").is_ok()
                );
            }
            let theirs = std::path::PathBuf::from(std::env::var_os(NEIGHBOUR).expect("neighbour"));
            let c_path = |path: std::path::PathBuf| {
                std::ffi::CString::new(path.into_os_string().into_encoded_bytes()).expect("path")
            };
            let own_crash = c_path(dir.join("crash"));
            // The modes that try a file name it: `key_write`, `lock_write`.
            let (file, attempt) = mode.split_once('_').unwrap_or_default();
            let own_file = c_path(dir.join(file));
            // SAFETY: zeroed address, filled below.
            let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
            address.sun_family = libc::AF_UNIX as libc::sa_family_t;
            let their_socket = c_path(theirs.join("sock"));
            for (to, from) in address.sun_path.iter_mut().zip(their_socket.as_bytes()) {
                *to = *from as libc::c_char;
            }
            let address_len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
            // Made before the lock: only the connect is in question.
            // SAFETY: plain syscall.
            let unconnected = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
            let cpu_online = std::path::Path::new("/sys/devices/system/cpu/online").exists();
            let pair = std::os::unix::net::UnixStream::pair().expect("socket pair");
            let sock = std::os::unix::net::UnixListener::bind(&socket);
            println!(
                "socket file {:?}",
                sock.map(|_| ()).map_err(|e| e.raw_os_error())
            );
            // SAFETY: getpid and getppid have no preconditions; getppid is off the list.
            let (pid, parent) = unsafe { (libc::getpid(), libc::getppid()) };
            // Made before the filter, so only TSYNC covers it.
            let mut parked = (mode == "thread").then(|| {
                let (go, wait) = std::sync::mpsc::channel::<()>();
                let thread = std::thread::spawn(move || {
                    let _ = wait.recv();
                    // SAFETY: plain syscall; a denied one ends the process first.
                    unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) as i64 }
                });
                (go, thread)
            });
            super::lock_syscalls(sandbox);
            println!("seccomp on");
            std::io::stdout().flush().ok();
            // SAFETY: a denied call ends the process before the kernel reads its
            // arguments; the calls in "files" get valid ones.
            let rc = unsafe {
                match mode.as_str() {
                    "files" => {
                        let rc = libc::syscall(libc::SYS_clone3, std::ptr::null::<u8>(), 0usize);
                        println!(
                            "clone3 {rc} {:?}",
                            std::io::Error::last_os_error().raw_os_error()
                        );
                        let joined = std::thread::spawn(|| 7).join();
                        println!("thread {joined:?}");
                        let page = libc::mmap(
                            std::ptr::null_mut(),
                            4096,
                            libc::PROT_READ | libc::PROT_WRITE,
                            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                            -1,
                            0,
                        );
                        let rc = libc::madvise(page, 4096, libc::MADV_COLD);
                        println!(
                            "madvise cold {rc} {:?}",
                            std::io::Error::last_os_error().raw_os_error()
                        );
                        let rc = libc::madvise(page, 4096, libc::MADV_DONTNEED);
                        println!("madvise dontneed {rc}");
                        let mut buf = [0u8; 64];
                        let online = std::fs::File::open("/sys/devices/system/cpu/online")
                            .and_then(|mut f| f.read(&mut buf));
                        println!(
                            "cpu online read {}",
                            !cpu_online || online.is_ok_and(|n| n > 0)
                        );
                        let clone = pair.0.try_clone().map(|_| ());
                        println!("socket clone {:?}", clone.map_err(|e| e.raw_os_error()));
                        let second = Some(std::time::Duration::from_secs(1));
                        let timeouts = pair
                            .0
                            .set_read_timeout(second)
                            .and_then(|()| pair.0.set_write_timeout(second));
                        println!(
                            "socket timeouts {:?}",
                            timeouts.map_err(|e| e.raw_os_error())
                        );
                        let named = std::thread::Builder::new()
                            .name("iso4-named".to_string())
                            .spawn(|| 7)
                            .map(|handle| handle.join());
                        println!("named thread {named:?}");
                        println!("cwd {}", std::env::current_dir().is_ok());
                        for name in ["exe", "cwd"] {
                            let path = format!("/proc/{parent}/{name}");
                            let link = std::fs::read_link(&path).map(|_| ());
                            println!(
                                "parent {name} readlink {:?} open {:?}",
                                link.map_err(|e| e.raw_os_error()),
                                open_err(&path)
                            );
                        }
                        let own = std::fs::read_link("/proc/self/exe").map(|_| ());
                        println!("self exe readlink {:?}", own.map_err(|e| e.raw_os_error()));
                        for (what, dir) in [("own", &dir), ("their", &theirs)] {
                            let list = std::fs::read_dir(dir).map(|_| ());
                            println!("{what} dir list {:?}", list.map_err(|e| e.raw_os_error()));
                            for file in ["key", "process", "lock"] {
                                let path = c_path(dir.join(file));
                                let mut stat: libc::stat = std::mem::zeroed();
                                println!(
                                    "{what} {file} read {:?} stat {} size {}",
                                    open_err(dir.join(file).to_str().expect("utf-8")),
                                    libc::stat(path.as_ptr(), &mut stat),
                                    stat.st_size,
                                );
                            }
                        }
                        println!("rss meter kept {}", engine.stats().rss_bytes > 0);
                        0
                    }
                    "socket" => libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) as i64,
                    "thread" => {
                        let (go, thread) = parked.take().expect("parked thread");
                        go.send(()).expect("thread waits");
                        thread.join().unwrap_or(-1)
                    }
                    "connect" => {
                        libc::connect(unconnected, (&raw const address).cast(), address_len) as i64
                    }
                    "kill" => libc::kill(parent, 0) as i64,
                    // Its stdin is its lock.
                    "flock" => libc::flock(0, libc::LOCK_UN) as i64,
                    // A SIGSYS the filter did not send.
                    "sigsys" => libc::syscall(libc::SYS_tgkill, pid, libc::gettid(), libc::SIGSYS),
                    "execve" => {
                        let path = c"/bin/true";
                        let argv = [path.as_ptr(), std::ptr::null()];
                        libc::execv(path.as_ptr(), argv.as_ptr()) as i64
                    }
                    "mmap_shared" => libc::mmap(
                        std::ptr::null_mut(),
                        4096,
                        libc::PROT_READ,
                        libc::MAP_SHARED | libc::MAP_ANONYMOUS,
                        -1,
                        0,
                    ) as i64,
                    "mmap_file" => libc::mmap(
                        std::ptr::null_mut(),
                        4096,
                        libc::PROT_READ,
                        libc::MAP_PRIVATE,
                        0,
                        0,
                    ) as i64,
                    "mprotect" => libc::mprotect(
                        std::ptr::null_mut(),
                        0,
                        libc::PROT_READ | libc::PROT_GROWSDOWN,
                    ) as i64,
                    "clone" => libc::syscall(libc::SYS_clone, libc::SIGCHLD, 0, 0, 0, 0),
                    "tgkill" => libc::syscall(libc::SYS_tgkill, parent, parent, 0),
                    "fcntl" => libc::fcntl(1, libc::F_SETOWN, pid) as i64,
                    "rt_sigaction" => {
                        let mut old: libc::sigaction = std::mem::zeroed();
                        libc::sigaction(libc::SIGSYS, std::ptr::null(), &mut old) as i64
                    }
                    "openat" => {
                        libc::open(c"/etc/localtime".as_ptr(), libc::O_RDONLY | libc::O_TRUNC)
                            as i64
                    }
                    "prctl" => libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) as i64,
                    "setsockopt" => {
                        let one: libc::c_int = 1;
                        libc::setsockopt(
                            -1,
                            libc::SOL_SOCKET,
                            libc::SO_KEEPALIVE,
                            (&one as *const libc::c_int).cast(),
                            4,
                        ) as i64
                    }
                    _ if attempt == "write" => libc::open(own_file.as_ptr(), libc::O_WRONLY) as i64,
                    _ if attempt == "truncate" => {
                        libc::open(own_file.as_ptr(), libc::O_RDONLY | libc::O_TRUNC) as i64
                    }
                    _ if attempt == "delete" => {
                        libc::syscall(libc::SYS_unlinkat, libc::AT_FDCWD, own_file.as_ptr(), 0)
                    }
                    _ if attempt == "replace" => libc::syscall(
                        libc::SYS_renameat,
                        libc::AT_FDCWD,
                        own_crash.as_ptr(),
                        libc::AT_FDCWD,
                        own_file.as_ptr(),
                    ),
                    _ if attempt == "chmod" => {
                        libc::syscall(libc::SYS_fchmodat, libc::AT_FDCWD, own_file.as_ptr(), 0o777)
                    }
                    _ => unreachable!(),
                }
            };
            if mode != "files" {
                println!("{mode} returned {rc}");
            }
            std::io::stdout().flush().ok();
            // SAFETY: ends the process; nothing after this runs.
            unsafe { libc::_exit(0) }
        }

        let (status, stdout, stderr, crash) = run_child("files");
        let report = format!("status {status:?}\nstdout: {stdout}\nstderr: {stderr}");
        for line in [
            "start threads all denied true".to_string(),
            "capacity limit read true".to_string(),
            "no_new_privs 1".to_string(),
            "core limit ok true".to_string(),
            format!("passwd Err(Some({}))", libc::EACCES),
            format!("regular file Err(Some({}))", libc::EACCES),
            format!("later thread passwd Ok(Err(Some({})))", libc::EACCES),
            "localtime readable true".to_string(),
            "socket file Ok(())".to_string(),
            "seccomp on".to_string(),
            format!("clone3 -1 Some({})", libc::ENOSYS),
            "thread Ok(7)".to_string(),
            format!("madvise cold -1 Some({})", libc::EINVAL),
            "madvise dontneed 0".to_string(),
            "cpu online read true".to_string(),
            "socket clone Ok(())".to_string(),
            "socket timeouts Ok(())".to_string(),
            "named thread Ok(Ok(7))".to_string(),
            "cwd true".to_string(),
            "rss meter kept true".to_string(),
            format!(
                "parent exe readlink Err(Some({0})) open Err(Some({0}))",
                libc::EACCES
            ),
            format!(
                "parent cwd readlink Err(Some({0})) open Err(Some({0}))",
                libc::EACCES
            ),
            "self exe readlink Ok(())".to_string(),
            // Sizes show; names and contents do not.
            format!("own dir list Err(Some({}))", libc::EACCES),
            format!("own key read Err(Some({})) stat 0 size 204", libc::EACCES),
            format!(
                "own process read Err(Some({})) stat 0 size 56",
                libc::EACCES
            ),
            format!("own lock read Err(Some({})) stat 0 size 0", libc::EACCES),
            format!("their dir list Err(Some({}))", libc::EACCES),
            format!("their key read Err(Some({})) stat 0 size 204", libc::EACCES),
            format!(
                "their process read Err(Some({})) stat 0 size 56",
                libc::EACCES
            ),
            format!("their lock read Err(Some({})) stat 0 size 0", libc::EACCES),
        ] {
            assert!(stdout.contains(&line), "missing {line:?}\n{report}");
        }
        assert!(
            stderr.contains("[iso4-v8] sandbox landlock=abi"),
            "{report}"
        );
        assert!(
            status.success() && crash.is_empty(),
            "{report}\ncrash: {crash}"
        );

        let (status, stdout, stderr, _) = run_child("core0");
        let report = format!("core0: status {status:?}\nstdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("core0 limit (0, 0)") && status.success(),
            "{report}"
        );

        let (status, stdout, stderr, _) = run_child("off");
        let report = format!("off: status {status:?}\nstdout: {stdout}\nstderr: {stderr}");
        for line in ["off no_new_privs kept true", "off core limit kept true"] {
            assert!(stdout.contains(line), "missing {line:?}\n{report}");
        }
        assert!(
            stderr.contains("[iso4-v8] sandbox off (ISO4_NO_OS_SANDBOX)") && status.success(),
            "{report}"
        );

        for (mode, nr) in [
            ("socket", libc::SYS_socket),
            ("thread", libc::SYS_socket),
            ("execve", libc::SYS_execve),
            ("mmap_shared", libc::SYS_mmap),
            ("mmap_file", libc::SYS_mmap),
            ("mprotect", libc::SYS_mprotect),
            ("clone", libc::SYS_clone),
            ("tgkill", libc::SYS_tgkill),
            ("fcntl", libc::SYS_fcntl),
            ("rt_sigaction", libc::SYS_rt_sigaction),
            ("openat", libc::SYS_openat),
            ("prctl", libc::SYS_prctl),
            ("setsockopt", libc::SYS_setsockopt),
            ("connect", libc::SYS_connect),
            ("kill", libc::SYS_kill),
            ("key_write", libc::SYS_openat),
            ("key_truncate", libc::SYS_openat),
            ("key_delete", libc::SYS_unlinkat),
            ("key_replace", libc::SYS_renameat),
            ("key_chmod", libc::SYS_fchmodat),
            ("process_write", libc::SYS_openat),
            ("process_truncate", libc::SYS_openat),
            ("process_delete", libc::SYS_unlinkat),
            ("process_replace", libc::SYS_renameat),
            ("process_chmod", libc::SYS_fchmodat),
            ("flock", libc::SYS_flock),
            ("lock_write", libc::SYS_openat),
            ("lock_truncate", libc::SYS_openat),
            ("lock_delete", libc::SYS_unlinkat),
            ("lock_replace", libc::SYS_renameat),
            ("lock_chmod", libc::SYS_fchmodat),
        ] {
            let (status, stdout, stderr, crash) = run_child(mode);
            let report = format!(
                "{mode}: status {status:?}\nstdout: {stdout}\nstderr: {stderr}\ncrash: {crash}"
            );
            let line = format!(
                "[iso4-v8] fatal cause=seccomp syscall={nr} arch={} key=\"k\"\n",
                std::env::consts::ARCH
            );
            assert!(
                status.signal() == Some(libc::SIGABRT)
                    && stdout.contains("seccomp on")
                    && !stdout.contains("returned")
                    && crash == line
                    && stderr.matches("fatal cause=").count() == 1
                    && stderr.contains(&line),
                "{report}"
            );
        }

        let (status, stdout, stderr, crash) = run_child("sigsys");
        let report = format!(
            "sigsys: status {status:?}\nstdout: {stdout}\nstderr: {stderr}\ncrash: {crash}"
        );
        let line = "[iso4-v8] fatal cause=SIGSYS key=\"k\"\n";
        assert!(
            status.signal() == Some(libc::SIGABRT)
                && stdout.contains("seccomp on")
                && !stdout.contains("returned")
                && crash == line
                && stderr.matches("fatal cause=").count() == 1
                && stderr.contains(line)
                && !stderr.contains("syscall="),
            "{report}"
        );
    }
}
