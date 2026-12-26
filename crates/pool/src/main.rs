//! iso4-supervisor — keeps the sandbox process of one host object, and ends it
//! with the host. The host learns about it over `ctl.sock` in the pool
//! directory (`docs/protocol.md` §9). See DESIGN.md §17.

mod control;

use std::fs::File;
use std::io::{self, Write as _};
use std::os::fd::AsRawFd as _;
use std::path::PathBuf;
use std::process::exit;
use std::sync::mpsc::channel;

use iso4_pool::{ChildProgram, HostProcess, Layout, Pool, PoolLimits};

fn main() {
    // First, so that a host can also name the version of a program whose
    // arguments differ.
    say(iso4_wire::frame::VERSION);
    let started = start();
    match started {
        Ok((serving, host)) => {
            say("ready");
            // The pipe goes with the start: it must not outlive the host's thread.
            if let Err(e) = discard_stdout() {
                iso4_pool::log(format_args!("cannot let go of stdout: {e}"));
            }
            serving.run(&host);
        }
        Err(e) => {
            say(&format!("error: {}", e.replace('\n', " ")));
            exit(1);
        }
    }
}

/// One line of the start, on stdout.
fn say(line: &str) {
    let _ = writeln!(io::stdout(), "{line}");
}

fn start() -> Result<(control::Serving, HostProcess), String> {
    let args = Args::parse(std::env::args_os().skip(1))?;
    close_inherited().map_err(|e| format!("cannot close inherited files: {e}"))?;
    let host = HostProcess::parent()
        .map_err(|e| format!("cannot identify the host: {e}"))?
        .filter(|host| host.pid() == args.node_pid)
        .ok_or("the process of --node-pid did not start this one")?;
    detach(&host).map_err(|e| format!("cannot detach: {e}"))?;

    let layout = Layout::new(args.dir);
    let limits = PoolLimits {
        max_children: 1,
        fixed_ceiling_bytes: u64::MAX,
    };
    let program = ChildProgram {
        path: args.binary,
        warm_budget_bytes: Some(args.warm_budget_bytes),
        host_reserve_bytes: Some(args.host_reserve_bytes),
        host: Some(host.clone()),
        all_cores: true,
    };
    let (events, incoming) = channel();
    let pool = Pool::start(layout.clone(), program, limits, events)
        .map_err(|e| format!("cannot use the pool directory: {e}"))?;
    let serving = control::Serving::new(pool, incoming, layout)
        .map_err(|e| format!("cannot open the control socket: {e}"))?;
    Ok((serving, host))
}

/// Goes on in a process that is not the host's child, in a session of its own:
/// the host collects the first process at once, and a signal to its process
/// group ends nothing here. A host that is process 1 is where orphans go, so
/// there this one stays its child.
fn detach(host: &HostProcess) -> io::Result<()> {
    if host.pid() != 1 {
        // SAFETY: no other thread runs yet, so the copy is a whole process.
        match unsafe { libc::fork() } {
            -1 => return Err(io::Error::last_os_error()),
            0 => {}
            _ => exit(0),
        }
    }
    // SAFETY: plain syscall. It fails only for the leader of a process group,
    // which a new process is not.
    if unsafe { libc::setsid() } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whatever the host left open beyond the first three descriptors, a socket it
/// listens on for one, is neither this process's nor its children's.
fn close_inherited() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    const OPEN: &str = "/proc/self/fd";
    #[cfg(not(target_os = "linux"))]
    const OPEN: &str = "/dev/fd";
    let mut open = Vec::new();
    for entry in std::fs::read_dir(OPEN)? {
        let fd = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok());
        open.extend(fd.filter(|fd: &i32| *fd > 2));
    }
    for fd in open {
        // SAFETY: nothing in this process owns a descriptor yet; the one of the
        // listing is closed already.
        unsafe { libc::close(fd) };
    }
    Ok(())
}

fn discard_stdout() -> io::Result<()> {
    let null = File::options().write(true).open("/dev/null")?;
    // SAFETY: plain syscall on an open descriptor.
    match unsafe { libc::dup2(null.as_raw_fd(), libc::STDOUT_FILENO) } {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

struct Args {
    dir: PathBuf,
    binary: PathBuf,
    node_pid: u32,
    warm_budget_bytes: u64,
    host_reserve_bytes: u64,
}

impl Args {
    fn parse(mut args: impl Iterator<Item = std::ffi::OsString>) -> Result<Self, String> {
        let (mut dir, mut binary) = (None, None);
        let (mut pid, mut budget, mut reserve) = (None, None, None);
        while let Some(flag) = args.next() {
            let flag = flag.to_string_lossy().into_owned();
            let value = args.next().ok_or_else(|| format!("{flag} has no value"))?;
            let number = || {
                let text = value.to_str().and_then(|text| text.parse::<u64>().ok());
                text.ok_or_else(|| format!("{flag} must be a whole number, got {value:?}"))
            };
            match flag.as_str() {
                "--dir" => dir = Some(PathBuf::from(&value)),
                "--binary" => binary = Some(PathBuf::from(&value)),
                "--node-pid" => pid = u32::try_from(number()?).ok(),
                "--warm-budget-bytes" => budget = Some(number()?),
                "--host-reserve-bytes" => reserve = Some(number()?),
                _ => return Err(format!("unknown argument: {flag}")),
            }
        }
        let missing = |flag: &str| format!("{flag} is required");
        Ok(Self {
            dir: dir.ok_or_else(|| missing("--dir"))?,
            binary: binary.ok_or_else(|| missing("--binary"))?,
            node_pid: pid.ok_or_else(|| missing("--node-pid"))?,
            warm_budget_bytes: budget.ok_or_else(|| missing("--warm-budget-bytes"))?,
            host_reserve_bytes: reserve.ok_or_else(|| missing("--host-reserve-bytes"))?,
        })
    }
}
