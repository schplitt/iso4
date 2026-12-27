---
"@iso4/sandbox": patch
---

fix(sandbox): the first crash of the sandbox process is followed by a new one at once

Only repeated crashes wait, from 250 ms up to 30 s; 10 minutes without a crash start that over. A run that has waited 10 s for such a restart fails with `ERR_CHILD_UNREACHABLE` and `started: false`.
