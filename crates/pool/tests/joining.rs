//! Joining the supervisor of a directory, and leaving it.
#![expect(clippy::unwrap_used, reason = "test helpers")]

mod common;

use common::{frame, join, join_frame, read_to_end, run, start, wait_until, TempDir};
use iso4_wire::frame::VERSION;
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Barrier;
use std::time::{Duration, Instant};

const PROGRAM: &str = env!("CARGO_BIN_EXE_iso4-supervisor");

fn sleeps() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/sleeps.sh")
}

fn started(dir: &Path) {
    assert_eq!(
        start(Path::new(PROGRAM), dir, &sleeps()),
        [VERSION, "ready"]
    );
}

/// Sends `Join` with what follows the version, and returns the answer.
fn ask(dir: &Path, version: &str, rest: &[u8]) -> Option<(UnixStream, u8, Vec<u8>)> {
    let mut stream = UnixStream::connect(dir.join("ctl.sock")).ok()?;
    stream.set_read_timeout(Some(common::TIMEOUT)).unwrap();
    stream.write_all(&join_frame(version, rest)).ok()?;
    let (kind, payload) = answer(&mut stream)?;
    Some((stream, kind, payload))
}

/// `None` if the connection ends without one, as when the supervisor ends.
fn answer(stream: &mut UnixStream) -> Option<(u8, Vec<u8>)> {
    let mut head = [0; 1];
    loop {
        match std::io::Read::by_ref(stream).read(&mut head) {
            Ok(0) => return None,
            Err(e) if e.kind() == ErrorKind::ConnectionReset => return None,
            // A read with a timeout is not started over by itself.
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            read => {
                read.unwrap();
                break;
            }
        }
    }
    let mut rest = [0; 4];
    stream.read_exact(&mut rest).unwrap();
    let length = u32::from_be_bytes([head[0], rest[0], rest[1], rest[2]]) as usize;
    let mut payload = vec![0; length - 1];
    stream.read_exact(&mut payload).unwrap();
    Some((rest[3], payload))
}

struct Welcome {
    budget: u64,
    reserve: u64,
    binary: String,
    main: (u32, u64),
    secret: Vec<u8>,
}

fn take<'a>(rest: &mut &'a [u8], n: usize) -> &'a [u8] {
    let (taken, left) = rest.split_at(n);
    *rest = left;
    taken
}

fn block<'a>(rest: &mut &'a [u8]) -> &'a [u8] {
    let len = u32::from_be_bytes(take(rest, 4).try_into().unwrap());
    take(rest, len as usize)
}

fn welcome((_, kind, payload): &(UnixStream, u8, Vec<u8>)) -> Welcome {
    assert_eq!(*kind, 4);
    let rest = &mut &payload[..];
    assert_eq!(block(rest), VERSION.as_bytes());
    let number = |rest: &mut &[u8]| u64::from_be_bytes(take(rest, 8).try_into().unwrap());
    let welcome = Welcome {
        budget: number(rest),
        reserve: number(rest),
        binary: String::from_utf8(block(rest).to_vec()).unwrap(),
        main: (
            u32::from_be_bytes(take(rest, 4).try_into().unwrap()),
            number(rest),
        ),
        secret: block(rest).to_vec(),
    };
    assert_eq!(*rest, []);
    welcome
}

fn refused(answer: &(UnixStream, u8, Vec<u8>)) -> (u8, String) {
    assert_eq!(answer.1, 5);
    let rest = &mut &answer.2[..];
    assert_eq!(block(rest), VERSION.as_bytes());
    let setting = take(rest, 1)[0];
    let running = String::from_utf8(block(rest).to_vec()).unwrap();
    assert_eq!(*rest, []);
    (setting, running)
}

fn with_secret(secret: &[u8]) -> Vec<u8> {
    [&[0, 0, 0, 0, 1, 0, 0, 0, 16][..], secret, &[0]].concat()
}

/// Of the supervisor of this directory, not of the first process.
fn pid_of(dir: &Path) -> u32 {
    let pattern = format!("iso4-supervisor --dir {} ", dir.display());
    let output = Command::new("pgrep")
        .args(["-f", &pattern])
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    text.trim().parse().unwrap()
}

/// Returns once it is gone: its connections close before its locks do.
fn kill(pid: u32) {
    let pid = i32::try_from(pid).unwrap();
    // SAFETY: plain syscall; the pid is a process of this test.
    let send = |signal| unsafe { libc::kill(pid, signal) };
    assert_eq!(send(libc::SIGKILL), 0);
    wait_until("it goes on", || send(0) != 0);
}

