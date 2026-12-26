---
"@iso4/sandbox": minor
---

feat(sandbox): the sandbox process always ends with its host, also when the host is killed

A second small program, `iso4-supervisor` from the same `@iso4/v8-*` package, now starts and watches the process; the package is needed even with `binaryPath`. It also ends a process that is stuck, for example in one long search through a huge string, which no limit can interrupt.
