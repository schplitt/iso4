---
"@iso4/sandbox": minor
---

feat(sandbox): one-off runs and warm prefix instances take turns on one thread per core

A run that needs a new isolate is refused with `ERR_CAPACITY_CPU` once 1,024 wait for a core; a prefix run that joins or reuses an instance never is. Nothing ran on a refusal, so a retry later is safe. An abort of a run that waits for a core is answered with `ERR_ABORTED` at once.
