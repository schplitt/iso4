---
"@iso4/sandbox": minor
---

feat(sandbox)!: a sandbox goes on after its process crashed

Runs in the process still fail with `ERR_CHILD_CRASHED`, but a new process starts by itself, waiting runs and prepared code use it, and `sandbox.alive` stays `true` until `dispose()`. Code that watched `alive` to create a new sandbox can drop that; `createSandbox()`, `prepare()` and `readExports()` now throw with `ERR_CHILD_CRASHED` or `ERR_CHILD_UNREACHABLE` as `code`.
