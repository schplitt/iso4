//! The process's stderr lines. `eprintln!` panics when the write fails, and
//! a release build aborts on panic; [`log!`](crate::log!) drops the line, or
//! what is left of it after a short write.

use std::io::Write as _;

/// One line to stderr in a single write. A failed write is ignored.
pub fn write_line(args: std::fmt::Arguments<'_>) {
    let mut line = args.to_string();
    line.push('\n');
    let _ = std::io::stderr().write_all(line.as_bytes());
    #[cfg(any(test, feature = "test-support"))]
    if crate::native::unprotected() {
        in_test_output(&line);
    }
}

/// The line once more, through the macro whose output the test harness keeps
/// and shows under a test that fails. A failed write is ignored here too.
#[cfg(any(test, feature = "test-support"))]
#[expect(clippy::print_stderr, reason = "only this macro's output is kept")]
fn in_test_output(line: &str) {
    let _ = std::panic::catch_unwind(|| eprint!("{line}"));
}

/// `eprintln!` that never panics.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        $crate::log::write_line(format_args!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};

    const CHILD: &str = "ISO4_TEST_LOG_CHILD";

    /// This test binary again, running only the test `name` as the child.
    fn child(name: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().expect("test binary"));
        command
            .args([
                &format!("log::tests::{name}"),
                "--exact",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .env_remove("RUST_TEST_NOCAPTURE");
        command
    }

    #[test]
    fn a_failed_test_shows_the_lines_its_threads_logged() {
        if std::env::var_os(CHILD).is_some() {
            std::thread::spawn(|| crate::log!("why it failed"))
                .join()
                .expect("the thread logs");
            panic!("fails on purpose");
        }
        let out = child("a_failed_test_shows_the_lines_its_threads_logged")
            .output()
            .expect("child runs");
        // The harness prints what it kept on stdout; the raw line is on stderr.
        let kept = String::from_utf8_lossy(&out.stdout);
        assert!(!out.status.success(), "{kept}");
        assert!(kept.contains("why it failed\n"), "{kept}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("why it failed\n"));
    }

    #[test]
    fn a_broken_stderr_does_not_fail_a_test_that_logs() {
        if std::env::var_os(CHILD).is_some() {
            crate::log!("nobody reads this");
            println!("still running");
            return;
        }
        let (stderr, reader) = std::os::unix::net::UnixStream::pair().expect("a socket pair");
        drop(reader);
        let out = child("a_broken_stderr_does_not_fail_a_test_that_logs")
            .arg("--nocapture")
            .stderr(Stdio::from(std::os::fd::OwnedFd::from(stderr)))
            .output()
            .expect("child runs");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{stdout}");
        assert!(stdout.contains("still running"), "{stdout}");
    }
}
