---
"@iso4/sandbox": patch
---

fix: a loop of `setTimeout` and `clearTimeout` calls no longer grows the runtime's memory

Before, every cleared timer left a small record behind until the run ended, so memory grew with each call.
