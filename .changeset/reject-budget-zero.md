---
"@iso4/sandbox": minor
---

fix(sandbox)!: reject memoryBudgetMb 0 and require a readable RSS at startup

`memoryBudgetMb: 0` and negative values now throw a `TypeError`; to never evict, pass a large number. The startup check that the runtime can read its own resident memory (on Linux, a mounted `/proc`) no longer has a way around it.
