---
"@iso4/sandbox": patch
---

perf: large arguments, results and host call values hold up other runs less

They travel in pieces of at most 64 KiB, so other runs on the same connection can go on in between; the API, the size limits and the errors stay the same, and `prefix.dispose()` on the last handle of an id waits until calls on their way to the sandbox process are sent or, on another connection, have started, unless they end first; a `prepare()` may wait for room beside large values, and neither waits longer than 5 seconds for a sandbox process that takes no data: that connection is closed. The one exception: a `hardAbortSignal` that fires after `signal` and after the result now also stops `waitUntil` code that never pauses, and like every hard abort in the middle of code it resets the shared warm instance, so other calls on it fail with `ERR_INSTANCE_RESET`. A hard abort of a running call still resolves within about 100 ms (later while Node is busy), and no longer ends the other runs on its connection while data keeps arriving there, for up to 5 seconds.
