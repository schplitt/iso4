---
"@iso4/sandbox": patch
---

feat(native): `StatsPush` says how long no run has been in flight (`idleMs`)

Background work after a result is not idle, and a refused run does not count. Only supervisor-role connections get the frame, so nothing changes for callers.
