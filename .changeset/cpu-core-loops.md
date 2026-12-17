---
"@iso4/sandbox": minor
---

feat(sandbox): one-off runs and warm prefix instances take turns on one thread per core

A new run, a prefix run that joins or reuses an instance too, is refused with `ERR_CAPACITY_CPU` once the oldest waiting turn has waited over 50 ms or 1,024 new runs wait for a core. Nothing ran on a refusal, so a retry later is safe. An abort of a run that waits for a core is answered with `ERR_ABORTED` at once.
