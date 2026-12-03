---
"@iso4/sandbox": minor
---

feat: the V8 child sandboxes itself on Linux with Landlock and a seccomp syscall filter

The child now refuses to start on kernels without Landlock (Linux 5.13+) or seccomp unless `ISO4_NO_OS_SANDBOX=1` is set. That variable is an emergency switch that turns the whole OS sandbox off.
