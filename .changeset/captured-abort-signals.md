---
"@iso4/sandbox": patch
---

fix(sandbox): keep each call’s cancellation signals through background work

Changing signals in the options after queueing no longer redirects cancellation. If reading a captured reason throws, the aborted result carries the default `AbortError`.
