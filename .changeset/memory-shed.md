---
"@iso4/sandbox": patch
---

feat(sandbox): idle warm instances give their memory back when the container is nearly full

Above 90 % of a container's memory limit, everything in it counted, idle warm instances are dropped until it is below again. Runs are not touched; the next call of a dropped one starts a new instance.
