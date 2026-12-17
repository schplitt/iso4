---
"@iso4/sandbox": patch
---

perf(sandbox): a prefix run goes to the most recently used warm instance that is not running JS

Another instance of the prefix starts only when every instance runs JS and a core is free, up to one per core.
