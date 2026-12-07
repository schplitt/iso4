---
"@iso4/sandbox": patch
---

perf: one-off runs at concurrency 1 no longer rebuild V8's read-only heap each time

The child now keeps one idle isolate alive for its whole life, at about 2 MB more idle memory per child.