#[test]
fn the_running_values_are_told_and_others_are_refused() {
    let dir = TempDir::new();
    started(&dir.0);
    let member = ask(&dir.0, VERSION, &[0; 6]).unwrap();
    let told = welcome(&member);
    let binary = sleeps().canonicalize().unwrap();
    assert_eq!((told.budget, told.reserve), (1_000_000_000, 0));
    assert_eq!(Path::new(&told.binary), binary);
    assert_eq!(told.main.0, std::process::id());
    assert_ne!(told.main.1, 0);
    assert_eq!(told.secret.len(), 16);

    let number = |n: u64| [&[1][..], &n.to_be_bytes()].concat();
    let text = |path: &Path| {
        let path = path.to_str().unwrap();
        let len = (path.len() as u32).to_be_bytes();
        [&[1][..], &len, path.as_bytes()].concat()
    };
    let none = || vec![0];
    let link = dir.0.join("link");
    std::os::unix::fs::symlink(&binary, &link).unwrap();
    let same = [
        number(1_000_000_000),
        number(0),
        text(&link),
        none(),
        none(),
        none(),
    ]
    .concat();
    assert_eq!(
        welcome(&ask(&dir.0, VERSION, &same).unwrap()).secret,
        told.secret
    );
    std::fs::remove_file(link).unwrap();

    let program = binary.to_str().unwrap().to_string();
    for (rest, answer) in [
        (
            [number(1), none(), none(), none(), none(), none()],
            (1, "1000000000".to_string()),
        ),
        (
            [none(), number(1), none(), none(), none(), none()],
            (2, "0".to_string()),
        ),
        (
            [
                none(),
                none(),
                text(Path::new("/bin/sh")),
                none(),
                none(),
                none(),
            ],
            (3, program),
        ),
    ] {
        let mut asked = ask(&dir.0, VERSION, &rest.concat()).unwrap();
        assert_eq!(refused(&asked), answer);
        assert_eq!(frame(&mut asked.0), None, "it is closed");
    }
    let other = ask(&dir.0, "0.0.0", b"another layout").unwrap();
    assert_eq!(refused(&other), (0, VERSION.to_string()));
    // None of them was a member, and the first still is one.
    drop(other);
    assert_eq!(
        welcome(&ask(&dir.0, VERSION, &[0; 6]).unwrap()).secret,
        told.secret
    );
    drop(member);
    wait_until("the directory is still there", || !dir.0.exists());
}

/// Starts the program from `cwd` with these further arguments.
fn run_in(cwd: &Path, args: &[&str]) -> Vec<String> {
    let pid = std::process::id().to_string();
    let output = Command::new(PROGRAM)
        .args(args)
        .args(["--node-pid", &pid, "--warm-budget-bytes", "1"])
        .args(["--host-reserve-bytes", "0"])
        .current_dir(cwd)
        .stderr(std::process::Stdio::inherit())
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    text.lines().map(str::to_string).collect()
}

fn with_app(app: &str) -> Vec<u8> {
    let len = (app.len() as u32).to_be_bytes();
    [&[0, 0, 0, 0, 0, 1][..], &len, app.as_bytes()].concat()
}

#[test]
fn only_who_names_the_app_of_the_directory_gets_in() {
    let dir = TempDir::new();
    let path = dir.0.to_str().unwrap();
    let sleeps = sleeps();
    let program = ["--dir", path, "--binary", sleeps.to_str().unwrap()];
    let start_as = |app: &[&str]| run_in(Path::new("/"), &[&program[..], app].concat());
    let named = format!("dir {path}");
    assert_eq!(
        start_as(&["--app", "a"]),
        [VERSION, "ready", &named, "app a"]
    );
    for rest in [vec![0; 6], with_app("b"), with_app("")] {
        let asked = ask(&dir.0, VERSION, &rest).unwrap();
        assert_eq!(refused(&asked), (4, "a".to_string()));
    }
    let member = ask(&dir.0, VERSION, &with_app("a")).unwrap();
    let secret = welcome(&member).secret;

    // The directory itself says so once its supervisor is dead.
    kill(pid_of(&dir.0));
    read_to_end(member.0);
    for other in [&["--app", "b"][..], &[]] {
        let error = format!("error: {path} is another app's");
        assert_eq!(start_as(other), [VERSION, &error]);
    }
    assert_eq!(start_as(&["--app", "a"])[1], "ready");
    let again = ask(&dir.0, VERSION, &with_app("a")).unwrap();
    assert_eq!(welcome(&again).secret, secret);
    drop(again);
    wait_until("the directory is still there", || !dir.0.exists());

    // One that names no app but holds something is nobody's to take.
    std::fs::create_dir(&dir.0).unwrap();
    let private = std::os::unix::fs::PermissionsExt::from_mode(0o700);
    std::fs::set_permissions(&dir.0, private).unwrap();
    std::fs::write(dir.0.join("token"), [7; 16]).unwrap();
    assert!(start_as(&["--app", "a"])[1].starts_with("error: "));
    assert_eq!(std::fs::read(dir.0.join("token")).unwrap(), [7; 16]);
}

