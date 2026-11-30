---
"@iso4/sandbox": minor
---

perf: faster one-off runs, and huge or resized ArrayBuffers can no longer crash the runtime or escape `memoryMb`

`memoryMb` is now one limit for the JS heap and all buffer memory together (including `resize()` growth and streamed bodies), and a buffer above the hard line is a `RangeError` instead of a crash. Breaking for hosts that read them: `heapUsedBytes` is now `memoryBytes` and `stats().idleHeapBytes` is now `idleMemoryBytes`, both the JS heap plus buffer memory.
