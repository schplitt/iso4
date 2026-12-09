---
"@iso4/sandbox": patch
---

fix(core): seed V8's random numbers from getentropy

On Linux, V8 opened `/dev/urandom` for the seed of each isolate's random numbers. It now asks libc's `getentropy` and opens no file.
