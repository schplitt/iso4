//! The process's stderr lines, written through the `log` facade: `[iso4-v8]
//! <msg>` then logfmt `key=value` pairs, one write per line. A failed write
//! drops the line; `eprintln!` would panic, and a release build aborts on panic.

use std::fmt::Write as _;
use std::io::Write as _;

use log::kv::{Error, Key, Value, VisitSource};
use log::{Level, LevelFilter, Log, Metadata, Record};

struct Stderr;

static STDERR: Stderr = Stderr;

impl Log for Stderr {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            write_out(&format_line(record));
        }
    }

    fn flush(&self) {}
}

/// Send `log` records to stderr, filtered at `level`. A logger already set is
/// left alone, level included.
pub fn init(level: LevelFilter) {
    if log::set_logger(&STDERR).is_ok() {
        log::set_max_level(level);
    }
}

/// The level `ISO4_LOG` names, else `trace` under `ISO4_V8_TRACE=1|true`, else
/// `info`. The second value complains about an `ISO4_LOG` that names no level;
/// `off` is not one, so error lines always print.
pub fn level_from_env(
    iso4_log: Option<&str>,
    v8_trace: Option<&str>,
) -> (LevelFilter, Option<String>) {
    let fallback = if matches!(v8_trace, Some("1" | "true")) {
        LevelFilter::Trace
    } else {
        LevelFilter::Info
    };
    match iso4_log.map(str::trim) {
        None | Some("") => (fallback, None),
        Some(raw) => match raw.parse::<LevelFilter>() {
            Ok(level) if level != LevelFilter::Off => (level, None),
            _ => (
                fallback,
                Some(format!(
                    "ISO4_LOG={raw:?} is not one of error, warn, info, debug, trace; using {}",
                    fallback.as_str().to_ascii_lowercase()
                )),
            ),
        },
    }
}

/// Raw bytes kept of one value; a whole prefix id (200 bytes at most) fits.
const VALUE_BYTES: usize = 256;
/// Raw bytes kept of a message.
const MESSAGE_BYTES: usize = 1024;
/// Ends a cut message or value.
const CUT: char = '…';

/// The line for `record`, newline included.
fn format_line(record: &Record<'_>) -> String {
    let mut line = String::from("[iso4-v8] ");
    let (message, cut) = capped(record.args(), MESSAGE_BYTES);
    for c in message.chars() {
        // The message keeps its spaces and quotes; only a line break could
        // forge or split a line.
        if breaks_line(c) {
            push_escaped(&mut line, c);
        } else {
            line.push(c);
        }
    }
    if cut {
        line.push(CUT);
    }
    let _ = record.key_values().visit(&mut Pairs(&mut line));
    line.push('\n');
    line
}

/// The first `cap` bytes of `value`'s text, cut at a char boundary, and
/// whether it was longer. Formatting stops at the cap.
fn capped(value: &dyn std::fmt::Display, cap: usize) -> (String, bool) {
    struct Capped {
        text: String,
        cap: usize,
        cut: bool,
    }
    impl std::fmt::Write for Capped {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            let room = self.cap - self.text.len();
            if s.len() <= room {
                self.text.push_str(s);
                return Ok(());
            }
            let mut end = room;
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            self.text.push_str(&s[..end]);
            self.cut = true;
            Err(std::fmt::Error)
        }
    }
    let mut out = Capped {
        text: String::new(),
        cap,
        cut: false,
    };
    // An error here is the cap, or a Display that failed: keep what came.
    let _ = write!(out, "{value}");
    (out.text, out.cut)
}

/// `value` cut to a little more than any line keeps of it, so a caller copies
/// no more than that; the line still marks it cut.
pub(crate) fn clip(value: &str) -> &str {
    let mut end = VALUE_BYTES + 4;
    if value.len() <= end {
        return value;
    }
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

struct Pairs<'a>(&'a mut String);

