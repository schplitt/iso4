//! The crate's log lines. One thread writes them, so a stderr that nobody reads
//! holds up no other.

use std::fmt;
use std::io::{self, Write as _};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::Mutex;

/// Lines that wait for the writer; further ones are dropped.
const MAX_WAITING: usize = 1024;

struct Log {
    /// To the writer; `None` until its thread could be started.
    lines: Option<SyncSender<String>>,
    /// Since the last line that got through.
    dropped: u64,
    /// Those of them that were crash records.
    dropped_records: u64,
}

static LOG: Mutex<Log> = Mutex::new(Log {
    lines: None,
    dropped: 0,
    dropped_records: 0,
});

/// Logs a line, or drops it: never waits for stderr. What still waits when the
/// process ends is lost.
pub fn log(line: fmt::Arguments<'_>) {
    write(line, false);
}

/// As [`log`], for the one line of a death.
pub(crate) fn log_crash_record(json: &str) {
    write(format_args!("crash-record {json}"), true);
}

fn write(line: fmt::Arguments<'_>, is_record: bool) {
    let mut log = LOG.lock().unwrap_or_else(|p| p.into_inner());
    if log.lines.is_none() {
        log.lines = start_writer().ok();
    }
    log.send(line, is_record);
}

impl Log {
    fn send(&mut self, line: fmt::Arguments<'_>, is_record: bool) {
        let dropped = match (self.dropped, self.dropped_records) {
            (0, _) => String::new(),
            (n, 0) => format!("[iso4-pool] log lines dropped here: {n}\n"),
            (n, records) => {
                format!("[iso4-pool] log lines dropped here: {n}, crash records: {records}\n")
            }
        };
        let text = format!("{dropped}[iso4-pool] {line}\n");
        let sent = self.lines.as_ref().map(|lines| lines.try_send(text));
        // Without a thread the line is dropped and counted: writing it here could wait.
        (self.dropped, self.dropped_records) = match sent {
            Some(Ok(())) => (0, 0),
            _ => (
                self.dropped + 1,
                self.dropped_records + u64::from(is_record),
            ),
        };
    }
}

/// Never joined: it may wait for stderr without end.
fn start_writer() -> io::Result<SyncSender<String>> {
    let (lines, waiting) = sync_channel::<String>(MAX_WAITING);
    std::thread::Builder::new()
        .name("iso4-pool-log".to_string())
        .spawn(move || {
            for line in waiting {
                // `eprintln!` panics when the write fails.
                let _ = io::stderr().write_all(line.as_bytes());
            }
        })?;
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_line_that_gets_through_says_how_many_crash_records_were_dropped() {
        let (lines, waiting) = sync_channel(1);
        let mut log = Log {
            lines: Some(lines),
            dropped: 0,
            dropped_records: 0,
        };
        let mut send = |line: &str, is_record| log.send(format_args!("{line}"), is_record);
        let next = || waiting.recv().unwrap();
        send("first", false);
        send("lost", false);
        send("lost", true);
        send("lost", true);
        assert_eq!(next(), "[iso4-pool] first\n");
        send("second", true);
        assert_eq!(
            next(),
            "[iso4-pool] log lines dropped here: 3, crash records: 2\n[iso4-pool] second\n"
        );
        send("third", false);
        send("lost", false);
        assert_eq!(next(), "[iso4-pool] third\n");
        send("fourth", false);
        assert_eq!(
            next(),
            "[iso4-pool] log lines dropped here: 1\n[iso4-pool] fourth\n"
        );
    }
}
