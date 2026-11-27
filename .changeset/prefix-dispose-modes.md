---
"@iso4/sandbox": minor
---

feat(sandbox): `prefix.dispose({ mode: 'graceful' | 'abort' })` ends that handle's own calls

In both modes the handle's calls not sent to the runtime yet reject with `ERR_PREFIX_DISPOSED`: one queued for a slot or a connection at once, one still serializing its arguments once they have been read. `'graceful'` (the default, also for `await using`) lets the handle's running calls finish; `'abort'` hard-aborts them like a fired `hardAbortSignal`, so they resolve with `status: 'aborted'` and the `ERR_PREFIX_DISPOSED` error as `reason`, and it cuts the `waitUntil` work of calls that already returned. Other handles of the same id are untouched, `dispose()` does not wait for running calls, and a later `dispose({ mode: 'abort' })` on a gracefully disposed handle still aborts what runs. New type: `PrefixDisposeOptions`.
