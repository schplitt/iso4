---
"@iso4/sandbox": minor
---

feat(sandbox): a prefix run that would join a busy warm instance fails with `ERR_CAPACITY_MEMORY` while memory is at or above `memoryBudgetMb`

Reusing an idle warm instance is still never refused for memory.
