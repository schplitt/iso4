---
"@iso4/sandbox": patch
---

fix: a prefix call refused while both the cores and memory are full now fails with `ERR_CAPACITY_CPU`, as a one-off run already did
