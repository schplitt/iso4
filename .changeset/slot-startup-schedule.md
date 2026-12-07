---
"@iso4/sandbox": patch
---

fix: a fresh runtime reaches its slot limit within a few runs instead of waiting for 32 completions

The slot limit is now recomputed after completions 1, 2, 4, 8 and 16, then every 32 as before.
