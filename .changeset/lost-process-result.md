---
"@iso4/sandbox": minor
---

feat(sandbox)!: a lost sandbox process is a failed result

Breaking: when the sandbox process dies or its connection is lost, `run()` and `prefix.call()` no longer throw but return a failed result with `ERR_CHILD_CRASHED` or `ERR_CHILD_UNREACHABLE`; a message that cannot be read or matched ends its connection and gives the runs on it `ERR_PROTOCOL_DESYNC`.
