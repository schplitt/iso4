---
"@iso4/sandbox": patch
---

perf: CPU-bound runs no longer crowd each other; at most one per core computes at once

Runs waiting on host calls, imports, timers or streams still overlap. Waiting for a free CPU before a run starts is in none of `durationMs`, `wallTimeMs` or `cpuTimeMs`.
