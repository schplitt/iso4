---
"@iso4/fetch": minor
---

fix(fetch)!: upgrade rou3 to 1.0, which matches a path segment with several params in linear time

Route patterns now follow URLPattern: `*` spans segments (write `/files/:name` to stay in one), `/a/**/b` must end in `/b`, a `-` ends a param name, and lookaround or anchored constraints such as `:id(^\d+$)` throw when the rules are created. See the rou3 0.10, 0.11 and 0.12 migration guides for the full list.
