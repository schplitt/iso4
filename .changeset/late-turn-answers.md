---
"@iso4/sandbox": patch
---

fix: calls on a busy machine no longer end too early with a wall timeout

Time a call waits for a processor no longer uses up `wallTimeMs`, nor `graceMs` for background work registered with `waitUntil`, when an answer or a timer follows right after that wait. A call aborted after such a wait now ends as aborted, unless its own time was already over the limit.
