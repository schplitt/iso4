//! `crates/lost_panics.rs` turns a run red for a panic no test took. The cases
//! run in a fresh copy of this program, because a red one ends it.
#![expect(clippy::unwrap_used, reason = "test helpers")]

#[path = "../../lost_panics.rs"]
mod lost_panics;

use lost_panics::panic_of;
use std::panic::catch_unwind;
use std::process::{Command, Stdio};
use std::sync::mpsc;
#[cfg(target_os = "linux")]
use std::sync::Mutex;
use std::thread::{Builder, JoinHandle};
use std::time::{Duration, Instant};

const CASE: &str = "ISO4_TEST_LOST_PANICS_CASE";

/// The thread of the case "late" and what lets it panic.
#[cfg(target_os = "linux")]
static LATE: Mutex<Option<(mpsc::Sender<()>, JoinHandle<()>)>> = Mutex::new(None);

// Runs after every `atexit` handler, so when the check has looked already.
#[cfg(target_os = "linux")]
#[used]
#[link_section = ".fini_array"]
static AFTER_THE_CHECK: extern "C" fn() = panic_late;

#[cfg(target_os = "linux")]
extern "C" fn panic_late() {
    if let Some((go, thread)) = LATE.lock().unwrap().take() {
        go.send(()).unwrap();
        let _ = thread.join();
    }
}

/// Runs one test alone in a fresh copy; returns the exit code (none if it had
/// to be killed), stdout and stderr.
fn run(test: &str, case: &str, args: &[&str]) -> (Option<i32>, String, String) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact"])
        .args(args)
        .env(CASE, case)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            child.kill().unwrap();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let out = child.wait_with_output().unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Waits until the thread has ended, then drops its handle without a join.
fn detach(thread: JoinHandle<()>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !thread.is_finished() {
        assert!(Instant::now() < deadline, "the thread never ended");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn panics(text: &'static str) -> JoinHandle<()> {
    std::thread::spawn(move || panic!("{text}"))
}

fn run_case(case: &str) {
    match case {
        "unnamed" => detach(panics("lost")),
        "named" => {
            let thread = Builder::new().name("iso4-lost".to_string());
            detach(thread.spawn(|| panic!("lost")).unwrap());
        }
        "named like a test" => {
            let thread = Builder::new().name("an_expected_panic".to_string());
            detach(thread.spawn(|| panic!("lost")).unwrap());
        }
        "joined" => assert!(panics("lost").join().is_err()),
        "first of two" => {
            let thread = std::thread::spawn(|| {
                assert!(catch_unwind(|| panic!("lost")).is_err());
                panic!("taken");
            });
            assert_eq!(panic_of(thread).downcast_ref(), Some(&"taken"));
        }
        "other thread" => {
            let (taken, lost) = (panics("taken"), panics("lost"));
            detach(lost);
            panic_of(taken);
        }
        "stderr held" => {
            detach(panics("lost"));
            let (held, is_held) = mpsc::channel();
            std::thread::spawn(move || {
                let _stderr = std::io::stderr().lock();
                held.send(()).unwrap();
                loop {
                    std::thread::park();
                }
            });
            is_held.recv().unwrap();
        }
        #[cfg(target_os = "linux")]
        "late" => {
            let (go, wait) = mpsc::channel();
            let thread = std::thread::spawn(move || {
                wait.recv().unwrap();
                panic!("lost");
            });
            *LATE.lock().unwrap() = Some((go, thread));
        }
        "taken" => {
            let payload = panic_of(panics("taken"));
            assert_eq!(payload.downcast_ref(), Some(&"taken".to_string()));
        }
        "caught in the test" => assert!(catch_unwind(|| panic!("caught")).is_err()),
        "nothing to take" => {
            assert!(catch_unwind(|| panic_of(std::thread::spawn(|| ()))).is_err());
        }
        _ => unreachable!(),
    }
}

#[test]
#[should_panic(expected = "expected here")]
fn an_expected_panic() {
    panic!("expected here");
}

#[test]
fn a_panic_no_test_took_ends_the_run_with_101() {
    const TEST: &str = "a_panic_no_test_took_ends_the_run_with_101";
    if let Ok(case) = std::env::var(CASE) {
        return run_case(&case);
    }

    let logfile = std::env::temp_dir().join(format!("iso4-lost-panics-{}", std::process::id()));
    let logfile = logfile.to_str().unwrap();
    for (case, thread, args) in [
        ("unnamed", "<unnamed>", &[][..]),
        ("unnamed", "<unnamed>", &["--logfile", logfile]),
        ("unnamed", "<unnamed>", &["--test-threads=1"]),
        ("named", "iso4-lost", &[]),
        ("named like a test", "an_expected_panic", &[]),
        ("joined", "<unnamed>", &[]),
        ("first of two", "<unnamed>", &[]),
        ("other thread", "<unnamed>", &[]),
        ("stderr held", "<unnamed>", &[]),
        #[cfg(target_os = "linux")]
        ("late", "<unnamed>", &[]),
    ] {
        let (code, stdout, stderr) = run(TEST, case, args);
        let report = format!("{case} {args:?}: {code:?}\nstdout: {stdout}\nstderr: {stderr}");
        assert_eq!(code, Some(101), "{report}");
        // The harness saw no failure, so the 101 is the recorder's.
        assert!(stdout.contains("test result: ok. 1 passed"), "{report}");
        let own: Vec<&str> = stderr.split("lost panic: ").skip(1).collect();
        assert_eq!(own.len(), 1, "{report}");
        assert!(
            own[0].starts_with(&format!("thread '{thread}' panicked at ")),
            "{report}"
        );
        assert!(own[0].contains("\nlost\n"), "{report}");
        assert!(!own[0].contains("taken"), "{report}");
    }
    let _ = std::fs::remove_file(logfile);

    for (test, case) in [
        (TEST, "taken"),
        (TEST, "caught in the test"),
        (TEST, "nothing to take"),
        ("an_expected_panic", ""),
    ] {
        for args in [&[][..], &["--test-threads=1"]] {
            let (code, stdout, stderr) = run(test, case, args);
            let report =
                format!("{test} {case} {args:?}: {code:?}\nstdout: {stdout}\nstderr: {stderr}");
            assert_eq!(code, Some(0), "{report}");
            assert!(stdout.contains("test result: ok. 1 passed"), "{report}");
            assert!(!stderr.contains("lost panic: "), "{report}");
        }
    }
}