impl<'kvs> VisitSource<'kvs> for Pairs<'_> {
    fn visit_pair(&mut self, key: Key<'kvs>, value: Value<'kvs>) -> Result<(), Error> {
        let _ = write!(self.0, " {key}=");
        let (text, cut) = capped(&value, VALUE_BYTES);
        push_value(self.0, &text, cut);
        Ok(())
    }
}

/// A logfmt value: bare when it is one plain token, else quoted. A cut value
/// is always quoted and ends in `…`.
fn push_value(line: &mut String, value: &str, cut: bool) {
    let bare = !cut
        && !value.is_empty()
        && !value
            .chars()
            .any(|c| c == ' ' || c == '=' || c == '"' || c == '\\' || breaks_line(c));
    if bare {
        line.push_str(value);
        return;
    }
    line.push('"');
    for c in value.chars() {
        match c {
            '"' => line.push_str("\\\""),
            '\\' => line.push_str("\\\\"),
            c if breaks_line(c) => push_escaped(line, c),
            c => line.push(c),
        }
    }
    if cut {
        line.push(CUT);
    }
    line.push('"');
}

/// A control character, or a Unicode line or paragraph separator that some
/// collectors split on.
fn breaks_line(c: char) -> bool {
    c.is_control() || c == '\u{2028}' || c == '\u{2029}'
}

fn push_escaped(line: &mut String, c: char) {
    match c {
        '\n' => line.push_str("\\n"),
        '\r' => line.push_str("\\r"),
        '\t' => line.push_str("\\t"),
        c => {
            // Four hex digits, as Go (go-logfmt, Loki) unquotes them; all are BMP.
            let _ = write!(line, "\\u{:04x}", u32::from(c));
        }
    }
}

/// One line to stderr in a single write. A failed write is ignored.
fn write_out(line: &str) {
    let _ = std::io::stderr().write_all(line.as_bytes());
}

/// The facts of one run, gathered as it ends and emitted once its
/// completion has gone to the link.
#[derive(Default)]
pub(crate) struct RunLine {
    pub run_id: u32,
    pub conn: u64,
    pub kind: &'static str,
    pub prefix_id: Option<String>,
    /// `pooled` or `cold`, prefix runs only.
    pub instance: Option<&'static str>,
    pub code_bytes: Option<usize>,
    pub globals: usize,
    pub imports: usize,
    /// `ok`, or the failure's error code.
    pub outcome: &'static str,
    pub duration_ms: f64,
    pub wall_ms: f64,
    pub cpu_ms: f64,
    pub bridge_calls: usize,
    pub stdout_lines: usize,
    pub stderr_lines: usize,
    pub memory_bytes: Option<u64>,
    pub tainted: Option<bool>,
    /// The work after an early Result, when there was any.
    pub grace: Option<GraceLine>,
}

/// The part of a run after its early Result.
pub(crate) struct GraceLine {
    /// `settled`, `truncated` or `failed`.
    pub status: &'static str,
    pub duration_ms: f64,
    pub wall_ms: f64,
    pub cpu_ms: f64,
}

/// What became of a run's completion on the link.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sent {
    /// Handed to the link: on its way, not yet on the wire.
    Ok,
    /// Too large; a minimal stand-in went out instead.
    TooLarge,
    /// The link refused it.
    Failed,
}

impl Sent {
    pub fn as_str(self) -> &'static str {
        match self {
            Sent::Ok => "ok",
            Sent::TooLarge => "too_large",
            Sent::Failed => "failed",
        }
    }
}

impl RunLine {
    /// `debug` for an answered run, its own failure included; `error` when
    /// the runtime could not answer it as it ended.
    pub fn level(&self, sent: Sent) -> Level {
        if sent != Sent::Ok || self.outcome == "ERR_INTERNAL" {
            Level::Error
        } else {
            Level::Debug
        }
    }

