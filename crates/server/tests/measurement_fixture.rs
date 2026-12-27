//! Throwaway fixture of a mutation time measurement: starts the program, shows
//! which file the running process was started from, then checks its answer.
#![cfg(target_os = "linux")]
#![expect(clippy::unwrap_used, reason = "test helpers")]

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};

/// Kills and reaps the child however the test ends.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn sha256(path: &str) -> String {
    let out = Command::new("sha256sum").arg(path).output().unwrap();
    assert!(out.status.success(), "sha256sum {path}: {out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    text.split_whitespace().next().unwrap().to_string()
}

#[test]
fn the_running_program_answers_the_fixture() {
    let built = env!("CARGO_BIN_EXE_iso4-v8");
    let mut running = Running(
        Command::new(built)
            .arg("--measurement-fixture")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut answer = String::new();
    BufReader::new(running.0.stdout.take().unwrap())
        .read_line(&mut answer)
        .unwrap();

    // The process still waits for the end of its input, so the link is live.
    let live = format!("/proc/{}/exe", running.0.id());
    let exe = std::fs::read_link(&live).unwrap();
    let (running_sha256, built_sha256) = (sha256(&live), sha256(built));
    // Written past the test harness, which would hide it when the test passes.
    let line = format!(
        "\nMEASUREMENT-FINGERPRINT {{\"exe\":{exe:?},\"built\":{built:?},\"runningSha256\":\"{running_sha256}\",\"builtSha256\":\"{built_sha256}\",\"answer\":{:?}}}\n",
        answer.trim_end()
    );
    std::io::stderr().write_all(line.as_bytes()).unwrap();
    assert_eq!(exe, std::fs::canonicalize(built).unwrap());
    assert_eq!(running_sha256, built_sha256);

    assert_eq!(answer, "3 4 4\n");
}
