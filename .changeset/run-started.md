---
"@iso4/sandbox": minor
---

feat(sandbox)!: failed and aborted results say whether sandbox code `started`

`started: false` promises that no sandbox code ran, so the run can be repeated. Breaking: when the sandbox process dies or its connection is lost, `run()` and `prefix.call()` no longer throw but return a failed result with `ERR_CHILD_CRASHED` or `ERR_CHILD_UNREACHABLE`; bytes the host cannot read give `ERR_PROTOCOL_DESYNC`.
