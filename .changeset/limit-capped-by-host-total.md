---
"@iso4/sandbox": patch
---

fix(core): cap the container limit at the machine's RAM

The runtime's admission line and the container limit it reports now use the smaller of the cgroup limit and the machine's RAM, the same base as the derived budget and `createSandbox`. This only changes anything when a cgroup limit is above the machine's RAM.
