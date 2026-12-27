//! Keeps `visible-values.txt` equal to the limits in the code.

use super::{bridge, console, cores, exceptions, isolate, streams, timers};
use crate::{container, errors, webcodec};

#[test]
fn visible_values_match_the_code() {
    iso4_types::assert_visible_values(
        include_str!("../visible-values.txt"),
        &[
            (
                "buffer without a memory limit",
                isolate::UNCAPPED_MAX_BUFFER as u64,
                "bytes",
            ),
            (
                "console argument printed as JSON",
                console::JSON_ARG_BYTES as u64,
                "bytes",
            ),
            (
                "console argument printed as JSON, nesting",
                console::JSON_MAX_DEPTH as u64,
                "levels",
            ),
            (
                "entries of a Headers object",
                webcodec::MAX_HEADER_ENTRIES.into(),
                "entries",
            ),
            (
                "kept of a longer console text",
                exceptions::MAX_UNITS as u64,
                "UTF-16 units",
            ),
            (
                "kept of a longer message or stack of any error",
                errors::MAX_ERROR_TEXT_BYTES as u64,
                "bytes",
            ),
            (
                "kept of a longer message or stack of a thrown error",
                exceptions::ERROR_TEXT_BYTES as u64,
                "bytes",
            ),
            (
                "new runs waiting for a core",
                cores::MAX_WAITING as u64,
                "runs",
            ),
            (
                "parts of a call's export path",
                bridge::MAX_CALL_PATH_SEGMENTS as u64,
                "parts",
            ),
            (
                "prefix evaluation, CPU time",
                isolate::WARMUP_CPU_MS.into(),
                "ms",
            ),
            (
                "prefix evaluation, wall time",
                isolate::WARMUP_WALL_MS.into(),
                "ms",
            ),
            (
                "returned body stream without a reader",
                streams::OUT_STREAM_IDLE_MS,
                "ms",
            ),
            (
                "share of the container limit after hostReserveMb for new isolates",
                container::line_from(110, 10),
                "%",
            ),
            ("timer delay", timers::MAX_TIMER_DELAY_MS as u64, "ms"),
            (
                "timers pending per run",
                timers::MAX_PENDING_TIMERS as u64,
                "timers",
            ),
            (
                "wait for a core before new runs are refused",
                cores::FULL_AFTER.as_millis() as u64,
                "ms",
            ),
        ],
    );
}
