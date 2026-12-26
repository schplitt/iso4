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
}

static LOG: Mutex<Log> = Mutex::new(Log {
    lines: None,
    dropped: 0,
});

/// Logs a line, or drops it: never waits for stderr. What still waits when the
/// process ends is lost.
pub(crate) fn log(line: fmt::Arguments<'_>) {
    let mut log = LOG.lock().unwrap_or_else(|p| p.into_inner());
    let dropped = match log.dropped {
        0 => String::new(),
        n => format!("[iso4-pool] log lines dropped here: {n}\n"),
    };
    let text = format!("{dropped}[iso4-pool] {line}\n");
    if log.lines.is_none() {
        log.lines = start_writer().ok();
    }
    let sent = log.lines.as_ref().map(|lines| lines.try_send(text));
    // Without a thread the line is dropped and counted: writing it here could wait.
    log.dropped = match sent {
        Some(Ok(())) => 0,
        _ => log.dropped + 1,
    };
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
