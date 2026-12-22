---
"@iso4/sandbox": minor
---

feat(sandbox): one-off runs and warm prefix instances take turns on one thread per core

A one-off or prefix run, including one that joins or reuses a warm instance, is refused with `ERR_CAPACITY_CPU` once the oldest waiting turn has waited over 20 ms or too many runs wait for their first turn on a core; nothing ran, so a retry later is safe. An aborted run that still waits for a core is answered with `ERR_ABORTED` without taking a turn.
