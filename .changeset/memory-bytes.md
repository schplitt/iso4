---
"@iso4/sandbox": minor
---

feat(sandbox): report `memoryBytes` (objects plus buffers) instead of `heapUsedBytes`

Breaking rename: `heapUsedBytes` on call and run results becomes `memoryBytes`, and `idleHeapBytes` in `sandbox.stats()` becomes `idleMemoryBytes`. The number now counts the JavaScript objects plus the buffers (ArrayBuffer, typed arrays, stream data) the isolate holds after the run, read without collecting garbage first. One-off `sandbox.run()` results report it too. It also feeds warm eviction scoring. Memory limits are unchanged.
