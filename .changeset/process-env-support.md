---
"@iso4/sandbox": minor
---

feat: `process.env` through a new `env` option on `prepare()`, `call()` and `run()`

Sandbox code now has a small `process` global, also importable as `node:process`, and `process` is a reserved global name: a host that provides its own `process` global moves its entries to `env`. `process.exit()` ends the run with the new code `ERR_PROCESS_EXIT`, and preparing a held `id` with another `env` throws `ERR_PREFIX_ID_TAKEN`.
