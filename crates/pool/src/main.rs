//! iso4-supervisor — keeps the sandbox process of one app, and ends it with the
//! app. The app's sandbox objects join over `ctl.sock` in the pool directory
//! (`docs/protocol.md` §9). See DESIGN.md §17.

mod control;
mod join;

use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, Write as _};
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::sync::mpsc::channel;

use iso4_pool::{
    open_private, App, Caller, ChildProgram, HostFacts, HostProcess, Layout, Pool, PoolLimits,
    Settings, NO_OS_SANDBOX,
};

/// Each try means that another supervisor has just removed the directory.
const OWN_TRIES: usize = 100;

fn main() {
    // First, so that a host can also name the version of a program whose
    // arguments differ.
    say(iso4_wire::frame::VERSION);
    match start() {
        Ok(Start::Ready(serving, dir, _lock)) => {
            say(&format!("ready\n{dir}"));
            // The pipe goes with the start: it must not outlive the host's thread.
            if let Err(e) = discard_stdout() {
                iso4_pool::log(format_args!("cannot let go of stdout: {e}"));
            }
            serving.run();
        }
        Ok(Start::Running(dir)) => say(&format!("running\n{dir}")),
        Ok(Start::OtherVersion(version)) => say(&format!("other\nversion {version}")),
        Ok(Start::Unclear(reason)) => {
            say(&format!("unclear\nreason {}", reason.replace('\n', " ")));
        }
        Err(e) => {
            say(&format!("error: {}", e.replace('\n', " ")));
            exit(1);
        }
    }
}

/// How a start ends that did not fail.
enum Start {
    /// This process has the directory as long as the file is open.
    Ready(Box<control::Serving>, Named, File),
    /// Another supervisor has it.
    Running(Named),
    /// A process of this other version still runs in it, without a supervisor.
    OtherVersion(String),
    /// Nothing may be shared, for this reason.
    Unclear(String),
}

/// The directory, as the start lines tell it.
#[derive(Clone)]
struct Named {
    path: PathBuf,
    app: Option<String>,
}

impl fmt::Display for Named {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "dir {}", self.path.display())?;
        match &self.app {
            Some(app) => write!(f, "\napp {app}"),
            None => Ok(()),
        }
    }
}

enum Directory {
    Given(Named),
    /// The app's own one below this.
    Of(App, PathBuf),
}

/// Lines of the start, on stdout.
fn say(line: &str) {
    let _ = writeln!(io::stdout(), "{line}");
}

