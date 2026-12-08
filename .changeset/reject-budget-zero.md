---
"@iso4/sandbox": minor
---

fix(sandbox)!: reject memoryBudgetMb 0 and require a readable RSS

Breaking:

- `memoryBudgetMb: 0`, negative values and values under one byte now throw a `TypeError`; to never evict, pass a large number.
- The runtime refuses `--warm-budget-bytes 0` at startup; without the flag it derives the budget with the same formula as `createSandbox` (80 % of the container limit minus the host reserve, at least 64 MB).
- Rust core: `EngineOptions::warm_budget_bytes` is now `Option<u64>`. `None` (the default) derives the budget instead of turning the watermarks off; `Some(0)` fails with the new `StartError::NoWarmBudget`.
- The engine refuses to start whenever it cannot read its own resident memory (on Linux, a mounted `/proc`), whatever the budget.
