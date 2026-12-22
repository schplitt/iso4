---
'@iso4/sandbox': patch
---

fix: `console.log` of an object holding a huge string no longer kills the runtime process. An object's JSON now stops after 64 KiB and is marked `… [truncated by iso4]`.
