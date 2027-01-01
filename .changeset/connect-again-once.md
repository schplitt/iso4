---
"@iso4/sandbox": patch
---

fix(sandbox): retry the handshake once if busy Node misses the two-second deadline

The retry happens before any guest code is sent, so a run still executes only once.
