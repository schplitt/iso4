//! Which running app a host process belongs to, and the pool directory that all
//! its members share. Whatever is not certain is an error: apps must never be
//! taken for one.

use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

use crate::inspect;
use crate::layout::open_private;
use crate::peer::{HostProcess, Place};

/// In the environment that Node's `cluster` starts a worker with.
const CLUSTER_WORKER: &str = "NODE_UNIQUE_ID";
/// The same for PM2, whose apps all have one parent and one main script: JSON
/// that says which one this is.
const PM2_WORKER: &str = "pm2_env";
/// What tells PM2's apps apart. An app's own settings can replace the first one.
const PM2_IDENTITY: [&str; 4] = ["unique_id", "name", "namespace", "pm_exec_path"];
/// Of a socket path, for what follows the pool directory.
const SOCKET_ROOM: usize = 24;
/// Each try means that another member has just removed the directory.
const DIRECTORY_TRIES: usize = 100;

/// What only the host itself knows.
#[derive(Debug, Clone)]
pub struct HostFacts {
    pub caller: Caller,
    /// `process.execArgv`.
    pub exec_args: Vec<OsString>,
}

/// Who in the host process asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    MainThread {
        /// `process.argv[1]`.
        script: PathBuf,
        /// It has an open channel to a parent.
        connected: bool,
    },
    /// The main thread of a process without a script.
    NoScript,
    /// Any other thread: its own script says nothing about the process.
    Thread,
}

/// One running app: its main process, and what tells apps of one main process
/// apart. An `Err` of its functions says why nothing is shared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    main: HostProcess,
    program: Program,
}

/// What the main process runs as this app.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Program {
    /// The real path of the main process's script.
    Script(PathBuf),
    /// The values of [`PM2_IDENTITY`].
    Pm2([String; 4]),
}

impl App {
    /// The app of `host`, which must be the parent of this process.
    pub fn of(host: &HostProcess, facts: &HostFacts) -> Result<Self, String> {
        if facts.caller == Caller::NoScript || facts.exec_args.iter().any(|a| is_code(a)) {
            return Err("the process has no main script".to_string());
        }
        let environment = inspect::start_environment(host.pid())
            .map_err(|e| format!("cannot read the environment of the process: {e}"))?;
        let app = if value_of(&environment, CLUSTER_WORKER).is_some() {
            Self::of_worker(host, facts, value_of(&environment, PM2_WORKER))?
        } else {
            Self {
                main: host.clone(),
                program: Program::Script(main_script(host, facts)?),
            }
        };
        // So all that was read by pid was about these processes.
        if HostProcess::parent().ok().flatten().as_ref() != Some(host) {
            return Err("the process has ended".to_string());
        }
        if app.main != *host && parent_of(host)? != app.main {
            return Err("the main process has ended".to_string());
        }
        Ok(app)
    }

    /// `pm2` is what PM2 says about the worker, if it started it.
    fn of_worker(
        host: &HostProcess,
        facts: &HostFacts,
        pm2: Option<&[u8]>,
    ) -> Result<Self, String> {
        if let Caller::MainThread {
            connected: false, ..
        } = facts.caller
        {
            return Err("the main process of this worker is gone".to_string());
        }
        let main = parent_of(host)?;
        // `cluster` starts workers with its own program. Any other parent only
        // passed the variable on.
        let program = |process: &HostProcess| {
            inspect::program(process.pid())
                .map_err(|e| format!("cannot identify the program of {}: {e}", process.pid()))
        };
        if program(&main)? != program(host)? {
            return Err("the parent of this worker runs another program".to_string());
        }
        let environment = inspect::start_environment(main.pid())
            .map_err(|e| format!("cannot read the environment of {}: {e}", main.pid()))?;
        if value_of(&environment, CLUSTER_WORKER).is_some() {
            return Err("the parent of this worker is a worker itself".to_string());
        }
        if let Some(pm2) = pm2 {
            let program = Program::Pm2(pm2_app(pm2).ok_or("PM2 does not say which app this is")?);
            return Ok(Self { main, program });
        }
        let worker = main_script(host, facts)?;
        let named = script_named(&main, without_added_port(&facts.exec_args))?;
        let started = script_at(&main, &named)?;
        if named.is_relative() {
            not_moved(&environment, &named, &started)?;
        }
        one_app(&worker, &started)?;
        Ok(Self {
            main,
            program: Program::Script(started),
        })
    }