    pub fn emit(self, sent: Sent) {
        let level = self.level(sent);
        if !log::log_enabled!(target: "run", level) {
            return;
        }
        let mut pairs: Vec<(&str, String)> = vec![
            ("run_id", self.run_id.to_string()),
            ("conn", self.conn.to_string()),
            ("kind", self.kind.to_string()),
        ];
        if let Some(prefix_id) = self.prefix_id {
            pairs.push(("prefix_id", prefix_id));
        }
        if let Some(instance) = self.instance {
            pairs.push(("instance", instance.to_string()));
        }
        pairs.push(("outcome", self.outcome.to_string()));
        pairs.push(("send", sent.as_str().to_string()));
        if let Some(code_bytes) = self.code_bytes {
            pairs.push(("code_bytes", code_bytes.to_string()));
        }
        pairs.extend([
            ("globals", self.globals.to_string()),
            ("imports", self.imports.to_string()),
            ("duration_ms", format!("{:.3}", self.duration_ms)),
            ("wall_ms", format!("{:.3}", self.wall_ms)),
            ("cpu_ms", format!("{:.3}", self.cpu_ms)),
            ("bridge_calls", self.bridge_calls.to_string()),
            ("stdout_lines", self.stdout_lines.to_string()),
            ("stderr_lines", self.stderr_lines.to_string()),
        ]);
        if let Some(memory_bytes) = self.memory_bytes {
            pairs.push(("memory_bytes", memory_bytes.to_string()));
        }
        if let Some(tainted) = self.tainted {
            pairs.push(("tainted", tainted.to_string()));
        }
        if let Some(grace) = self.grace {
            pairs.extend([
                ("grace", grace.status.to_string()),
                ("grace_ms", format!("{:.3}", grace.duration_ms)),
                ("grace_wall_ms", format!("{:.3}", grace.wall_ms)),
                ("grace_cpu_ms", format!("{:.3}", grace.cpu_ms)),
            ]);
        }
        emit(level, "run", &pairs);
    }
}

/// One line with `pairs` in their order, for lines whose fields vary.
pub(crate) fn emit(level: Level, message: &str, pairs: &[(&str, String)]) {
    log::logger().log(
        &Record::builder()
            .target("run")
            .level(level)
            .args(format_args!("{message}"))
            .key_values(&pairs)
            .build(),
    );
}

/// A logger for tests: every line from here on is kept, at `trace`.
#[cfg(test)]
pub(crate) mod capture {
    use std::sync::{Mutex, Once};
    use std::time::{Duration, Instant};

    static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

    struct Capture;

    impl log::Log for Capture {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.level() <= log::max_level()
        }

        fn log(&self, record: &log::Record<'_>) {
            let line = super::format_line(record);
            LINES.lock().unwrap_or_else(|p| p.into_inner()).push(line);
        }

