---
"@iso4/sandbox": patch
---

fix(sandbox): a limit hit while `waitUntil` work is open can no longer break the connection

Work still open then ends as `truncated`, for that run and, when its instance is reset, for the others on it; results already out stay. Before, the connection could close, and results still outstanding on it then failed.