    /// Its main process, whose end is the end of the app.
    pub fn main(&self) -> &HostProcess {
        &self.main
    }

    /// The app's own directory below `base`: its path, whose last part names
    /// the app, and the directory itself. Another local user may write to
    /// `base`, so nothing there is trusted. `by_descriptor` says that the host
    /// too goes by an open directory, not by the path.
    pub fn directory(&self, base: &Path, by_descriptor: bool) -> Result<(PathBuf, File), String> {
        let place = Place::here().map_err(|e| format!("cannot identify this machine: {e}"))?;
        // SAFETY: plain syscall.
        let user = unsafe { libc::geteuid() };
        let dir = safe_base(base, user, by_descriptor)?.join(name_of(&self.border(&place, user)));
        // SAFETY: sockaddr_un is integers and bytes; all zeros is valid.
        let address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        if !holds_sockets(&dir, address.sun_path.len()) {
            return Err("the path of the temporary directory is too long".to_string());
        }
        // The start lines name it.
        if dir.to_str().is_none_or(|text| text.contains('\n')) {
            return Err("the path of the temporary directory cannot be passed on".to_string());
        }
        for _ in 0..DIRECTORY_TRIES {
            match DirBuilder::new().mode(0o700).create(&dir) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
                    return Err(format!("cannot create {}: {e}", dir.display()));
                }
                _ => {}
            }
            match open_private(&dir) {
                Ok(open) => return Ok((dir, open)),
                // The app's last supervisor has just removed it.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("cannot use {}: {e}", dir.display())),
            }
        }
        Err(format!("{} does not stay", dir.display()))
    }

    /// The same for all members of the app and for nobody else.
    fn border(&self, place: &Place, user: u32) -> [u8; 32] {
        let mut hash = Sha256::new();
        let mut field = |bytes: &[u8]| {
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        };
        field(b"iso4 app 1");
        field(&place.boot);
        field(&place.namespace.to_be_bytes());
        field(&user.to_be_bytes());
        field(&self.main.pid().to_be_bytes());
        field(&self.main.start().to_be_bytes());
        match &self.program {
            Program::Script(path) => {
                field(b"script");
                field(path.as_os_str().as_bytes());
            }
            Program::Pm2(identity) => {
                field(b"pm2");
                for part in identity {
                    field(part.as_bytes());
                }
            }
        }
        hash.finalize().into()
    }
}

/// Whether the path of a socket in this directory, with the zero byte at its end,
/// fits into `limit` bytes.
fn holds_sockets(dir: &Path, limit: usize) -> bool {
    dir.as_os_str().len() + SOCKET_ROOM < limit
}

/// The first 12 bytes as base64url, 16 characters: enough to tell the apps of one
/// user apart, and short enough for the temporary directories of macOS.
fn name_of(border: &[u8; 32]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut name = "iso4-".to_string();
    for group in border[..12].as_chunks::<3>().0 {
        let bits = group.iter().fold(0, |bits, b| bits << 8 | u32::from(*b));
        for digit in 0..4 {
            let value = bits >> (18 - 6 * digit) & 63;
            name.push(char::from(DIGITS[value as usize]));
        }
    }
    name
}

