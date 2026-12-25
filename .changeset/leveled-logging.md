---
"@iso4/sandbox": minor
---

feat(native): `ISO4_LOG` sets how much the V8 child logs to stderr (`error`, `warn`, `info` by default, `debug`, `trace`).

Each run, connection and prefix change is now one `[iso4-v8]` line of `key=value` pairs; per-run lines show at `debug`, and `ISO4_V8_TRACE=1` still means `trace`.
