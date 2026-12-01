---
"@iso4/sandbox": minor
---

perf: faster one-off runs, and guest ArrayBuffers now count against `memoryMb`

`memoryMb` is now one limit for the JS heap and all buffer memory together (including `resize()` growth and streamed bodies): a guest buffer above it is a `RangeError` or ends the run with `ERR_MEMORY_LIMIT`, but one huge `JSON.parse` far past the limit can now end the child process where 0.9 gave `ERR_MEMORY_LIMIT`. Breaking for hosts that read them: `heapUsedBytes` is now `memoryBytes` and `stats().idleHeapBytes` is now `idleMemoryBytes`, both the JS heap plus buffer memory.
