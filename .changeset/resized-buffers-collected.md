---
"@iso4/sandbox": patch
---

fix(native): warm calls that drop resized buffers no longer pile up memory, also with `memoryMb: 0`

Before, short calls without a memory limit kept every dropped resized buffer, 16 MB per call for a 16 MB buffer.
