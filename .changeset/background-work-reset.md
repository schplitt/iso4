---
"@iso4/sandbox": patch
---

fix(sandbox): a run that hits a limit no longer breaks the connection when another run on its instance has `waitUntil` work open

That work now ends as `truncated` and its result stays, as documented. Before, every run on the connection failed.
