---
"@iso4/sandbox": patch
---

feat(native): the handshake checks the package version, and the runtime fences older supervisors

`Authenticate` and `Hello` now start with the npm package version instead of a protocol number. A runtime of another version is refused, and `createSandbox()` throws an `Error` with `code` `ERR_VERSION_MISMATCH` naming both versions. `@iso4/sandbox` pins its `@iso4/v8-*` packages to the exact same version. A supervisor-role connection may send an incarnation: the runtime refuses a lower one than it has accepted and closes older supervisor connections when a higher one arrives. Node sends none.
