---
"@iso4/sandbox": patch
---

fix(sandbox): the V8 child no longer inherits the host environment

Only `TZ`, `LANG`, `LC_*`, `ISO4_*` and `RUST_BACKTRACE` are passed on, so settings such as `MALLOC_*` or `GLIBC_TUNABLES` meant for Node no longer reach the child.
