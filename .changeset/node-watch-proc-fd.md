---
"@iso4/sandbox": patch
---

fix(native): on Linux the runtime watches `--node-pid` through one open `/proc` record instead of `kill`

It opens `/proc/<pid>/stat` once at start and re-reads it each second, and exits at once if that pid is already gone. Node passes no `--node-pid`, so nothing changes for callers.