/// The real path of `base`, if no other user can replace what is in it or on
/// the way to it. With `by_descriptor` that would lead nobody anywhere else.
fn safe_base(base: &Path, user: u32, by_descriptor: bool) -> Result<PathBuf, String> {
    let replaceable = by_descriptor && cfg!(target_os = "linux");
    let failed = |path: &Path, e: &dyn std::fmt::Display| {
        format!("cannot use the temporary directory {}: {e}", path.display())
    };
    let real = base.canonicalize().map_err(|e| failed(base, &e))?;
    for dir in real.ancestors() {
        let meta = fs::metadata(dir).map_err(|e| failed(dir, &e))?;
        let trusted = meta.uid() == 0 || meta.uid() == user;
        // In a sticky directory only the owner of an entry can replace it.
        let closed = replaceable || meta.mode() & 0o022 == 0 || meta.mode() & 0o1000 != 0;
        if !meta.is_dir() || !trusted || !closed {
            return Err(failed(dir, &"another user could replace what is in it"));
        }
    }
    Ok(real)
}

fn parent_of(host: &HostProcess) -> Result<HostProcess, String> {
    match host.parent_of() {
        Ok(Some(main)) => Ok(main),
        Ok(None) => Err("the main process of this worker is gone".to_string()),
        Err(e) => Err(format!("cannot identify the main process: {e}")),
    }
}

/// Whether this entry of `process.execArgv` means code that is no file.
fn is_code(arg: &OsStr) -> bool {
    let arg = arg.to_string_lossy();
    let name = arg.split_once('=').map_or(&*arg, |(name, _)| name);
    matches!(
        name,
        "-e" | "--eval" | "-p" | "-pe" | "--print" | "--input-type"
    )
}

fn value_of<'a>(environment: &'a [OsString], name: &str) -> Option<&'a [u8]> {
    environment.iter().find_map(|entry| {
        let rest = entry.as_bytes().strip_prefix(name.as_bytes())?;
        rest.strip_prefix(b"=")
    })
}

/// `None` unless all of it is there.
fn pm2_app(json: &[u8]) -> Option<[String; 4]> {
    let app: serde_json::Value = serde_json::from_slice(json).ok()?;
    let part = |name: &str| app.get(name)?.as_str().filter(|part| !part.is_empty());
    let [id, name, namespace, path] = PM2_IDENTITY.map(part);
    Some([id?, name?, namespace?, path?].map(str::to_string))
}

/// `cluster` adds this one for a worker if its main process has an inspector.
fn without_added_port(exec_args: &[OsString]) -> &[OsString] {
    match exec_args.split_last() {
        Some((last, rest)) if is_port(last) => rest,
        _ => exec_args,
    }
}

fn is_port(arg: &OsStr) -> bool {
    let port = arg.as_bytes().strip_prefix(b"--inspect-port=");
    port.is_some_and(|port| !port.is_empty() && port.iter().all(u8::is_ascii_digit))
}

/// The main script of the process that asks.
fn main_script(host: &HostProcess, facts: &HostFacts) -> Result<PathBuf, String> {
    match &facts.caller {
        Caller::MainThread { script, .. } if script.is_absolute() => real_script(script),
        Caller::MainThread { script, .. } => Err(format!("{} is no whole path", script.display())),
        _ => script_at(host, &script_named(host, &facts.exec_args)?),
    }
}

/// The real path. For `node server`, where Node adds the extension, that of the
/// directory with the name.
fn real_script(path: &Path) -> Result<PathBuf, String> {
    let found = match path.canonicalize() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => match (path.parent(), path.file_name()) {
            (Some(dir), Some(name)) => dir.canonicalize().map(|dir| dir.join(name)),
            _ => Err(e),
        },
        found => found,
    };
    found.map_err(|e| format!("cannot find the script {}: {e}", path.display()))
}

/// The main script on the command line of a running Node process, best known if it
/// was started with `exec_args`.
fn script_named(process: &HostProcess, exec_args: &[OsString]) -> Result<PathBuf, String> {
    let line = inspect::arguments(process.pid())
        .map_err(|e| format!("cannot read the command line of {}: {e}", process.pid()))?;
    script_in(&line, exec_args)
        .map(Path::to_path_buf)
        .ok_or_else(|| format!("the command line of {} names no script", process.pid()))
}

/// The real path of this script of a process. A relative one is taken from where
/// the process is now.
fn script_at(process: &HostProcess, script: &Path) -> Result<PathBuf, String> {
    if script.is_absolute() {
        return real_script(script);
    }
    // Asked for only now: it is not readable for every process.
    let dir = inspect::working_directory(process.pid())
        .map_err(|e| format!("cannot read the directory of {}: {e}", process.pid()))?;
    real_script(&dir.join(script))
}

