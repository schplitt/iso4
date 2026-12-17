---
"@iso4/sandbox": minor
---

feat(sandbox)!: the host no longer queues runs; `maxConcurrentRuns`, `maxQueuedRuns`, `ERR_QUEUE_FULL`, `queueWaitMs` and `stats().queueDepth`/`slotLimit` are removed

Every call goes straight to the runtime, which refuses a run it cannot take with `ERR_CAPACITY_CPU` or `ERR_CAPACITY_MEMORY`. Passing a removed option to `createSandbox()` throws.