/// Another directory of this user, at `path`, with something in it.
fn put_another(path: &Path) {
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(path)
        .unwrap();
    std::fs::write(path.join("owner.lock"), "theirs").unwrap();
}

fn is_untouched(path: &Path) {
    let names: Vec<_> = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, ["owner.lock"]);
    let bytes = std::fs::read(path.join("owner.lock")).unwrap();
    assert_eq!(bytes, b"theirs");
}

#[test]
fn the_program_stays_in_its_directory_when_another_takes_the_path() {
    let base = TempDir::new();
    let (dir, away) = (base.0.join("d"), base.0.join("away"));
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(&dir)
        .unwrap();
    // Relative paths are those of where it was started.
    std::fs::copy(sleeps(), base.0.join("sleeps.sh")).unwrap();
    let relative = ["--dir", "d", "--binary", "./sleeps.sh"];
    let named = format!("dir {}", base.0.canonicalize().unwrap().join("d").display());
    assert_eq!(run_in(&base.0, &relative), [VERSION, "ready", &named]);
    let first = join(&dir);
    std::fs::rename(&dir, &away).unwrap();
    put_another(&dir);
    // A new process still comes up in the first one.
    kill(process_of(&away, "1.1"));
    wait_until("no other came", || away.join("1.2/process").exists());

    // So does the next supervisor, started in it.
    kill(pid_of(Path::new("d")));
    read_to_end(first);
    let binary = base.0.join("sleeps.sh");
    let path = dir.to_str().unwrap();
    let given = ["--dir", path, "--binary", binary.to_str().unwrap()];
    let given = [&given[..], &["--by-descriptor"]].concat();
    assert_eq!(run_in(&away, &given)[1], "ready");
    drop(join(&away));
    wait_until("the directory is still there", || !away.exists());
    is_untouched(&dir);
}

#[test]
fn a_host_of_another_version_ends_the_supervisor_it_has_just_started() {
    let dir = TempDir::new();
    started(&dir.0);
    let begun = Instant::now();
    let other = ask(&dir.0, "0.0.0", &[]).unwrap();
    assert_eq!(refused(&other), (0, VERSION.to_string()));
    wait_until("the directory is still there", || !dir.0.exists());
    assert!(begun.elapsed() < Duration::from_secs(8));
}

