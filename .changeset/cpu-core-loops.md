---
"@iso4/sandbox": minor
---

feat(sandbox): one-off runs take turns on one thread per core, and are refused with `ERR_CAPACITY_CPU` once 1,024 wait for a core

Nothing ran on a refusal, so a retry later is safe, as with `ERR_CAPACITY_MEMORY`.