fn start() -> Result<Start, String> {
    let mut args = Args::parse(std::env::args_os().skip(1))?;
    close_inherited().map_err(|e| format!("cannot close inherited files: {e}"))?;
    let host = HostProcess::parent()
        .map_err(|e| format!("cannot identify the host: {e}"))?
        .filter(|host| host.pid() == args.node_pid)
        .ok_or("the process of --node-pid did not start this one")?;
    // Relative ones start from here, and this process is about to move.
    let absolute = |path: &Path| {
        std::path::absolute(path).map_err(|e| format!("cannot use {}: {e}", path.display()))
    };
    // A bare name is looked up on the PATH.
    if args.binary.components().count() > 1 {
        args.binary = absolute(&args.binary)?;
    }
    let (main, wanted) = match &args.place {
        Place::Given { dir, main, app } => {
            let main = main.clone().unwrap_or_else(|| host.clone());
            if main.is_gone() {
                return Err("the app's main process has ended".to_string());
            }
            let path = absolute(dir)?;
            let app = app.clone();
            (main, Directory::Given(Named { path, app }))
        }
        Place::Shared { base, facts } => match App::of(&host, facts) {
            Ok(app) => (app.main().clone(), Directory::Of(app, absolute(base)?)),
            Err(reason) => return Ok(Start::Unclear(reason)),
        },
    };
    for _ in 0..OWN_TRIES {
        let unusable = |e| format!("cannot use the pool directory: {e}");
        let (dir, open) = match &wanted {
            Directory::Of(app, base) => match app.directory(base, args.by_descriptor) {
                Ok((path, open)) => {
                    let app = path.file_name().map(|name| name.to_string_lossy().into());
                    (Named { path, app }, open)
                }
                Err(reason) => return Ok(Start::Unclear(reason)),
            },
            Directory::Given(dir) => {
                // The host has started this one in it.
                let here = args.by_descriptor.then_some(Path::new("."));
                let open = open_private(here.unwrap_or(&dir.path)).map_err(unusable)?;
                (dir.clone(), open)
            }
        };
        let layout = Layout::enter(&open, dir.path.clone()).map_err(unusable)?;
        drop(open);
        let lock = match layout.own() {
            Ok(lock) => lock,
            // Whose it is that one tells who joins.
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(Start::Running(dir)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(unusable(e)),
        };
        if !layout.claim(dir.app.as_deref()).map_err(unusable)? {
            let reason = format!("{} is another app's", dir.path.display());
            return match wanted {
                Directory::Of(..) => Ok(Start::Unclear(reason)),
                Directory::Given(_) => Err(reason),
            };
        }
        if let Some(version) = layout.other_version().map_err(unusable)? {
            return Ok(Start::OtherVersion(version));
        }
        return match serve(args, &host, main, layout.clone(), dir.app.clone()) {
            Ok(serving) => Ok(Start::Ready(Box::new(serving), dir, lock)),
            Err(e) => {
                // Nobody else would; what it leaves is a process that still runs.
                let _ = layout.clear();
                Err(e)
            }
        };
    }
    Err("the pool directory does not stay".to_string())
}

/// For the owner of the directory.
fn serve(
    args: Args,
    host: &HostProcess,
    main: HostProcess,
    layout: Layout,
    app: Option<String>,
) -> Result<control::Serving, String> {
    detach(host).map_err(|e| format!("cannot detach: {e}"))?;
    let limits = PoolLimits { max_children: 1 };
    let own = Settings {
        warm_budget_bytes: args.warm_budget_bytes,
        host_reserve_bytes: args.host_reserve_bytes,
        os_sandbox: std::env::var_os(NO_OS_SANDBOX).is_none_or(|v| v != "1"),
        // Resolved once: a link may lead elsewhere at the next spawn.
        binary: join::real_path(args.binary),
    };
    let unusable = |e| format!("cannot use the pool directory: {e}");
    // A host that shares with nobody is the only member there ever is.
    let alone = matches!(args.place, Place::Given { main: None, .. });
    let left = layout.has_children().map_err(unusable)?;
    let (settings, certain) = layout.settle(own).map_err(unusable)?;
    let program = ChildProgram {
        path: settings.binary.clone(),
        warm_budget_bytes: Some(settings.warm_budget_bytes),
        host_reserve_bytes: Some(settings.host_reserve_bytes),
        host: Some(main.clone()),
        all_cores: true,
        os_sandbox: Some(settings.os_sandbox),
    };
    // One that cannot be read is as good as lost.
    let secret = layout.read_token().unwrap_or_else(|e| {
        iso4_pool::log(format_args!("cannot read the secret: {e}"));
        None
    });
    let start_pool =
        |events| Pool::start(layout.clone(), program.clone(), limits, events).map_err(unusable);
    // The process may hold copies made with a secret that nobody here knows, or
    // run without the lock, so no member may meet it: the end of a pool ends what
    // it found.
    if left && (secret.is_none() || !certain) {
        drop(start_pool(channel().0)?);
        if layout.has_children().map_err(unusable)? {
            let text = "an old process may still run, and its secret or settings are lost";
            return Err(text.to_string());
        }
    }
    let settings = match certain {
        true => settings,
        false => layout.settle(settings).map_err(unusable)?.0,
    };
    let (events, incoming) = channel();
    let pool = start_pool(events)?;
    let common = join::Common { settings, app };
    let follows = !alone && left && secret.is_some() && certain;
    control::Serving::new(pool, incoming, layout, common, main, secret, follows)
        .map_err(|e| format!("cannot open the control socket: {e}"))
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
    place: Place,
    binary: PathBuf,
    node_pid: u32,
    warm_budget_bytes: u64,
    host_reserve_bytes: u64,
    /// The host reaches the directory by a descriptor. A given one is then the
    /// working directory, and its path only a name.
    by_descriptor: bool,
}

/// Which directory.
enum Place {
    /// This one, for the host alone or, with `main`, for the app of that process.
    Given {
        dir: PathBuf,
        main: Option<HostProcess>,
        /// The name of the app that it belongs to.
        app: Option<String>,
    },
    /// The one of the host's app, below `base`.
    Shared { base: PathBuf, facts: HostFacts },
}

impl Args {
    fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Self, String> {
        let (mut dir, mut base, mut binary) = (None, None, None);
        let (mut pid, mut budget, mut reserve) = (None, None, None);
        let (mut main_pid, mut main_start) = (None, None);
        let (mut caller, mut connected) = (None, false);
        let mut exec_args = Vec::new();
        let (mut app, mut by_descriptor) = (None, false);
        while let Some(flag) = args.next() {
            let flag = flag.to_string_lossy().into_owned();
            match flag.as_str() {
                "--thread" => caller = Some(Caller::Thread),
                "--no-script" => caller = Some(Caller::NoScript),
                "--connected" => connected = true,
                "--by-descriptor" => by_descriptor = true,
                _ => {
                    let value = args.next().ok_or_else(|| format!("{flag} has no value"))?;
                    let number = || {
                        let text = value.to_str().and_then(|text| text.parse::<u64>().ok());
                        text.ok_or_else(|| format!("{flag} must be a whole number, got {value:?}"))
                    };
                    match flag.as_str() {
                        "--dir" => dir = Some(PathBuf::from(&value)),
                        "--shared-in" => base = Some(PathBuf::from(&value)),
                        "--binary" => binary = Some(PathBuf::from(&value)),
                        "--node-pid" => pid = u32::try_from(number()?).ok(),
                        "--warm-budget-bytes" => budget = Some(number()?),
                        "--host-reserve-bytes" => reserve = Some(number()?),
                        "--main-pid" => main_pid = Some(number()?),
                        "--main-start" => main_start = Some(number()?),
                        "--script" => {
                            caller = Some(Caller::MainThread {
                                script: PathBuf::from(&value),
                                connected: false,
                            });
                        }
                        "--app" => app = Some(value.to_string_lossy().into_owned()),
                        "--exec-arg" => exec_args.push(value),
                        _ => return Err(format!("unknown argument: {flag}")),
                    }
                }
            }
        }
        if let Some(Caller::MainThread { connected: at, .. }) = &mut caller {
            *at = connected;
        }
        let missing = |flag: &str| format!("{flag} is required");
        let main = match (main_pid, main_start) {
            (None, None) => None,
            (Some(pid), Some(start)) => {
                let pid = u32::try_from(pid).ok();
                let main = pid.and_then(|pid| HostProcess::noted(pid, start));
                Some(main.ok_or("--main-pid is no process's")?)
            }
            _ => return Err("--main-pid and --main-start go together".to_string()),
        };
        let place = match (dir, base) {
            (Some(dir), None) => Place::Given { dir, main, app },
            (None, Some(base)) => Place::Shared {
                base,
                facts: HostFacts {
                    caller: caller.ok_or("--script, --no-script or --thread is required")?,
                    exec_args,
                },
            },
            _ => return Err("either --dir or --shared-in is required".to_string()),
        };
        Ok(Self {
            place,
            binary: binary.ok_or_else(|| missing("--binary"))?,
            node_pid: pid.ok_or_else(|| missing("--node-pid"))?,
            warm_budget_bytes: budget.ok_or_else(|| missing("--warm-budget-bytes"))?,
            host_reserve_bytes: reserve.ok_or_else(|| missing("--host-reserve-bytes"))?,
            by_descriptor,
        })
    }
}
