---
"@iso4/sandbox": patch
---

feat(native): a supervisor-role connection can set a memory ceiling with a lease

Past either one a run that needs a new isolate fails with `ERR_CAPACITY_MEMORY`. Node never sends it, so nothing changes for callers.
