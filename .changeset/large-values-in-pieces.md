---
"@iso4/sandbox": patch
---

perf: large arguments, results and host call values no longer hold up other runs

They travel to and from the runtime in pieces of at most 64 KiB, so other runs on the same connection go on in between. Size limits and errors stay the same.
