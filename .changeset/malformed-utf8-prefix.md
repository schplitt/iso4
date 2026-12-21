---
"@iso4/sandbox": patch
---

fix: replace each incomplete UTF-8 sequence with a single replacement character

This applies to `TextDecoder.decode()` and to UTF-8 response body decoding.
