---
"@iso4/sandbox": minor
---

fix(sandbox)!: reject cpuTimeMs 0 and wallTimeMs 0

Breaking: `limits.cpuTimeMs: 0` and `limits.wallTimeMs: 0` no longer turn the limit off and now throw a `TypeError`; leave the field out for the default, or pass a large number. The runtime also refuses a run that carries 0 for either.
