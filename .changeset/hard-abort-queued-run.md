---
"@iso4/sandbox": patch
---

fix(native): answer an aborted run that waits for a CPU at once

A hard abort of a run still waiting for a free CPU no longer drops the connection and fails the other runs on it. Such a run now ends with `ERR_ABORTED` right away on a soft or hard abort.
