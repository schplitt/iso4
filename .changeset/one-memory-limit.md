---
"@iso4/sandbox": minor
---

feat(sandbox)!: `memoryMb` is one limit, objects plus buffers together

Breaking: the memory limit now counts JavaScript objects and buffers (ArrayBuffer, typed arrays) together, the same number as `memoryBytes`. Before, an isolate could hold the limit in objects and the limit again in buffers. Code that held more than the limit in objects and buffers together, but less than the limit in each, now fails with `ERR_MEMORY_LIMIT` (over the hard line when a step ends) or has its warm instance retired (over the soft line at two finishes in a row). Within one step a run can still go past the limit; it is caught at the latest when the step ends. Fixed along the way: warm prefixes that drop a buffer on each call no longer fail every few calls.
