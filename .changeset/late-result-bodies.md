---
"@iso4/sandbox": patch
---

fix(sandbox): reading a streamed result body no longer waits forever when its connection ended early

If a successful result reaches the client before disconnect, its status stays unchanged when the caller attaches to its body after disconnect: a complete body remains readable, and an incomplete body delivers any buffered bytes before the read fails with the connection error. If sending a run's request fails after its result has arrived, the result's `waitUntil` promise now settles too.
