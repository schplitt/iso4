---
"@iso4/sandbox": minor
---

feat(sandbox): the memory of the whole container counts, the host included

In a container with a memory limit, a run that needs a new isolate now also fails with `ERR_CAPACITY_MEMORY` if its `memoryMb` does not fit under 90 % of that limit, and so does `createSandbox()` while the container is above it. Before, only the sandbox process's own memory was looked at.
