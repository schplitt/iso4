---
"@iso4/sandbox": minor
---

fix(sandbox)!: capacity lines measure the iso4 process only, so `hostReserveMb` is what your Node process uses

Breaking: `stats().usageBytes` is removed: use `rssBytes`, and read container memory on the host side. Set `hostReserveMb` to what your Node process uses; idle instances are kept longer, and an explicit `memoryBudgetMb` no longer includes Node.
