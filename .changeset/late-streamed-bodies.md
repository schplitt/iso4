---
"@iso4/sandbox": patch
---

fix(sandbox): a streamed body that a host function returns as its run ends no longer stays open

A streamed body that a host function returns after its connection was lost, or that has not sent its first bytes when its run ends, is now cancelled instead of keeping its source open. If Node cannot rebuild a call's value, the call's background work can still read its streams to the end, and `prefix.dispose({ mode: 'abort' })` stops that work too.
