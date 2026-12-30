# iso4-server

The `iso4-v8` binary: the engine served over a Unix socket to the Node host.
It speaks the frame protocol through `iso4-wire`.

## What it does

1. `main.rs` parses the flags (`--socket`, `--id`, `--warm-budget-bytes`,
   `--host-reserve-bytes`, `--idle-settle-secs`, `--cores`, `--max-waiting`,
   `--tick-ms`, `--node-pid`, `--key`, `--kind`), opens the crash file and the `--node-pid` record, reads
   through `Engine::preload`, locks the files, starts the `Engine`, binds,
   prints one capacity line, locks the syscalls and accepts connections.
2. `session.rs` runs each connection: the `Authenticate` handshake, then the
   demux loop. It is the only reader on the socket. It turns frames into
   engine requests and run messages, and the connection's `HostLink`
   implementation is the one serialized writer, so frames from concurrent
   runs never interleave.
3. `outbox.rs` is the connection's outbound frame queue and writer thread;
   `wire.rs` encodes what the engine sends back (results, stats, prefix
   lists), the bridge call header and the `BridgeResponse` parser. The
   envelope, the message types and the other payload parsers are in
   `iso4-wire`.
4. `process.rs` runs the `--node-pid` watch: it opens the record before the
   file lock and starts its thread after it.
5. `crash.rs` opens the crash file, sets core's fatal hook and installs the
   signal handlers.
6. `oom.rs` raises this process's `oom_score_adj` at startup (Linux only),
   so a container OOM kill takes the child before Node.
7. `hardening.rs` is the OS sandbox on Linux: Landlock file rules and the
   core limit before any thread, the seccomp allow list on all threads
   before the first accept (DESIGN.md 1.2). `ISO4_NO_OS_SANDBOX=1` turns it
   off.

The layout of every frame and payload is in `docs/protocol.md`. The
TypeScript side is `packages/iso4-sandbox/src/ipc.ts`; the two must stay
byte-for-byte compatible, and both carry the npm package version in the
handshake.

## What it does not do

It runs no JavaScript and enforces no limit. All of that is `iso4-core`,
reached through `Engine`, `HostLink`, `Outbound` and `Inbound`. A different
host, in any language, talks to this same binary by speaking the same wire;
a different transport would be a sibling crate linking `core`.

## Build and run

From the repo root, `pnpm build:native:dev` builds the debug binary and
copies it into the platform package the TypeScript tests spawn. Directly:

```sh
cargo build --manifest-path crates/Cargo.toml --package iso4-server
crates/target/debug/iso4-v8 --socket /path/in/a/private/dir.sock --id 1
```

Without `ISO4_VERSION` (the build script sets it) the binary carries
`0.0.0-dev`, and `@iso4/sandbox` refuses it on the handshake.

The host hands the binary a fresh socket path inside a directory only it
can read; access control is that directory, not a token.

## Flags

- `--socket <path>` (required): where to listen.
- `--id <u64>` (required): this child's id, reported on every `Hello`.
- `--warm-budget-bytes`, `--host-reserve-bytes`, `--idle-settle-secs`: the
  memory budget, the Node host's reserve, and the idle settle delay. A budget
  must be at least 1 (0 is fatal); absent, the engine derives one from the
  container limit (80% of limit minus reserve, at least 64 MB).
- `--cores <n>` (n >= 1): use n in place of the machine's core count for the
  V8 worker pool (n - 1 threads, at least 1, at most 16), the per-prefix
  instance ceiling, and the cold-start slot allowance. Absent: the machine's
  count.
- `--max-waiting <n>` (n >= 1): at most n fresh runs (one-offs, new instances,
  calls joining or reusing one) wait for their first turn on a core; the next
  is refused with `ERR_CAPACITY_CPU`. A one-off set aside until its `Started`
  is out takes its place back, so one more per core can wait. Absent: 1024.
- `--tick-ms <n>` (n >= 1): how often a supervisor peer gets a `StatsPush`.
  Absent: 250.
- `--node-pid <pid>`: check once a second whether that pid is gone (exited,
  a zombie, or reused by another process) and exit when it is. A pid whose
  details cannot be read counts as alive. On Linux the child opens
  `/proc/<pid>/stat` once at start and re-reads that open file; if the open
  fails and `kill(pid, 0)` says the pid is gone it exits at once, on any other
  failure (also a `/proc` that hides the pid) it logs one line and does not
  watch.
- `--key <s>` (1 to 200 bytes): every `Run` and `Precompile` must carry this
  key; absent, they must carry none. A mismatch fails that request with
  `ERR_INTERNAL` and the connection stays. The crash line prints it.
  Every `Hello` reports it.
- `--kind prefix|oneoff|quarantine`: reported on every `Hello`; absent
  reports none. It changes no behaviour yet.

A bad value for any flag, or a missing `--socket` or `--id`, logs one line
and exits 1.

## No pid file

The binary writes no pid file. The planned supervisor (not built yet) will
find a child's pid through its socket: the kernel's peer credentials for
the listener.

## The crash file

Before V8 starts, the binary opens a file named `crash` in the same
directory, emptied, for appending. When the process dies from a V8 out of
memory, a V8 fatal error, or SIGSEGV, SIGTRAP, SIGABRT, SIGBUS or SIGILL, it
writes one line to that file and the same line to stderr, then dies by the
signal it was going to die by. A call the seccomp filter refuses writes
`cause=seccomp` with the call's number and the architecture, then aborts.
With the sandbox on, a SIGSYS the filter did not send (from another process,
or the child's own `tgkill`) writes `cause=SIGSYS` and also aborts, so that death is SIGABRT:

```
[iso4-v8] fatal cause=oom-heap phase=oneoff run=1 msg="Reached heap limit"
[iso4-v8] fatal cause=SIGSEGV
[iso4-v8] fatal cause=SIGSEGV key="tenant-a"
[iso4-v8] fatal cause=seccomp syscall=41 arch=x86_64 key="tenant-a"
```

DESIGN.md 4.1 has the fields. One death writes one line. If the file cannot
be opened, the binary logs one line and goes on with stderr only. Nothing
removes the file on exit; an empty file means no recorded crash.

## Tests

`cargo test --manifest-path crates/Cargo.toml -p iso4-server` covers the
handshake, frame framing, payload parsers and encoders, and the demux
against a real engine over a socket pair. On Linux the `hardening` tests
re-run the test binary per mode and per trapped call, and the tests in `tests/` start the
real binary with its sandbox on. The end-to-end behavior is
covered by the TypeScript suites in `packages/iso4-sandbox/tests`, which
spawn this binary.