/// An error if `PWD` in this start environment of a process, where a shell started
/// it, has another file with the name of its relative script than `found`. One that
/// is outdated mostly has none.
fn not_moved(environment: &[OsString], script: &Path, found: &Path) -> Result<(), String> {
    let begun = value_of(environment, "PWD").map(|dir| Path::new(OsStr::from_bytes(dir)));
    let Some(begun) = begun.filter(|dir| dir.is_absolute()) else {
        return Ok(());
    };
    // Node adds the extension.
    let exists = |path: &Path| {
        let mut with_extension = path.as_os_str().to_owned();
        with_extension.push(".js");
        path.exists() || Path::new(&with_extension).exists()
    };
    match real_script(&begun.join(script)) {
        Ok(first) if first != found && exists(&first) => Err(format!(
            "the main process may have started as {}, not {}",
            first.display(),
            found.display()
        )),
        _ => Ok(()),
    }
}

/// The entry after exactly `exec_args`. For a process with other options, the one
/// after those that carry their value: any other could have its value there. A
/// changed title takes the place of the command line and fits nothing here.
fn script_in<'a>(line: &'a [OsString], exec_args: &[OsString]) -> Option<&'a Path> {
    let line = line.get(1..)?;
    let named = |rest: &'a [OsString]| {
        let script = rest.first()?;
        let named = !script.is_empty() && !script.as_bytes().starts_with(b"-");
        named.then_some(Path::new(script))
    };
    if let Some(script) = line.strip_prefix(exec_args).and_then(named) {
        return Some(script);
    }
    let own = line.iter().take_while(|arg| has_value(arg)).count();
    let (options, rest) = line.split_at(own);
    if options.iter().any(|arg| is_code(arg)) {
        return None;
    }
    named(rest)
}

/// Whether it has the form `--name=value`.
fn has_value(arg: &OsStr) -> bool {
    let name = arg.as_bytes().strip_prefix(b"--");
    name.and_then(|name| name.iter().position(|b| *b == b'='))
        .is_some_and(|length| length > 0)
}

/// Whether a worker's script and that of the process that started it, both real
/// paths, are the same file or belong to one package. A process manager is a package of its
/// own, installed in `node_modules`.
fn one_app(worker: &Path, main: &Path) -> Result<(), String> {
    if worker == main {
        return Ok(());
    }
    // One without its extension is only ever the same.
    let installed = |path: &Path| path.components().any(|c| c.as_os_str() == "node_modules");
    let known = |path: &Path| path.exists() && !installed(path);
    let same = known(worker) && known(main) && {
        let package = package_of(worker)?;
        package.is_some() && package == package_of(main)?
    };
    if same {
        Ok(())
    } else {
        Err(format!(
            "{} and {} may be of two apps",
            worker.display(),
            main.display()
        ))
    }
}

