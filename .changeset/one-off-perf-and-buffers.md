---
"@iso4/sandbox": minor
---

perf: faster one-off runs, and huge or resized ArrayBuffers can no longer crash the runtime or escape `memoryMb`

Buffer memory from `resize()` and streamed bodies now counts against `memoryMb`, and a buffer above the hard line is a `RangeError` instead of a crash. `heapUsedBytes` now includes ArrayBuffer memory.