        fn flush(&self) {}
    }

    static CAPTURE: Capture = Capture;

    pub(crate) fn start() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let _ = log::set_logger(&CAPTURE);
            log::set_max_level(log::LevelFilter::Trace);
        });
    }

    /// The kept lines starting with `prefix`, once there is one (10 s at most).
    pub(crate) fn lines_starting(prefix: &str) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let found: Vec<String> = LINES
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .filter(|l| l.starts_with(prefix))
                .cloned()
                .collect();
            if !found.is_empty() || Instant::now() > deadline {
                return found;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(level: Level, args: std::fmt::Arguments<'_>, kvs: &[(&str, &str)]) -> String {
        format_line(
            &Record::builder()
                .level(level)
                .args(args)
                .key_values(&kvs)
                .build(),
        )
    }

    #[test]
    fn a_plain_line_keeps_its_text() {
        assert_eq!(
            line(Level::Info, format_args!("sandbox off (not linux)"), &[]),
            "[iso4-v8] sandbox off (not linux)\n"
        );
    }

    #[test]
    fn pairs_follow_the_message_bare_when_plain() {
        assert_eq!(
            line(
                Level::Debug,
                format_args!("run"),
                &[("run_id", "7"), ("outcome", "ok")]
            ),
            "[iso4-v8] run run_id=7 outcome=ok\n"
        );
    }

    #[test]
    fn values_with_spaces_quotes_or_backslashes_are_quoted_and_escaped() {
        assert_eq!(
            line(
                Level::Info,
                format_args!("e"),
                &[
                    ("a", "two words"),
                    ("b", "say \"hi\""),
                    ("c", "C:\\x"),
                    ("d", "k=v"),
                    ("e", ""),
                ]
            ),
            "[iso4-v8] e a=\"two words\" b=\"say \\\"hi\\\"\" c=\"C:\\\\x\" d=\"k=v\" e=\"\"\n"
        );
    }

    #[test]
    fn control_characters_in_values_are_escaped() {
        assert_eq!(
            line(
                Level::Info,
                format_args!("e"),
                &[("v", "a\tb\rc\u{1b}d\u{7f}")]
            ),
            "[iso4-v8] e v=\"a\\tb\\rc\\u001bd\\u007f\"\n"
        );
    }

    #[test]
    fn unicode_line_separators_are_escaped() {
        assert_eq!(
            line(
                Level::Info,
                format_args!("m\u{2028}x"),
                &[("v", "a\u{2029}b")]
            ),
            "[iso4-v8] m\\u2028x v=\"a\\u2029b\"\n"
        );
    }

    #[test]
    fn a_newline_cannot_forge_a_line() {
        let forged = "p\n[iso4-v8] fatal cause=SIGSEGV";
        let out = line(
            Level::Info,
            format_args!("prefix stored {forged}"),
            &[("prefix_id", forged)],
        );
        assert_eq!(out.matches('\n').count(), 1, "{out}");
        assert!(out.ends_with('\n'));
        assert_eq!(
            out,
            "[iso4-v8] prefix stored p\\n[iso4-v8] fatal cause=SIGSEGV \
             prefix_id=\"p\\n[iso4-v8] fatal cause=SIGSEGV\"\n"
        );
    }

    #[test]
    fn a_long_value_is_cut_and_marked() {
        let long = "x".repeat(4 << 20);
        let out = line(
            Level::Info,
            format_args!("prefix disposed"),
            &[("prefix_id", &long), ("existed", "false")],
        );
        let want = format!(
            "[iso4-v8] prefix disposed prefix_id=\"{}…\" existed=false\n",
            "x".repeat(VALUE_BYTES)
        );
        assert_eq!(out, want);
    }

    #[test]
    fn an_accepted_prefix_id_is_kept_whole() {
        let id = "p".repeat(200);
        let out = line(Level::Info, format_args!("e"), &[("prefix_id", &id)]);
        assert_eq!(out, format!("[iso4-v8] e prefix_id={id}\n"));
        let exact = "q".repeat(VALUE_BYTES);
        let out = line(Level::Info, format_args!("e"), &[("v", &exact)]);
        assert_eq!(out, format!("[iso4-v8] e v={exact}\n"));
    }

    #[test]
    fn a_long_message_is_cut_and_marked() {
        let long = "m".repeat(1 << 20);
        let out = line(Level::Info, format_args!("{long}"), &[("k", "v")]);
        assert_eq!(
            out,
            format!("[iso4-v8] {}… k=v\n", "m".repeat(MESSAGE_BYTES))
        );
    }

    #[test]
    fn a_cut_falls_on_a_char_boundary() {
        // 3-byte chars: 256 is not a multiple of 3, so the cut steps back.
        let long = "€".repeat(200);
        let out = line(Level::Info, format_args!("e"), &[("v", &long)]);
        assert_eq!(out, format!("[iso4-v8] e v=\"{}…\"\n", "€".repeat(85)));
        let (text, cut) = capped(&"€".repeat(400), MESSAGE_BYTES);
        assert!(cut);
        assert_eq!(text, "€".repeat(341));
    }

    #[test]
    fn an_escaped_line_stays_bounded() {
        // Every raw byte a control char: the worst escape, `\u0001`, per byte.
        let long = "\u{1}".repeat(1 << 20);
        let out = line(
            Level::Info,
            format_args!("{long}"),
            &[("a", &long), ("b", &long)],
        );
        assert_eq!(out.matches('\n').count(), 1);
        assert!(
            out.len() < 6 * (MESSAGE_BYTES + 2 * VALUE_BYTES) + 64,
            "{}",
            out.len()
        );
        assert!(out.contains(&format!("a=\"{}…\"", "\\u0001".repeat(VALUE_BYTES))));
    }

    #[test]
    fn clip_keeps_enough_to_mark_the_cut() {
        assert_eq!(clip("short"), "short");
        let long = "€".repeat(1000);
        let clipped = clip(&long);
        assert!(clipped.len() > VALUE_BYTES && clipped.len() <= VALUE_BYTES + 4);
        let out = line(Level::Info, format_args!("e"), &[("v", clipped)]);
        assert!(out.ends_with("…\"\n"), "{out}");
    }

    #[test]
    fn iso4_log_names_the_level() {
        for (raw, want) in [
            ("error", LevelFilter::Error),
            ("warn", LevelFilter::Warn),
            ("info", LevelFilter::Info),
            ("debug", LevelFilter::Debug),
            ("trace", LevelFilter::Trace),
            ("DEBUG", LevelFilter::Debug),
        ] {
            assert_eq!(level_from_env(Some(raw), None), (want, None), "{raw}");
        }
    }

    #[test]
    fn info_is_the_default_and_v8_trace_means_trace() {
        assert_eq!(level_from_env(None, None), (LevelFilter::Info, None));
        assert_eq!(level_from_env(Some(""), None), (LevelFilter::Info, None));
        // An empty ISO4_LOG is unset, so the alias still applies.
        assert_eq!(
            level_from_env(Some(""), Some("1")),
            (LevelFilter::Trace, None)
        );
        assert_eq!(level_from_env(None, Some("1")), (LevelFilter::Trace, None));
        assert_eq!(
            level_from_env(None, Some("true")),
            (LevelFilter::Trace, None)
        );
        assert_eq!(level_from_env(None, Some("0")), (LevelFilter::Info, None));
        // ISO4_LOG wins over the alias.
        assert_eq!(
            level_from_env(Some("warn"), Some("1")),
            (LevelFilter::Warn, None)
        );
    }

    #[test]
    fn an_unknown_level_or_off_falls_back_with_a_complaint() {
        for raw in ["loud", "off"] {
            let (level, complaint) = level_from_env(Some(raw), None);
            assert_eq!(level, LevelFilter::Info, "{raw}");
            assert!(complaint.is_some_and(|c| c.contains("ISO4_LOG")), "{raw}");
        }
        let (level, _) = level_from_env(Some("loud"), Some("1"));
        assert_eq!(level, LevelFilter::Trace);
    }

    fn event(outcome: &'static str) -> RunLine {
        RunLine {
            run_id: 1,
            conn: 1,
            kind: "oneoff",
            prefix_id: None,
            instance: None,
            code_bytes: Some(1),
            globals: 0,
            imports: 0,
            outcome,
            duration_ms: 0.0,
            wall_ms: 0.0,
            cpu_ms: 0.0,
            bridge_calls: 0,
            stdout_lines: 0,
            stderr_lines: 0,
            memory_bytes: None,
            tainted: None,
            grace: None,
        }
    }

    #[test]
    fn a_run_line_is_debug_unless_the_runtime_failed_it() {
        assert_eq!(event("ok").level(Sent::Ok), Level::Debug);
        assert_eq!(event("ERR_TIMEOUT").level(Sent::Ok), Level::Debug);
        assert_eq!(event("ERR_INTERNAL").level(Sent::Ok), Level::Error);
        assert_eq!(event("ok").level(Sent::TooLarge), Level::Error);
        assert_eq!(event("ok").level(Sent::Failed), Level::Error);
    }
}
