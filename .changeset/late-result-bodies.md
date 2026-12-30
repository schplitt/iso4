---
"@iso4/sandbox": patch
---

fix(sandbox): reading a streamed result body no longer waits forever when its connection ended early

If the connection ended before the caller had the result and before the first bytes of the body arrived, reading that body never ended; it now fails with the connection's error. If sending a run's request fails after its result has arrived, the result's `waitUntil` promise now settles too.