/// The directory of the nearest `package.json`.
fn package_of(script: &Path) -> Result<Option<&Path>, String> {
    for dir in script.ancestors() {
        let path = dir.join("package.json");
        match fs::metadata(&path) {
            Ok(_) => return Ok(Some(dir)),
            // The script itself is no directory.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(e) => return Err(format!("cannot look at {}: {e}", path.display())),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::tests::TempDir;
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    fn line(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn the_script_follows_exactly_the_options_of_the_process() {
        for (command, exec_args, script) in [
            (&["node", "/a.js", "-x"][..], &[][..], Some("/a.js")),
            (&["node", "a b.js"], &[], Some("a b.js")),
            (&["node", "-r", "x", "/a.js"], &["-r", "x"], Some("/a.js")),
            // Only options with their value are skipped if they are other ones.
            (&["node", "/a.js"], &["-r", "x"], Some("/a.js")),
            (&["node", "--a=1", "--b=", "/a.js"], &["-y"], Some("/a.js")),
            (&["node", "--a=1", "/a.js", "--b=1"], &[], Some("/a.js")),
            (&["node", "-r", "x", "/a.js"], &[], None),
            (&["node", "-r", "x", "-y", "/a.js"], &["-r", "x"], None),
            (&["node", "--a", "x", "/a.js"], &["-y"], None),
            (&["node", "--a=1", "--b", "/a.js"], &["-y"], None),
            (&["node", "-a=1", "/a.js"], &["-y"], None),
            (&["node", "--=1", "/a.js"], &["-y"], None),
            (&["node", "--a=1", ""], &["-y"], None),
            (&["node", "--a=1", "-"], &["-y"], None),
            (&["node", "--a=1", "--", "/a.js"], &["-y"], None),
            (&["node", "--a=1"], &["-y"], None),
            // Code that is no file, and an argument for it.
            (&["node", "-e", "1", "/a.js"], &["-y"], None),
            (&["node", "--a=1", "--eval=1", "/a.js"], &["-y"], None),
            (&["node", "--print=1", "/a.js"], &["-y"], None),
            (&["node", "--input-type=module", "/a.js"], &["-y"], None),
            // No script, or a changed title.
            (&["node", "-r", "x"], &["-r", "x"], None),
            (&["node"], &[], None),
            (&["my title", "", ""], &[], None),
            (&[], &[], None),
        ] {
            let command = line(command);
            let found = script_in(&command, &line(exec_args));
            assert_eq!(found, script.map(Path::new), "{command:?}");
        }
    }

    #[test]
    fn only_the_port_that_cluster_adds_is_taken_off() {
        let off = |args: &[&str]| without_added_port(&line(args)).to_vec();
        assert_eq!(off(&["--inspect", "--inspect-port=9230"]), ["--inspect"]);
        assert_eq!(
            off(&["--inspect-port=1", "--inspect-port=2"]),
            ["--inspect-port=1"]
        );
        for args in [
            &["--inspect-port=9230", "-r"][..],
            &["--inspect-port="],
            &["--inspect-port=1:2"],
            &[],
        ] {
            assert_eq!(off(args), line(args));
        }
    }

    #[test]
    fn code_that_is_no_file_is_recognised() {
        for arg in [
            "-e",
            "--eval",
            "--eval=1",
            "-p",
            "-pe",
            "--print",
            "--input-type=module",
        ] {
            assert!(is_code(OsStr::new(arg)), "{arg}");
        }
        for arg in ["", "-r", "--enable-source-maps", "--import=-e"] {
            assert!(!is_code(OsStr::new(arg)), "{arg}");
        }
    }

    #[test]
    fn a_variable_is_found_by_its_whole_name() {
        let environment = line(&["XNODE_UNIQUE_ID=1", "NODE_UNIQUE_IDX=1", "A=pm2_env="]);
        assert_eq!(value_of(&environment, CLUSTER_WORKER), None);
        assert_eq!(value_of(&environment, PM2_WORKER), None);
        let environment = line(&["A=", "NODE_UNIQUE_ID=", "pm2_env=a=b"]);
        assert_eq!(value_of(&environment, CLUSTER_WORKER), Some(&b""[..]));
        assert_eq!(value_of(&environment, PM2_WORKER), Some(&b"a=b"[..]));
    }

    #[test]
    fn pm2_must_name_every_part_as_text() {
        let whole = |id: &str| {
            format!(
                r#"{{"name":"a","unique_id":{id},"pm_id":0,"namespace":"n","pm_exec_path":"/a b"}}"#
            )
        };
        let known = pm2_app(whole(r#""1""#).as_bytes());
        assert_eq!(known, Some(["1", "a", "n", "/a b"].map(str::to_string)));
        for id in [r#""""#, "1", "null", r#"["1"]"#] {
            assert_eq!(pm2_app(whole(id).as_bytes()), None, "{id}");
        }
        let json = whole(r#""1""#);
        for part in PM2_IDENTITY {
            let without = json.replace(&format!("\"{part}\""), "\"x\"");
            assert_eq!(pm2_app(without.as_bytes()), None, "{part}");
        }
        for json in [&json[..json.len() - 1], "", "[]", "1", "{}"] {
            assert_eq!(pm2_app(json.as_bytes()), None, "{json}");
        }
    }

    #[test]
    fn scripts_are_one_app_as_one_file_or_in_one_package() {
        let tmp = TempDir::new("scripts");
        let root = tmp.0.canonicalize().unwrap();
        for file in [
            "app/package.json",
            "app/primary.js",
            "app/src/worker.js",
            "app/sub/package.json",
            "app/sub/worker.js",
            "app/node_modules/loose/wrapper.js",
            "app/node_modules/manager/package.json",
            "app/node_modules/manager/main.js",
            "app/node_modules/manager/wrapper.js",
        ] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        symlink(root.join("app/primary.js"), root.join("link.js")).unwrap();
        symlink(
            root.join("app/node_modules/manager"),
            root.join("app/manager"),
        )
        .unwrap();
        let one = |a: &str, b: &str| {
            let real = |path: &str| real_script(&root.join(path));
            let (Ok(a), Ok(b)) = (real(a), real(b)) else {
                return false;
            };
            let one = one_app(&a, &b).is_ok();
            assert_eq!(one, one_app(&b, &a).is_ok());
            one
        };
        let primary = "app/primary.js";
        assert!(one(primary, primary));
        assert!(one("link.js", primary));
        assert!(one("app/src/worker.js", primary));
        // Started as `node .`
        assert!(one("app", "app/src/worker.js"));
        let main = "app/node_modules/manager/main.js";
        assert!(one(main, main));

        assert!(!one("app/sub/worker.js", primary));
        assert!(!one("app/node_modules/loose/wrapper.js", primary));
        assert!(!one("app/node_modules/manager/wrapper.js", main));
        assert!(!one("app/manager/wrapper.js", "app/manager/main.js"));
        assert!(!one("app/missing.js", primary));
        // `node primary`, also through another way to the same directory.
        symlink(root.join("app"), root.join("current")).unwrap();
        assert!(one("app/primary", "app/primary"));
        assert!(one("current/primary", "app/primary"));
        assert!(!one("app/primary", primary));
        assert!(!one("app/primary", "app/worker"));
        assert!(!one("app/primary", "app/src/primary"));
        assert!(!one("missing/primary", "missing/primary"));
    }

    fn app(pid: u32, start: u64, pm2: Option<[&str; 4]>) -> App {
        let program = match pm2 {
            None => Program::Script("/a.js".into()),
            Some(identity) => Program::Pm2(identity.map(str::to_string)),
        };
        App {
            main: HostProcess::noted(pid, start).unwrap(),
            program,
        }
    }

    #[test]
    fn every_part_of_the_border_tells_apps_apart() {
        let here = Place {
            boot: [b'a'; 36],
            namespace: 1,
        };
        let mut other_boot = here.clone();
        other_boot.boot[35] = b'b';
        let mut other_namespace = here.clone();
        other_namespace.namespace = 2;
        let plain = app(7, 9, None);
        let other_script = App {
            program: Program::Script("/b.js".into()),
            ..plain.clone()
        };
        let borders = [
            plain.border(&here, 1),
            other_script.border(&here, 1),
            plain.border(&here, 2),
            plain.border(&other_boot, 1),
            plain.border(&other_namespace, 1),
            app(8, 9, None).border(&here, 1),
            app(7, 8, None).border(&here, 1),
            app(7, 9, Some(["1", "a", "n", "/a"])).border(&here, 1),
            app(7, 9, Some(["2", "a", "n", "/a"])).border(&here, 1),
            app(7, 9, Some(["1", "b", "n", "/a"])).border(&here, 1),
            app(7, 9, Some(["1", "a", "m", "/a"])).border(&here, 1),
            app(7, 9, Some(["1", "a", "n", "/b"])).border(&here, 1),
            app(7, 9, Some(["1a", "n", "n", "/a"])).border(&here, 1),
            app(7, 9, Some(["1", "an", "n", "/a"])).border(&here, 1),
        ];
        for (n, border) in borders.iter().enumerate() {
            assert!(!borders[..n].contains(border), "{n}");
        }
        assert_eq!(plain.clone().border(&here, 1), borders[0]);
    }

    #[test]
    fn the_name_is_base64url_of_the_first_12_bytes() {
        let mut border = [0xFF; 32];
        assert_eq!(name_of(&border), "iso4-________________");
        border[..12].copy_from_slice(b"0123456789ab");
        assert_eq!(name_of(&border), "iso4-MDEyMzQ1Njc4OWFi");
        border[12] = 0;
        assert_eq!(name_of(&border), "iso4-MDEyMzQ1Njc4OWFi");
    }

    #[test]
    fn the_default_temporary_directory_of_macos_is_short_enough() {
        const MACOS_LIMIT: usize = 104;
        let base = format!("/private/var/folders/xx/{}/T", "x".repeat(30));
        assert_eq!(base.len(), 56);
        let dir = Path::new(&base).join(name_of(&[0; 32]));
        assert!(holds_sockets(&dir, MACOS_LIMIT));
    }

    #[test]
    fn the_directory_is_made_once_and_only_a_private_one_is_used() {
        // Short, or the length alone could refuse it.
        let tmp = TempDir::new_in(Path::new("/tmp"), "base");
        let base = tmp.0.canonicalize().unwrap();
        let app = app(7, 9, None);
        let directory = |base: &Path| app.directory(base, false).map(|(path, _)| path);
        let dir = directory(&base).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(directory(&base).unwrap(), dir);
        // Another spelling of the base is the same one.
        let link = base.join("link");
        symlink(&base, &link).unwrap();
        assert_eq!(directory(&link).unwrap(), dir);

        // Open to others: refused, and left as it is.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o750)).unwrap();
        assert!(directory(&base).is_err());
        assert_eq!(mode(&dir), 0o750);
        fs::remove_dir(&dir).unwrap();
        // A link, also to a private directory of this user, and also to nothing.
        let private = base.join("private");
        DirBuilder::new().mode(0o700).create(&private).unwrap();
        for target in [&private, &base.join("nothing")] {
            symlink(target, &dir).unwrap();
            assert!(directory(&base).is_err());
            assert_eq!(&fs::read_link(&dir).unwrap(), target);
            fs::remove_file(&dir).unwrap();
        }
        assert_eq!(fs::read_dir(&private).unwrap().count(), 0);
        fs::write(&dir, "").unwrap();
        assert!(directory(&base).is_err());
        assert!(directory(&base.join("missing")).is_err());
    }

    #[test]
    fn a_base_in_which_others_can_replace_entries_is_refused() {
        let tmp = TempDir::new_in(Path::new("/tmp"), "open");
        let base = tmp.0.canonicalize().unwrap();
        let below = base.join("below");
        DirBuilder::new().mode(0o700).create(&below).unwrap();
        let app = app(7, 9, None);
        let linux = cfg!(target_os = "linux");
        for (mode, by_path, by_descriptor) in [
            (0o777, false, linux),
            (0o775, false, linux),
            (0o1777, true, true),
            (0o755, true, true),
        ] {
            fs::set_permissions(&base, fs::Permissions::from_mode(mode)).unwrap();
            for base in [&base, &below] {
                let usable = |by| app.directory(base, by).is_ok();
                assert_eq!(usable(false), by_path, "{mode:o}");
                assert_eq!(usable(true), by_descriptor, "{mode:o}");
            }
        }
        // SAFETY: plain syscall.
        let user = unsafe { libc::geteuid() };
        for by_descriptor in [false, true] {
            let refused = safe_base(&base, user + 1, by_descriptor).is_err();
            assert!(refused, "another user's");
        }
    }

    #[test]
    fn a_path_too_long_for_a_socket_is_refused() {
        let tmp = TempDir::new("long");
        let base = tmp.0.canonicalize().unwrap().join("x".repeat(60));
        fs::create_dir(&base).unwrap();
        assert!(app(7, 9, None).directory(&base, true).is_err());
    }
}
