---
"@iso4/sandbox": patch
---

fix: `setTimeout` calls with the same delay now always fire in the order they were made

Before, a wall-clock millisecond tick between two such calls could rarely let the second one fire first.