#[test]
fn a_connection_without_a_whole_join_is_closed_and_is_no_member() {
    let dir = TempDir::new();
    started(&dir.0);
    let member = join(&dir.0);
    let whole = join_frame(VERSION, &[0; 6]);
    let mut wrong_type = whole.clone();
    wrong_type[4] = 2;
    let mut too_long = whole.clone();
    too_long[..4].copy_from_slice(&(8 * 1024u32 + 1).to_be_bytes());
    let longer = join_frame(VERSION, &[0; 7]);
    for bytes in [&wrong_type, &too_long, &longer] {
        let mut stream = UnixStream::connect(dir.0.join("ctl.sock")).unwrap();
        stream.set_read_timeout(Some(common::TIMEOUT)).unwrap();
        let begun = Instant::now();
        stream.write_all(bytes).unwrap();
        assert_eq!(answer(&mut stream), None);
        assert!(begun.elapsed() < Duration::from_millis(1500), "at once");
    }
    // One that says nothing, and one that goes on byte by byte.
    let mut silent = UnixStream::connect(dir.0.join("ctl.sock")).unwrap();
    let mut slow = UnixStream::connect(dir.0.join("ctl.sock")).unwrap();
    let begun = Instant::now();
    // Before anybody closes: macOS refuses it after that.
    silent.set_read_timeout(Some(common::TIMEOUT)).unwrap();
    slow.set_read_timeout(Some(common::TIMEOUT)).unwrap();
    for byte in &whole[..whole.len() - 1] {
        if slow.write_all(&[*byte]).is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    assert_eq!(answer(&mut slow), None);
    assert_eq!(answer(&mut silent), None);
    assert!(begun.elapsed() >= Duration::from_secs(2));
    // Neither has ended the pool.
    drop(join(&dir.0));
    drop(member);
    wait_until("the directory is still there", || !dir.0.exists());
}

#[test]
fn the_secret_outlives_the_supervisor_and_a_known_one_is_taken() {
    let dir = TempDir::new();
    started(&dir.0);
    let known = [7; 16];
    let first = ask(&dir.0, VERSION, &with_secret(&known)).unwrap();
    assert_eq!(welcome(&first).secret, known);
    let second = ask(&dir.0, VERSION, &with_secret(&[8; 16])).unwrap();
    assert_eq!(welcome(&second).secret, known, "there is only one");
    let token = std::fs::metadata(dir.0.join("token")).unwrap();
    let mode = std::os::unix::fs::MetadataExt::mode(&token);
    assert_eq!((token.len(), mode & 0o777), (16, 0o400));

    kill(pid_of(&dir.0));
    read_to_end(first.0);
    started(&dir.0);
    let again = ask(&dir.0, VERSION, &[0; 6]).unwrap();
    assert_eq!(welcome(&again).secret, known);
    // One that is not whole was never told to anybody.
    kill(pid_of(&dir.0));
    read_to_end(again.0);
    std::fs::remove_file(dir.0.join("token")).unwrap();
    std::fs::write(dir.0.join("token"), [7; 15]).unwrap();
    started(&dir.0);
    let last = ask(&dir.0, VERSION, &with_secret(&[9; 16])).unwrap();
    assert_eq!(welcome(&last).secret, [9; 16]);
    drop(last);
    wait_until("the directory is still there", || !dir.0.exists());
}

#[test]
fn without_the_secret_an_old_process_is_ended_before_anybody_joins() {
    let file = |dir: &Path| dir.join("token");
    type Change = Box<dyn Fn(&Path)>;
    let changes: [(&str, bool, Change); 4] = [
        (
            "lost",
            true,
            Box::new(move |dir| std::fs::remove_file(file(dir)).unwrap()),
        ),
        (
            "half written",
            true,
            Box::new(move |dir| {
                std::fs::remove_file(file(dir)).unwrap();
                std::fs::write(file(dir), [7; 8]).unwrap();
            }),
        ),
        (
            "unreadable",
            true,
            Box::new(move |dir| {
                // As a link to itself: root could read a file without rights.
                std::fs::remove_file(file(dir)).unwrap();
                std::os::unix::fs::symlink(file(dir), file(dir)).unwrap();
            }),
        ),
        ("never drawn", false, Box::new(|_| {})),
    ];
    for (name, joined, change) in changes {
        let dir = TempDir::new();
        start_with(&dir.0, &sleeps(), 500, 7);
        let member = joined.then(|| running(&dir.0).0);
        let old = process_of(&dir.0, "1.1");
        kill(pid_of(&dir.0));
        if let Some(member) = member {
            read_to_end(member);
        }
        change(&dir.0);

        start_with(&dir.0, &sleeps(), 1_000_000_000, 0);
        // Nobody has asked yet.
        let line = command_line(old);
        assert!(!line.contains("sleeps.sh"), "{name}: {line}");
        assert!(!dir.0.join("1.1").exists(), "{name}");
        // The other values of the backend stay.
        let (member, told) = running(&dir.0);
        assert_eq!((told.0, told.1), (500, 7), "{name}");
        // A secret that a member knows from before is not needed for that.
        let again = ask(&dir.0, VERSION, &with_secret(&[9; 16])).unwrap();
        assert_ne!(welcome(&again).secret, [9; 16], "{name}");
        drop((member, again));
        wait_until("the directory is still there", || !dir.0.exists());
    }
}

/// Starts the program with these numbers for its process.
fn start_with(dir: &Path, binary: &Path, budget: u64, reserve: u64) {
    let output = Command::new(PROGRAM)
        .args(["--dir".as_ref(), dir.as_os_str()])
        .args(["--binary".as_ref(), binary.as_os_str()])
        .args(["--node-pid", &std::process::id().to_string()])
        .args(["--warm-budget-bytes", &budget.to_string()])
        .args(["--host-reserve-bytes", &reserve.to_string()])
        .stderr(std::process::Stdio::inherit())
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(text.lines().nth(1), Some("ready"), "{text}");
}

fn running(dir: &Path) -> (UnixStream, (u64, u64, PathBuf)) {
    let asked = ask(dir, VERSION, &[0; 6]).unwrap();
    let told = welcome(&asked);
    (asked.0, (told.budget, told.reserve, told.binary.into()))
}

fn process_of(dir: &Path, id: &str) -> u32 {
    let file = dir.join(id).join("process");
    wait_until("no process came", || {
        std::fs::read(&file).is_ok_and(|noted| noted.len() > 4)
    });
    let noted = std::fs::read(file).unwrap();
    u32::from_be_bytes(noted[..4].try_into().unwrap())
}

fn command_line(pid: u32) -> String {
    let output = Command::new("ps")
        .args(["-ww", "-o", "args=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap()
}

fn other_program() -> PathBuf {
    sleeps().with_file_name("exits.sh")
}

#[test]
fn a_later_supervisor_goes_on_with_the_values_of_the_process() {
    for child_dies in [false, true] {
        let dir = TempDir::new();
        let binary = sleeps().canonicalize().unwrap();
        let first = (500, 7, binary.clone());
        start_with(&dir.0, &binary, 500, 7);
        let (member, told) = running(&dir.0);
        assert_eq!(told, first);
        let mut child = process_of(&dir.0, "1.1");
        let mode = std::os::unix::fs::MetadataExt::mode;
        let settings = std::fs::metadata(dir.0.join("settings")).unwrap();
        assert_eq!(mode(&settings) & 0o777, 0o400);
        kill(pid_of(&dir.0));
        read_to_end(member);
        if child_dies {
            kill(child);
        }

        // Started by a member that has set nothing.
        start_with(&dir.0, &other_program(), 1_000_000_000, 0);
        let (member, told) = running(&dir.0);
        assert_eq!(told, first, "{child_dies}");
        let number = |n: u64| [&[1][..], &n.to_be_bytes()].concat();
        let path = binary.to_str().unwrap().as_bytes();
        let path = [&[1][..], &(path.len() as u32).to_be_bytes(), path].concat();
        let original = [number(500), number(7), path, vec![0; 3]].concat();
        welcome(&ask(&dir.0, VERSION, &original).unwrap());
        let other = [number(1_000_000_000), vec![0; 5]].concat();
        let other = ask(&dir.0, VERSION, &other).unwrap();
        assert_eq!(refused(&other), (1, "500".to_string()));
        if child_dies {
            child = process_of(&dir.0, "2.1");
        }
        let line = command_line(child);
        assert!(line.contains(binary.to_str().unwrap()), "{line}");
        assert!(line.contains("--warm-budget-bytes 500 "), "{line}");
        assert!(line.contains("--host-reserve-bytes 7 "), "{line}");
        drop(member);
        wait_until("the directory is still there", || !dir.0.exists());
    }
}

#[test]
fn without_a_process_or_a_record_a_supervisor_goes_by_its_own_values() {
    let binary = sleeps().canonicalize().unwrap();
    type Change = fn(&Path);
    // The next process; without a record one incarnation is for ending the old one.
    let changes: [(Change, &str); 4] = [
        (
            |dir| std::fs::remove_dir_all(dir.join("1.1")).unwrap(),
            "2.1",
        ),
        (
            |dir| std::fs::remove_file(dir.join("settings")).unwrap(),
            "3.1",
        ),
        (|dir| put_record(dir, format!("{VERSION}\n500\n")), "3.1"),
        (
            |dir| put_record(dir, "0.0.0-other\n500\n7\n/x".to_string()),
            "2.1",
        ),
    ];
    for (change, next) in changes {
        let dir = TempDir::new();
        start_with(&dir.0, &binary, 500, 7);
        let (member, _) = running(&dir.0);
        process_of(&dir.0, "1.1");
        kill(pid_of(&dir.0));
        read_to_end(member);
        kill_child(&dir.0, "1.1");
        change(&dir.0);
        let own = (600, 8, binary.clone());
        start_with(&dir.0, &binary, 600, 8);
        let (member, told) = running(&dir.0);
        assert_eq!(told, own);
        // The next one goes on with these.
        process_of(&dir.0, next);
        kill(pid_of(&dir.0));
        read_to_end(member);
        start_with(&dir.0, &other_program(), 500, 7);
        let (member, told) = running(&dir.0);
        assert_eq!(told, own);
        drop(member);
        wait_until("the directory is still there", || !dir.0.exists());
    }
}

/// Its script may have a helper of its own, which holds the lock a moment longer.
fn kill_child(dir: &Path, id: &str) {
    kill(process_of(dir, id));
    let lock = dir.join(id).join("lock");
    wait_until("the lock is still held", || {
        std::fs::File::open(&lock).unwrap().try_lock().is_ok()
    });
}

/// As the version `9.9.9` would have it, whatever it writes after its first line.
fn of_another_version(record: &str) -> String {
    let (_, rest) = record.split_once('\n').unwrap();
    format!("9.9.9\nnew\n{rest}")
}

#[test]
fn a_process_of_another_version_is_left_alone() {
    let dir = TempDir::new();
    started(&dir.0);
    let member = ask(&dir.0, VERSION, &[0; 6]).unwrap();
    let secret = welcome(&member).secret;
    let child = process_of(&dir.0, "1.1");
    kill(pid_of(&dir.0));
    read_to_end(member.0);
    let settings = dir.0.join("settings");
    let ours = std::fs::read_to_string(&settings).unwrap();
    put_record(&dir.0, of_another_version(&ours));
    let entries = || {
        let entries = std::fs::read_dir(&dir.0).unwrap();
        let mut names: Vec<_> = entries.map(|entry| entry.unwrap().file_name()).collect();
        names.sort();
        names
    };
    let before = entries();

    let told = run(Path::new(PROGRAM), &dir.0, &sleeps(), Stdio::inherit());
    assert_eq!(told, [VERSION, "other", "version 9.9.9"]);
    assert_eq!(entries(), before);
    assert_eq!(std::fs::read(dir.0.join("token")).unwrap(), secret);
    let after = std::fs::read_to_string(&settings).unwrap();
    assert_eq!(after, of_another_version(&ours));
    assert!(command_line(child).contains("sleeps.sh"));

    // One of its own version still takes it over.
    put_record(&dir.0, ours.clone());
    started(&dir.0);
    let member = ask(&dir.0, VERSION, &[0; 6]).unwrap();
    assert_eq!(welcome(&member).secret, secret);
    assert!(command_line(child).contains("sleeps.sh"));

    // Once the process is dead, any version may start.
    kill(pid_of(&dir.0));
    read_to_end(member.0);
    put_record(&dir.0, of_another_version(&ours));
    kill_child(&dir.0, "1.1");
    started(&dir.0);
    let member = join(&dir.0);
    process_of(&dir.0, "3.1");
    drop(member);
    wait_until("the directory is still there", || !dir.0.exists());
}

/// What the sandbox process itself got.
#[cfg(target_os = "linux")]
fn is_locked(pid: u32) -> bool {
    // Right after its start both may still be empty.
    let of = |file: &str| std::fs::read(format!("/proc/{pid}/{file}")).unwrap();
    wait_until("it did not start", || !of("cmdline").is_empty());
    let all = of("environ");
    let mut all = all.split(|b| *b == 0);
    !all.any(|one| one == b"ISO4_NO_OS_SANDBOX=1")
}

/// Starts the program as a host does that wants the lock, or not.
#[cfg(target_os = "linux")]
fn start_locked(dir: &Path, locked: bool) {
    let mut command = Command::new(PROGRAM);
    command
        .args(["--dir".as_ref(), dir.as_os_str()])
        .args(["--binary".as_ref(), sleeps().as_os_str()])
        .args(["--node-pid", &std::process::id().to_string()])
        .args(["--warm-budget-bytes", "500", "--host-reserve-bytes", "7"])
        .env("ISO4_NO_OS_SANDBOX", if locked { "0" } else { "1" });
    let output = command.stderr(std::process::Stdio::inherit()).output();
    let text = String::from_utf8(output.unwrap().stdout).unwrap();
    assert_eq!(text.lines().nth(1), Some("ready"), "{text}");
}

/// Of a member that wants the lock, or not.
#[cfg(target_os = "linux")]
fn with_lock(locked: bool) -> Vec<u8> {
    vec![0, 0, 0, 1, u8::from(locked), 0, 0]
}

#[test]
#[cfg(target_os = "linux")]
fn nobody_ends_up_with_the_other_lock() {
    for locked in [true, false] {
        let dir = TempDir::new();
        start_locked(&dir.0, locked);
        let refused_other = || {
            let other = ask(&dir.0, VERSION, &with_lock(!locked)).unwrap();
            let running = if locked { "on" } else { "off" };
            assert_eq!(refused(&other), (5, running.to_string()));
        };
        refused_other();
        let member = ask(&dir.0, VERSION, &with_lock(locked)).unwrap();
        welcome(&member);
        assert_eq!(is_locked(process_of(&dir.0, "1.1")), locked);

        // The next one, started by somebody else, and each further process.
        kill(pid_of(&dir.0));
        read_to_end(member.0);
        start_locked(&dir.0, !locked);
        refused_other();
        let member = ask(&dir.0, VERSION, &with_lock(locked)).unwrap();
        welcome(&member);
        kill(process_of(&dir.0, "1.1"));
        assert_eq!(is_locked(process_of(&dir.0, "2.1")), locked);
        drop(member);
        wait_until("the directory is still there", || !dir.0.exists());
    }
}

#[test]
#[cfg(target_os = "linux")]
fn a_process_that_nobody_knows_the_lock_of_is_replaced_by_a_locked_one() {
    for locked in [true, false] {
        let dir = TempDir::new();
        start_locked(&dir.0, false);
        let member = ask(&dir.0, VERSION, &with_lock(false)).unwrap();
        let child = process_of(&dir.0, "1.1");
        kill(pid_of(&dir.0));
        read_to_end(member.0);
        std::fs::remove_file(dir.0.join("settings")).unwrap();
        start_locked(&dir.0, locked);
        // SAFETY: signal 0 only asks whether the process is there.
        let there = unsafe { libc::kill(i32::try_from(child).unwrap(), 0) } == 0;
        assert!(!there, "the old one goes on");
        let member = ask(&dir.0, VERSION, &with_lock(true)).unwrap();
        welcome(&member);
        assert!(is_locked(process_of(&dir.0, "3.1")));
        drop(member);
        wait_until("the directory is still there", || !dir.0.exists());
    }
}

fn put_record(dir: &Path, text: String) {
    let path = dir.join("settings");
    std::fs::remove_file(&path).unwrap();
    std::fs::write(path, text).unwrap();
}

#[test]
fn a_link_that_moves_changes_no_program_of_a_running_pool() {
    let base = TempDir::new();
    let (dir, link) = (base.0.join("d"), base.0.join("link"));
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(&dir)
        .unwrap();
    let binary = sleeps().canonicalize().unwrap();
    std::os::unix::fs::symlink(&binary, &link).unwrap();
    start_with(&dir, &link, 1, 0);
    let (member, told) = running(&dir);
    assert_eq!(told.2, binary);
    let child = process_of(&dir, "1.1");
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(other_program(), &link).unwrap();
    kill(child);
    let line = command_line(process_of(&dir, "1.2"));
    assert!(line.contains(binary.to_str().unwrap()), "{line}");
    drop(member);
    wait_until("the directory is still there", || !dir.exists());
}

/// As a member of the app of `main` starts the next one.
fn started_for(dir: &Path, main: (u32, u64)) {
    let output = Command::new(PROGRAM)
        .args(["--dir".as_ref(), dir.as_os_str()])
        .args(["--binary".as_ref(), sleeps().as_os_str()])
        .args(["--node-pid", &std::process::id().to_string()])
        .args(["--warm-budget-bytes", "1000000000"])
        .args(["--host-reserve-bytes", "0"])
        .args(["--main-pid", &main.0.to_string()])
        .args(["--main-start", &main.1.to_string()])
        .stderr(std::process::Stdio::inherit())
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(text.lines().nth(1), Some("ready"), "{text}");
}

#[test]
fn who_leaves_a_new_supervisor_first_does_not_end_the_process_of_the_others() {
    let dir = TempDir::new();
    started(&dir.0);
    let member = ask(&dir.0, VERSION, &[0; 6]).unwrap();
    let Welcome { secret, main, .. } = welcome(&member);
    let child = i32::try_from(process_of(&dir.0, "1.1")).unwrap();
    kill(pid_of(&dir.0));
    read_to_end(member.0);
    started_for(&dir.0, main);
    let begun = Instant::now();
    let visitor = join(&dir.0);
    visitor.shutdown(std::net::Shutdown::Write).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let back = ask(&dir.0, VERSION, &[0; 6]).unwrap();
    assert_eq!(welcome(&back).secret, secret);
    // It is not the last one any more, so it need not wait longer.
    read_to_end(visitor);
    std::thread::sleep(Duration::from_millis(600).saturating_sub(begun.elapsed()));
    // SAFETY: signal 0 only asks whether the process is there.
    assert_eq!(unsafe { libc::kill(child, 0) }, 0, "it was ended");
    drop(back);
    wait_until("the directory is still there", || !dir.0.exists());
}

/// `supervisor` starts the one that follows. How long it ran until it ended with
/// its only member, counted from before its start and from after it.
fn runs_for(supervisor: fn(&Path, (u32, u64))) -> (Duration, Duration) {
    let dir = TempDir::new();
    started(&dir.0);
    let member = ask(&dir.0, VERSION, &[0; 6]).unwrap();
    let main = welcome(&member).main;
    process_of(&dir.0, "1.1");
    kill(pid_of(&dir.0));
    read_to_end(member.0);
    let launched = Instant::now();
    supervisor(&dir.0, main);
    let begun = Instant::now();
    drop(join(&dir.0));
    wait_until("the directory is still there", || !dir.0.exists());
    (launched.elapsed(), begun.elapsed())
}

#[test]
fn only_a_shared_supervisor_waits_for_others() {
    const WAIT: Duration = Duration::from_millis(500);
    // A busy machine may be slow once.
    assert!((0..3).any(|_| runs_for(|dir, _| started(dir)).1 < WAIT));
    // Its wait begins somewhere in its start.
    assert!(runs_for(started_for).0 >= WAIT);
}

#[test]
fn a_second_program_says_that_one_runs() {
    let dir = TempDir::new();
    started(&dir.0);
    let member = join(&dir.0);
    let named = format!("dir {}", dir.0.display());
    let lines = run(Path::new(PROGRAM), &dir.0, &sleeps(), Stdio::inherit());
    assert_eq!(lines, [VERSION, "running", &named]);
    // It changed nothing.
    let other = join(&dir.0);
    drop(member);
    std::thread::sleep(Duration::from_millis(50));
    assert!(dir.0.exists());
    drop(other);
    wait_until("the directory is still there", || !dir.0.exists());
}

#[test]
fn the_child_does_not_hold_the_owners_lock() {
    let dir = TempDir::new();
    started(&dir.0);
    let member = join(&dir.0);
    wait_until("no process came", || dir.0.join("1.1/process").exists());
    kill(pid_of(&dir.0));
    read_to_end(member);
    // The process is still there and must not keep the next one out.
    started(&dir.0);
    drop(join(&dir.0));
    wait_until("the directory is still there", || !dir.0.exists());
}

/// Starts and joins until welcomed, as a host does; returns the secret too,
/// which is drawn anew in every backend.
fn member(dir: &Path, tries: &AtomicUsize) -> (UnixStream, Vec<u8>) {
    let deadline = Instant::now() + common::TIMEOUT;
    loop {
        assert!(Instant::now() < deadline, "never welcome");
        if let Some(asked) = ask(dir, VERSION, &[0; 6]) {
            let secret = welcome(&asked).secret;
            return (asked.0, secret);
        }
        tries.fetch_add(1, Ordering::Relaxed);
        // What the app's directory does for itself in shared mode.
        let _ = std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
            .create(dir);
        let lines = run(Path::new(PROGRAM), dir, &sleeps(), Stdio::inherit());
        if lines.get(1).is_none_or(|line| line != "ready") {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

#[test]
fn many_at_once_and_while_the_last_one_leaves_are_never_in_two_backends() {
    const MEMBERS: usize = 6;
    let base = TempDir::new();
    let tries = AtomicUsize::new(0);
    for round in 0..30 {
        let dir = base.0.join(format!("d{}", round % 2));
        let together = Barrier::new(MEMBERS);
        let stays: Vec<(Vec<u8>, Instant, Instant)> = std::thread::scope(|scope| {
            let members: Vec<_> = (0..MEMBERS)
                .map(|n| {
                    let (dir, together, tries) = (&dir, &together, &tries);
                    scope.spawn(move || {
                        together.wait();
                        let (stream, secret) = member(dir, tries);
                        let from = Instant::now();
                        // In every other round some join while the others leave.
                        if round % 2 == 0 {
                            together.wait();
                        } else {
                            std::thread::sleep(Duration::from_micros(n as u64 * 700));
                        }
                        let to = Instant::now();
                        drop(stream);
                        (secret, from, to)
                    })
                })
                .collect();
            members.into_iter().map(|m| m.join().unwrap()).collect()
        });
        for (secret, from, to) in &stays {
            for (other, other_from, other_to) in &stays {
                let overlap = from < other_to && other_from < to;
                assert!(secret == other || !overlap, "two backends in round {round}");
            }
        }
        wait_until("the directory is still there", || !dir.exists());
    }
}

#[test]
fn many_that_replace_a_killed_supervisor_end_up_with_one() {
    let base = TempDir::new();
    let dir = base.0.join("d");
    let tries = AtomicUsize::new(0);
    let (mut last, secret) = member(&dir, &tries);
    for _ in 0..10 {
        kill(pid_of(&dir));
        read_to_end(last);
        let members: Vec<_> = std::thread::scope(|scope| {
            let members: Vec<_> = (0..5)
                .map(|_| scope.spawn(|| member(&dir, &tries)))
                .collect();
            members.into_iter().map(|m| m.join().unwrap()).collect()
        });
        pid_of(&dir);
        assert!(members.iter().all(|(_, other)| *other == secret));
        last = members.into_iter().next().unwrap().0;
    }
    drop(last);
    wait_until("the directory is still there", || !dir.exists());
}
