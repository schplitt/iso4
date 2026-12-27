//! The supervisor program without a sandbox behind it.
#![expect(clippy::unwrap_used, reason = "test helpers")]

mod common;

use common::{join, next, read_to_end, start, wait_until, Message, TempDir};
use std::net::Shutdown;
use std::path::{Path, PathBuf};
use std::process::Command;

const PROGRAM: &str = env!("CARGO_BIN_EXE_iso4-supervisor");
const VERSION: &str = iso4_wire::frame::VERSION;

fn script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(name)
}

#[test]
fn a_bad_start_names_the_version_and_the_reason() {
    let dir = TempDir::new();
    let path = dir.0.to_str().unwrap();
    let own = std::process::id().to_string();
    let rest = ["--warm-budget-bytes", "1", "--host-reserve-bytes", "0"];
    for (args, reason) in [
        (vec!["--flag", "x"], "unknown argument: --flag"),
        (vec!["--dir"], "--dir has no value"),
        (vec!["--node-pid", "x"], "--node-pid must be a whole number"),
        (vec!["--dir", path], "--binary is required"),
        (
            [
                &["--dir", path, "--binary", "/x", "--node-pid", "1"][..],
                &rest,
            ]
            .concat(),
            "did not start this one",
        ),
        (
            [
                &["--dir", path, "--binary", "/x", "--node-pid", &own][..],
                &["--main-pid", &own, "--main-start", "1"],
                &rest,
            ]
            .concat(),
            "the app's main process has ended",
        ),
        (
            vec!["--dir", path, "--main-pid", "1"],
            "--main-pid and --main-start go together",
        ),
        (vec![], "either --dir or --shared-in is required"),
        (
            vec!["--shared-in", path, "--connected"],
            "--script, --no-script or --thread is required",
        ),
        (
            [
                &["--dir", "/nowhere", "--binary", "/x", "--node-pid", &own][..],
                &rest,
            ]
            .concat(),
            "cannot use the pool directory: No such file",
        ),
    ] {
        let output = Command::new(PROGRAM).args(&args).output().unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0], VERSION);
        assert!(lines[1].starts_with("error: "), "{lines:?}");
        assert!(lines[1].contains(reason), "{lines:?}");
    }
}

#[test]
fn a_process_that_ends_before_it_is_ready_is_tried_again_after_a_doubling_wait() {
    let dir = TempDir::new();
    let lines = start(Path::new(PROGRAM), &dir.0, &script("exits.sh"));
    assert_eq!(lines, [VERSION, "ready"]);
    let mut host = join(&dir.0);
    let mut last = 0;
    for retry in [250, 500, 1000] {
        let Some(Message::Gone {
            id,
            was_ready,
            exit,
            retry_ms,
            ..
        }) = next(&mut host)
        else {
            panic!("not gone");
        };
        assert!(id > last);
        last = id;
        assert_eq!((was_ready, exit, retry_ms), (false, (1, 3), retry));
    }
    // One that joins later is told the last end.
    let mut other = join(&dir.0);
    assert!(matches!(next(&mut other), Some(Message::Gone { id, .. }) if id >= last));
    other.shutdown(Shutdown::Write).unwrap();
    read_to_end(other);
    assert!(dir.0.exists(), "the first is still there");
    host.shutdown(Shutdown::Write).unwrap();
    read_to_end(host);
    assert!(!dir.0.exists());
}

#[test]
fn a_directory_that_others_can_open_is_refused_and_left() {
    let dir = TempDir::new();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o701);
    std::fs::set_permissions(&dir.0, mode).unwrap();
    let lines = start(Path::new(PROGRAM), &dir.0, &script("sleeps.sh"));
    assert!(
        lines[1].contains("other users have rights on it"),
        "{lines:?}"
    );
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
}

#[test]
fn a_program_that_is_missing_is_named() {
    let dir = TempDir::new();
    start(Path::new(PROGRAM), &dir.0, Path::new("/nowhere/iso4-v8"));
    let mut host = join(&dir.0);
    let Some(Message::Gone { text, exit, .. }) = next(&mut host) else {
        panic!("not gone");
    };
    assert_eq!(exit, (0, 0));
    assert!(text.contains("No such file"), "{text}");
}

#[test]
fn without_a_host_that_connects_nothing_stays() {
    let dir = TempDir::new();
    start(Path::new(PROGRAM), &dir.0, &script("sleeps.sh"));
    wait_until("the directory is still there", || !dir.0.exists());
}
