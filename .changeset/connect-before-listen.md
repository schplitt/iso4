---
"@iso4/sandbox": patch
---

fix(sandbox): retry a refused connect at startup

`createSandbox` could fail with `ECONNREFUSED` when it connected just before the runtime started listening. It now retries until the runtime accepts, exits, or the 5 s startup wait runs out.
