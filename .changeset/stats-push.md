---
"@iso4/sandbox": patch
---

feat(native): the runtime pushes a `StatsPush` to a supervisor-role connection every tick (`--tick-ms`, default 250)

It carries memory, isolate and run counts and the age of every running turn, plus a short status text for people. Node connections never get the frame, so nothing changes for callers.
