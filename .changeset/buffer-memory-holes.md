---
"@iso4/sandbox": patch
---

fix(sandbox): close memory holes around buffers

Below, "the hard line" is the memory line that fails a run: `memoryMb` on `sandbox.run()`, `memoryMb` plus its band on a prefix (or `{ hard }`).

- One buffer is capped at the hard line, at most 32 GiB − 1 (also the cap with `memoryMb: 0`). A length, `maxByteLength` or `transfer()` length above it is a catchable `RangeError`, thrown before any memory is reserved; the run goes on. Before, `new ArrayBuffer(40 * 1024 ** 3)` killed the runtime child and every run in it.
- A buffer request that fits the cap but not what is left of the hard line is refused before memory is handed out. V8 collects and retries first; if it still does not fit, the run fails with `ERR_MEMORY_LIMIT`, also when the code catches the `RangeError`.
- The runtime asks V8 for a collection after every 64 MB of new buffer bytes, so dropped buffers no longer pile up. Warm calls that drop a buffer bigger than the band no longer fail every few calls.
- `ArrayBuffer.prototype.resize` checks the hard line right after it grows a buffer: growing past it fails the run with `ERR_MEMORY_LIMIT`, which cannot be caught, before the code can write into the new memory. Memory is also checked about every 10 ms while a step runs.
- That check counts live memory in the middle of a step. Before, only the end of the step counted: a step could hold more than the hard line and pass if it dropped the memory before it ended. Now the run fails with `ERR_MEMORY_LIMIT` when a check lands while live memory is over the line. A short overshoot passes or fails depending on timing; one longer than about 10 ms fails. Dropped memory alone does not fail a run: the check collects first.
- Still possible: a new resizable buffer or a `transfer()` of one just under the cap is written before any check runs; at `memoryMb: 128` a run was stopped after about two hard lines of such buffers.
- The end-of-call collection for buffers uses V8's lighter memory-pressure call.
