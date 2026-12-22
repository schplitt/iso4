---
"@iso4/sandbox": patch
---

perf(sandbox): reuse compiled prefix code across cold starts

Once a prefix has a code cache, a fresh instance can start without recompiling the prefix module.
