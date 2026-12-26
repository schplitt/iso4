---
"@iso4/sandbox": minor
---

feat(sandbox): the sandbox process is ended before its container runs out of memory

At 95 % of a container's memory limit, everything in it counted, the host included, runs in the process fail with `ERR_CHILD_CRASHED` and a message that names the memory. A new process starts once there is room; until then calls fail with `ERR_CAPACITY_MEMORY`.
