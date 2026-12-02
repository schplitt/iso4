---
"@iso4/sandbox": minor
---

feat: refuse runs with `ERR_CAPACITY_CPU` when too many wait for a CPU

Once 1,024 runs that need a new thread are waiting for a CPU, the runtime refuses the next one with `ERR_CAPACITY_CPU` instead of starting another thread. Nothing ran, so it is safe to retry later, as with `ERR_CAPACITY_MEMORY`.
