//! OS sandbox for the child on Linux: Landlock file rules, no core dumps,
//! and a seccomp allow list (DESIGN.md §1.2). Nothing is applied elsewhere.

/// Set to exactly `1`, the child applies none of this.
const OFF_SWITCH: &str = "ISO4_NO_OS_SANDBOX";

/// What `lock_files` applied; `lock_syscalls` finishes it.
pub enum Sandbox {
    Off,
    NotLinux,
    #[cfg(target_os = "linux")]
    On {
        landlock_abi: i32,
        filters: [seccompiler::BpfProgram; 3],
    },
}

#[cfg(target_os = "linux")]
fn fatal(reason: &str) -> ! {
    eprintln!("[iso4-v8] fatal: {reason}; {OFF_SWITCH}=1 turns the OS sandbox off");
    std::process::exit(1);
}

/// Landlock and the core-dump limit; call before any thread exists. The
/// syscall filters are built here too, so a build error ends the child before
/// its socket exists.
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
            eprintln!("[iso4-v8] sandbox landlock=abi{landlock_abi} seccomp=on");
        }
        Sandbox::Off => eprintln!("[iso4-v8] sandbox off ({OFF_SWITCH})"),
        Sandbox::NotLinux => eprintln!("[iso4-v8] sandbox off (not linux)"),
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
        // SAFETY: zeroed sigaction plus a valid handler and flags.
        let installed = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_sigsys as *const () as libc::sighandler_t;
            action.sa_flags = libc::SA_SIGINFO;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(libc::SIGSYS, &action, std::ptr::null_mut())
        };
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

    /// The allow list (anything else traps), and two filters that answer
    /// with an error instead: `clone3` gets ENOSYS so glibc falls back to
    /// `clone`, an unlisted `madvise` advice gets EINVAL.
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
        // Unlisted advice gets EINVAL from the third filter.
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
        signo: i32,
        errno: i32,
        code: i32,
        _pad: i32,
        call_addr: *mut libc::c_void,
        syscall: i32,
        arch: u32,
    }

    /// Async-signal-safe: stack buffer, write(2), abort.
    extern "C" fn on_sigsys(_: libc::c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
        // SAFETY: the kernel passes a SIGSYS siginfo to this handler.
        let nr = unsafe { (*info.cast::<SigsysInfo>()).syscall };
        let mut line = [0u8; 96];
        let mut len = 0;
        let mut put = |bytes: &[u8]| {
            line[len..len + bytes.len()].copy_from_slice(bytes);
            len += bytes.len();
        };
        put(b"[iso4-v8] fatal: seccomp syscall=");
        let mut digits = [0u8; 11];
        let mut n = nr.unsigned_abs();
        let mut at = digits.len();
        loop {
            at -= 1;
            digits[at] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        if nr < 0 {
            put(b"-");
        }
        put(&digits[at..]);
        put(b" arch=");
        put(std::env::consts::ARCH.as_bytes());
        put(b"\n");
        // SAFETY: write and abort are async-signal-safe; the buffer is ours.
        unsafe {
            libc::write(2, line.as_ptr().cast(), len);
            libc::abort();
        }
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::process::ExitStatusExt;

    const CHILD: &str = "ISO4_TEST_HARDENING_CHILD";
    const DIR: &str = "ISO4_TEST_HARDENING_DIR";
    const TEST: &str = "a_sandboxed_child_reads_no_files_and_keeps_its_threads";

    /// Runs `TEST` alone in a fresh copy of this test binary with `CHILD=mode`.
    fn run_child(mode: &str) -> (std::process::ExitStatus, String, String) {
        let dir =
            std::env::temp_dir().join(format!("iso4-hardening-{}-{mode}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("socket dir");
        let name = format!("hardening::tests::{TEST}");
        let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
        command
            .args([name.as_str(), "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, mode)
            .env(DIR, &dir);
        if mode == "off" {
            command.env(super::OFF_SWITCH, "1");
        } else {
            command.env_remove(super::OFF_SWITCH);
        }
        let out = command.output().expect("child runs");
        std::fs::remove_dir_all(&dir).ok();
        (
            out.status,
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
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

    /// Calls `lock_files` and `lock_syscalls` as `main` does; ends with `_exit`.
    #[test]
    fn a_sandboxed_child_reads_no_files_and_keeps_its_threads() {
        if let Ok(mode) = std::env::var(CHILD) {
            let dir = std::path::PathBuf::from(std::env::var_os(DIR).expect("dir"));
            let socket = dir.join("s.sock");
            let rss_before = crate::rss::process_rss_bytes().is_some();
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
            let sandbox = super::lock_files(socket.to_str().expect("utf-8 path"));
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
            if mode == "files" {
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
            let cpu_online = std::path::Path::new("/sys/devices/system/cpu/online").exists();
            let pair = std::os::unix::net::UnixStream::pair().expect("socket pair");
            let sock = std::os::unix::net::UnixListener::bind(&socket);
            println!(
                "socket file {:?}",
                sock.map(|_| ()).map_err(|e| e.raw_os_error())
            );
            // SAFETY: getpid and getppid have no preconditions; getppid is off the list.
            let (pid, parent) = unsafe { (libc::getpid(), libc::getppid()) };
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
                        println!(
                            "rss meter kept {}",
                            !rss_before || crate::rss::process_rss_bytes().is_some()
                        );
                        0
                    }
                    "socket" => libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) as i64,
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

        let (status, stdout, stderr) = run_child("files");
        let report = format!("status {status:?}\nstdout: {stdout}\nstderr: {stderr}");
        for line in [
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
        ] {
            assert!(stdout.contains(&line), "missing {line:?}\n{report}");
        }
        assert!(
            stderr.contains("[iso4-v8] sandbox landlock=abi"),
            "{report}"
        );
        assert!(status.success(), "{report}");

        let (status, stdout, stderr) = run_child("core0");
        let report = format!("core0: status {status:?}\nstdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("core0 limit (0, 0)") && status.success(),
            "{report}"
        );

        let (status, stdout, stderr) = run_child("off");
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
        ] {
            let (status, stdout, stderr) = run_child(mode);
            let report = format!("{mode}: status {status:?}\nstdout: {stdout}\nstderr: {stderr}");
            let line = format!(
                "[iso4-v8] fatal: seccomp syscall={nr} arch={}",
                std::env::consts::ARCH
            );
            assert!(
                status.signal() == Some(libc::SIGABRT)
                    && stdout.contains("seccomp on")
                    && !stdout.contains("returned")
                    && stderr.contains(&line),
                "{report}"
            );
        }
    }
}
