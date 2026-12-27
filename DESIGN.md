# iso4 — Design

A small, sharp V8-isolate sandbox for running untrusted JavaScript with
controllable memory and execution-time limits, host-curated network access,
and a clean module-resolution API. Successor to the secure-exec idea, but with
none of the Node-compatibility surface area.

---

## 1. Goals

The execution model is always the same:

```
precompile prefix once  →  call a function with some input  →  get a value back
```

The prefix is stored once at `prepare()` (source + declared shape, nothing
evaluated); a cold start evaluates it into a fresh isolate, and every run
calls one of its exports, returning the result. A prefix is full code: the
functions it exports and the input they get differ between deployments; the
machinery is identical.

Two independent axes control the trade-off:

### 1.1 Code variability

**Dynamic code** — the code changes per deployment or per agent turn. The
caller (an AI agent, an MCP client, a script host) provides a module that
exports what the host will call; the host prepares it and calls it:

```js
// What the caller provides, prepared as the prefix:
export default async (query) => {
  const data = await fetchTool('search', query)
  return data.results
}
```

`prefix.call({ export: 'default', args: [query] })` handles this. The
first call cold-starts an instance (isolate boot plus prefix evaluation);
later calls reuse it while it is warm. Code that runs once and is thrown
away goes through `sandbox.run({ code })`, which always gets a fresh
isolate. Multiple callers running simultaneously each get their own pool
slot and run in parallel.

**Static code** — the function is compiled into the prefix and does not
change between calls. Only the input data varies. The prefix exports the
function by name; the host calls it with each new input:

```js
// Prefix code (stored once at prepare(), evaluated on each cold start)
export async function transform(row) {
  return { revenue: row.price * row.qty }
}
```

Both shapes are the same `prefix.call()` to the runtime. A persistent-session
API (`session.call('transform', row)`) with a host-visible isolate lifetime
is **not** part of `@iso4/sandbox` (see §9.1).

Both shapes use the same `PrecompiledPrefix`. The prefix author declares
tools, globals, and libraries once. Dynamic vs static is a decision at
call time, not at precompile time.

### 1.2 Isolation level

`@iso4/sandbox` runs the V8 isolate in a **separate Rust process**
communicating over UDS. A crash or OOM in the isolate kills the
subprocess, not the host process; the runs inside it fail with
`ERR_CHILD_CRASHED` (§5.2). Adds ~30–100 µs per bridge call. Right for any deployment
where the code is not fully trusted or where crash isolation matters.

The child does not inherit the host environment: only `TZ`, `LANG`,
`RUST_BACKTRACE`, `LC_*` and `ISO4_*` are passed on.

**OS sandbox (Linux).** After a V8 escape the attacker runs native code in
the child, so on Linux the child locks itself down at startup
(`crates/server/src/hardening.rs`):

- **Landlock** (ABI 1 rights, Linux 5.13+), after the crash file is open
  and before any thread starts: no access to file contents except creating
  the socket in its own directory and reading
  `/sys/devices/system/cpu/online`, `/proc/sys/vm/overcommit_memory`,
  `/etc/localtime` and `/usr/share/zoneinfo` (a path missing on the system
  is skipped). The existence, type and size of any path and the process's
  own link targets stay visible: Landlock at this level does not cover
  `stat`, `readlink` or path-only opens. `Engine::preload` reads the
  container limit, opens the process RSS meter's `/proc/self/statm` fd and
  reads the core count before the lock, and starts no thread; if `statm`
  does not read, it refuses and the child exits (§13.2.1). The `--node-pid`
  record is opened before the lock too, and the activity table (§17) is mapped
  and its descriptor closed. `Preloaded::start` then starts V8 and its threads, which
  inherit the rules.
- **seccomp allow list** on all threads, installed just before the accept
  loop: the calls a recording of the test suite shows, with argument checks
  on `mmap` (anonymous only), `mprotect`, `pkey_mprotect` (x86_64 only),
  `madvise`, `clone` (glibc's thread
  flags only), `tgkill` (this process only), `fcntl`, `rt_sigaction` (never `SIGSYS`),
  `openat` (read-only), `prctl` and `setsockopt`. `clone3` returns `ENOSYS`,
  so glibc falls back to `clone`, and a `madvise` advice off the list
  returns `EINVAL`; nothing in the child issues one today. Any other call
  ends the child with one fatal line (§4.1's format),
  `[iso4-v8] fatal cause=seccomp syscall=<n> arch=<arch> key="<key>"`,
  and SIGABRT, which the host sees as an ordinary child crash. That holds
  for code that leaves the handlers alone: code that blocked SIGSYS before
  a denied call dies by SIGSYS with no line, and code with its own SIGABRT
  handler that jumps out survives the trap, though the denied call never
  ran and the filter stays on. The CI job
  `Child syscalls` runs the hardening and server tests on arm64 (Build &
  Test runs them on x64), and the suite with the release-build child under
  strace on x64 and arm64, and fails on a
  failing test, a blocked call, a refused file open (except glibc's
  `/proc/self/maps` lookup), an open of `/dev/urandom`, or a thread started
  before `landlock_restrict_self`. The
  list must also cover calls a recording cannot see: vDSO fallbacks, V8
  paths that depend on the CPU, and newer glibc versions.
- **No new privileges**, and `RLIMIT_CORE` 1: the kernel skips a piped core
  dump only at exactly 1, and 1 byte is below any file dump. A hard limit of
  0 is left as it is (it cannot be raised): it still stops file dumps, but a
  piped dump handler (`core_pattern` starting with `|`, such as
  systemd-coredump or apport) still runs, since the kernel skips the pipe
  only at exactly 1. A `core_pattern` that sends dumps to a socket (`@`,
  Linux 6.16+) ignores the limit.
- V8 seeds its random numbers from `getrandom` (`getentropy`, on Linux and
  macOS), since `/dev/urandom` is not readable.

What this keeps apart when several children run side by side (§17): native
code in one child cannot list another child's directory or read a file in it,
cannot connect to its socket and so cannot send to it, and cannot signal
another process. It cannot read, change, replace or remove its own `key`,
`process` and `lock` files. It can close the descriptor that holds its lock,
which frees the lock: of the ways to free it, only a call of `flock` makes the
system call filter end the child. So a free lock alone does not show that the
child is gone, and its socket and its `process` file are asked too (§17). It can
still see whether a path it guesses exists, and the size of the file there,
which is why all files of one kind have the same size. The hardening test shows
this.
It holds only on Linux with the sandbox on; elsewhere nothing separates two
children but their being two processes.

Landlock and seccomp are both required: on a kernel without either, the
child prints one `[iso4-v8] fatal: …` line naming the part and exits 1,
with nothing in the crash file. `ISO4_NO_OS_SANDBOX=1` (exactly `1`) skips
the sandbox steps above; it is an emergency switch, not an option. It counts as
it is at `createSandbox()`, for all processes of the app (§17). The
random seed is not part of the sandbox and always applies. One startup
line, after the capacity line, says which:
`[iso4-v8] sandbox landlock=abi<N> seccomp=on` (the kernel's Landlock ABI),
`[iso4-v8] sandbox off (ISO4_NO_OS_SANDBOX)`, or
`[iso4-v8] sandbox off (not linux)`. The host is not told which parts are
on.

There is no in-process embedding (V8 inside the host process via NAPI);
see §9.1.

**Timing posture.** One runtime process deliberately hosts isolates from
many mutually-distrusting tenants, and same-process isolate separation is
sufficient for that only when combined with timing mitigations —
Spectre-class attacks read memory across a boundary by measuring
nanosecond cache-timing differences, and a precise clock is the
measurement tool. So the sandbox clock is **frozen during execution and
advances only at observable I/O** (run entry and received socket frames,
clamped monotone to whole ms; a native timer firing advances it to the
timer's *scheduled* time only, §7 item 8) — the same model workerd
documents, applied
to every guest-visible clock; §7.11 lists the exact surfaces and the
`SharedArrayBuffer`/`Atomics.wait` consequences. Process isolation
remains the escape hatch for a prefix that must not share a process with
others: call it from another app. A second `createSandbox()` in the same app
shares the process (§17).

There is no `SandboxOptions.backend` flag (§9.1).

### 1.3 In-scope goals

1. **Pure JavaScript execution** in V8 isolates, one isolate per run/session.
2. **Memory limit** enforced at the V8 heap and external `ArrayBuffer` level.
3. **CPU time limit** that excludes time spent waiting on host async work
   (so `await fetch(...)` doesn't burn the budget).
4. **Hard wall-clock cap** as a backstop.
5. **Host-supplied `fetch`** with a per-call permission predicate. The library
   consumer decides which requests are allowed. Hardened defaults ship as
   a separate package (`@iso4/fetch`) so the core stays minimal.
6. **Host-supplied module resolver** with two flavors:
   - **Source modules**: the host provides JS source for a specifier; V8
     compiles it for each fresh context that imports it and runs it in-isolate.
   - **Host-implemented modules**: the host provides an object of functions;
     calls from the sandbox cross a bridge to the host and return data.
7. **Result extraction via ESM `export`**. User code is always wrapped so
   its return value becomes `export default`. Results cross the boundary
   as a V8 serialization blob, which restricts results to data
   (no functions, no methods — see §5.1).
8. **Captured stdout/stderr** via a runtime-owned `console`.
9. **Stored prefix code**: `prepare()` stores the prefix once, without
   evaluating it (§16.4); a cold start evaluates it (sub-ms for typical
   prefixes; grows with prefix size) and a warm instance reuses that
   evaluation (§13.2.1). Per-prefix runtime snapshots were removed — see
   §11.6; isolates boot from one build-time snapshot instead (§11.7).
10. **Composable monorepo structure**: the runtime is one package (`iso4`);
    fetch hardening (`@iso4/fetch`), stdlib stubs (`@iso4/fs`,
    `@iso4/crypto`, …), and future extensions are siblings. Each one is a
    small factory that produces a `HostImport` or `FetchHandler` ready to
    plug into the core.

Explicitly **out of scope**:

- Any Node.js standard library emulation (`fs`, `http`, `process`, `Buffer`,
  `child_process`, `crypto.createHash`, etc.). If the host wants those, the
  host implements them via `imports`.
- Callbacks crossing the sandbox boundary in either direction. No
  `setTimeout(fn)` shipped by the host, no event listeners on host objects.
  Function values cannot cross — only data. (Tier 2 may add a callback-handle
  table; not needed for v1.)
- ~~Streaming `Response` / `ReadableStream`~~ — shipped: inbound bodies over
  the 64 KiB probe stream in (#96), and a session call's result body streams
  out (#128); see §7 item 3 and `docs/protocol.md` §5.5.
- Sharing live state between runs. Warmth is a cache (§13.2.1): a
  `prefix.call()` may land on a fresh isolate the prefix is re-evaluated
  into — the _prefix's declared shape_ is shared, not live mutable state.
- TypeScript / JSX compilation. Host's responsibility to ship pre-compiled JS.
- POSIX surface (sockets, FDs, pipes, PTY, process tables). None of it.

The intentional consequence: a sandbox where every interaction with the
outside world is explicit, named, and host-mediated. Nothing leaks unless the
host hands it over by name.

---

## 2. Architecture (the "what runs where")

```
                                                                
  Host process (Node/Bun/Deno/whatever)                          
  ┌─────────────────────────────────────────────────────────┐    
  │                                                         │    
  │   Application code                                      │    
  │      │                                                  │    
  │      ▼                                                  │    
  │   @iso4/sandbox (this package, TypeScript)              │    
  │      ├─ has iso4-supervisor keep one V8 process (§17)    │   
  │      ├─ multiplexes runs onto isolates via UDS           │   
  │      ├─ owns the imports/globals registry per-run        │   
  │      └─ enforces export size + serialization rules       │   
  │                                                         │    
  └────────────────────────────┬────────────────────────────┘    
                               │  Unix domain socket               
                               │  length-prefixed binary frames    
                               ▼                                   
  ┌─────────────────────────────────────────────────────────┐    
  │ iso4-v8 (Rust binary, ships per-platform via npm)       │    
  │                                                         │    
  │  iso4-server (socket frontend)                          │    
  │   main.rs  ─ UDS accept loop, arg parsing               │    
  │      │                                                  │    
  │      └─ one demux thread per connection (only reader;   │    
  │            handshake, decodes and routes frames per     │    
  │            run; its HostLink impl is the serialized     │    
  │            writer)                                      │    
  │                    │  Engine / HostLink / Outbound /    │    
  │                    ▼  Inbound (plain Rust, no frames)   │    
  │  iso4-core (the engine; iso4-types for shared types)    │    
  │      ├─ prefix store + warm-instance registry           │    
  │      ├─ the turn loop: one-offs and warm instances take │    
  │      │     turns on `cores` loop threads                │    
  │      │     v8::Isolate (heap_limits + custom allocator) │    
  │      │     v8::Context with curated globals             │    
  │      │     deadlines on the shared watchdog thread      │    
  │      │     per-run CPU budgets (enter/leave per turn)   │    
  │      ├─ one parked keeper thread with an idle isolate   │    
  │      └─ build-time snapshot for sub-ms isolate boot     │    
  └─────────────────────────────────────────────────────────┘    
```

The host TS package does _not_ call into V8 directly. It only sends frames.
The Rust binary owns all V8 state.

### 2.1 Why out-of-process

`v8::V8::initialize_platform()` is process-global. Node already initialized
its own V8 platform with its own version, so we cannot link `rusty_v8` into
the host process. Out-of-process is the only architecture that:

- Lets us pick our own V8 version independent of the host.
- Gives crash isolation: a V8 bug, OOM, or stack overflow takes down the
  Rust process, not the host. On Linux the child also raises its own
  `oom_score_adj` at startup, so a *container-level* OOM kill
  deterministically takes the runtime child (failed runs, respawnable
  sandbox) and never the Node host.
- Works under any host runtime (Node, Bun, Deno, browsers via WS bridge).

The IPC overhead is ~30–100 μs per bridge call. That's invisible compared to
a `fetch` (which is the only async thing users will call frequently). For
pure compute that never crosses the boundary, IPC cost is zero.

### 2.2 Why TypeScript host, not Rust-via-NAPI

Considered. Rejected. The cost between host and isolate is dominated by the
IPC syscall + V8 serialization, not the host language. Rewriting the host in
Rust via NAPI adds a NAPI boundary cost on top of the unchanged IPC cost,
makes per-platform builds harder, and doesn't enable shared memory (separate
address spaces). If profiling later proves the host is a bottleneck, the
public API is engine-agnostic enough to swap implementations behind it.

---

## 3. The execution model

Every call to `runtime.run(opts)`:

1. Host opens a fresh isolate session in the Rust process.
2. Rust queues the run on the core loops (§6.4). The first free loop
   thread creates a `v8::Isolate` with the configured heap limit and custom
   array-buffer allocator; any loop thread may take a later turn.
3. Rust creates a fresh `v8::Context`. Installs only deliberate runtime-owned
   globals, including the `console` shim (`log`/`debug`/`info` → stdout,
   `warn`/`error` → stderr), which is a native V8 callback writing into
   per-run buffers — never an inline JS prelude. Host-configured
   globals/functions are installed through the bridge surface declared by the
   host.
4. Rust compiles `opts.code` as a `v8::Module` (always ESM) using a module
   resolver that:
   - Looks up each `import` specifier in the host's `imports` map.
   - For source modules: compiles a `v8::Module` and reuses it for repeated
     imports within that module graph.
   - For host-implemented modules: builds a synthetic module whose
     exports are stubs that bridge to the host.
5. Rust evaluates the module. Top-level `await` works. (In a prefix it works
   as long as the evaluation promise settles without host I/O; see §11.3.)
6. Once evaluation settles, Rust copies the module namespace into a plain
   object and serializes it **once** as a V8 blob — `default` and every named
   export in one payload. Functions, promises, symbols, `WeakMap`s, and
   proxies throw `ExportNotSerializable`; everything V8's format carries
   (`Date`, `Map`, `Set`, `RegExp`, `Error`, typed arrays, cycles) crosses as
   a real instance (see §5.1).
7. Rust sends back: serialized exports, captured stdout/stderr, error if
   any, duration.

### 3.1 What runs where

| Concern                             | Where It Lives                                        |
| ----------------------------------- | ----------------------------------------------------- |
| User JS code                        | V8 isolate in Rust process                            |
| Source modules (Flavor B)           | Compiled into V8, runs in-isolate                     |
| Host-implemented modules (Flavor A) | Stubs in V8 call across bridge → host                 |
| `fetch`                             | Stub in V8, host implements with permission check     |
| `console.*`                         | Captured in Rust, returned with the run's `Result`    |
| Result serialization                | V8 serialization blob (Rust side), data only          |

---

## 4. The three knobs

### 4.1 Limits

```ts
{
  memoryMb: 64,                   // objects plus buffers: V8 heap + ArrayBuffers, one limit
  cpuTimeMs: 100,                 // CPU actually burned (no awaits, no contention)
  wallTimeMs: 30_000,             // Caps own logic time: execution + async waits (to arrival)
  maxExportBytes: 16 * 1024 * 1024,
  maxStdoutBytes: 1 * 1024 * 1024,
  maxStderrBytes: 1 * 1024 * 1024,
  maxBridgeCallBytes: 16 * 1024 * 1024,     // sandbox → host args per call
  maxExportBytes: 16 * 1024 * 1024,         // serialised exports total
  maxStdoutBytes: 1 * 1024 * 1024,          // console.log lines; over-limit lines silently dropped
  maxStderrBytes: 1 * 1024 * 1024,          // console.warn/error lines; same truncation rule
  maxBridgeCalls: 10,                       // 0 = unlimited; default 10 protects against runaway loops
  graceMs: 30_000,                          // waitUntil background-work budget after the result ships; 0 disables
}
```

Every field is an integer from 0 to 2³²−1, because the wire carries each as a
`u32`. `0` disables a limit, `graceMs: 0` turns off the grace phase, and
`memoryMb: 0` is uncapped. `cpuTimeMs` and `wallTimeMs` cannot be disabled:
each is an integer from 1 to 2³²−1, and every side refuses `0` (the client
with a `TypeError`, the server decoder as a malformed payload, core with
`ERR_INTERNAL`). The client
checks every field at `sandbox.run()`, `readExports()`, `prepare()`,
and `prefix.call()` and throws a `TypeError` for a negative,
fractional, non-finite, non-number or out-of-range value. That is a setup
error (§5.2), so nothing is sent.

`prepare({ limits })` is the default for every run on that prefix. The
client merges a run's `limits` over it field by field before building the
`PrefixRun` frame, so a run can tighten or loosen one knob without restating
the rest; a field set in neither place stays absent on the wire and the
runtime fills its own default. The merge is host-side only. `memoryMb` is
outside it: the heap cap is fixed per prefix (`prepare({ memoryMb })`), see
below.

**Memory** is two lines for a REUSED instance, one for a one-off (#169).
Both lines measure one number, objects plus buffers together
(`used_heap_size + external_memory`, the `memoryBytes` figure): the soft
line retires, the hard line fails.

On a prefix, `memoryMb` is the **soft** line and the terminating cap sits a
headroom band above it — `round(sqrt(8 × memoryMb))` MB, so 128 terminates at
160. Write `memoryMb: { soft, hard }` for exact numbers, or `{ hard }` alone
for a single terminating cap. On a one-off `run()`, `memoryMb` has no band: a
fresh isolate is never reused, so there is nothing to retire. The run fails
with `ERR_MEMORY_LIMIT` at that number; an allocation in flight may finish
past it first. The band buys reuse the room to be retired instead of killed;
it is an optimization for warmth, not a general loosening of the limit.

The **hard** line is enforced by:

- `v8::CreateParams::heap_limits(0, hard * MB)` for the V8 heap.
- A custom `v8::Allocator` tracking external `ArrayBuffer` bytes against the
  same budget. Without this, `new ArrayBuffer(2**30)` bypasses heap_limits.
- `add_near_heap_limit_callback`, which in most cases ends the executing run
  with `ERR_MEMORY_LIMIT` at the old generation's own limit, a little under
  the hard line. Some allocations still abort the child (below).
- An end-of-turn memory check, objects plus buffers, for what the callback
  and the allocator cannot see (below). The first two guards act separately
  and V8 lets an allocation in flight finish, so within one turn an isolate
  can go past the line; it is caught at the latest when the turn ends.
- The same check about every 10 ms while a turn runs: the watchdog thread
  asks for it through an interrupt, and it runs on the loop thread running
  the turn (V8's statistics can only be read there). It is for buffer
  memory the allocator does not see (below). It sees all memory, though: live memory
  over the hard line in the middle of a step ends the run when a check
  lands, even if the step drops it before it ends. Before, only the end of
  the step counted. So a short overshoot passes or fails depending on
  timing; one that lasts longer than about 10 ms fails. Garbage alone never
  fails: the check collects before it decides.

Crossing it terminates, taints and fails co-residents with
`ERR_INSTANCE_RESET`, so only a runaway allocation gets there. The **soft**
line is checked in the registry when a run completes — the memory figure is
already read there — and fails nothing: an instance above it at two
consecutive completions is marked dead (no new joins, dropped when its
in-flight runs finish), and a completion below the line clears the count.
That is the difference between a prefix that accumulates memory across reuse
being *replaced* and it eventually killing a run. workerd's two-line model
(`IsolateLimitEnforcer::exitJs` condemns, `hasExcessivelyExceededHeapLimit`
kills). Every isolate gets one `MemoryPressureLevel::Moderate` notification at
creation, as workerd sends. With incremental marking off
(`--noincremental-marking`, as in workerd) it starts no collection, and the
level does not persist. So the soft line reads
memory as V8 last left it (raw `used_heap_size + external_memory`), which can
include garbage.
The soft line itself never collects: V8 schedules its own
collections (`v8-isolate.h` says of its explicit GC request that it is "not
to enforce a garbage collection schedule" and "has strong negative impact on
the garbage collection performance"), and Cloudflare's model is to evict
isolates that go over the limit, not to collect them back under it. One
case reads a collected heap: a finish over the hard line, where the hard
check below has already collected once. The exception is buffers: V8
collects object garbage on its own but does not reliably collect dropped
buffer memory (measured: 160 MB of dropped buffers stayed counted). So when buffers are what put a warm call over
the soft line (its objects alone are under it), the runtime collects once at
the end of the call and counts again, with V8's lighter
`MemoryPressureNotification(kCritical)` (one full collection, sometimes two;
about half the time of the low-memory collection, measured). Measured before this: `memoryMb: 32`
with a 10 MB buffer dropped per call failed every fifth call (every 17th at
128).

Buffers need their own handling. V8 has no rule that reliably collects for
buffer growth. Code that only grows or drops buffers and makes no objects is
not reliably collected by V8, so the runtime asks for the collection itself:

- One buffer is capped at the hard line, at most 32 GiB - 1 (also the cap
  with `memoryMb: 0`): a small C++ allocator (`budget_allocator.cc`) gives V8
  that as `MaxAllocationSize()`. A length, a `maxByteLength` or a
  `transfer()` length above it is a catchable `RangeError` before anything
  is reserved, and the run goes on.
- A value from the host (call arguments, a bridge result or error fields, a
  data global, a host module's data) is read with the cap lifted. The cap
  is lifted only while the bytes are read; no guest code runs then.
  Building `Request`/`Response` objects from it runs with the normal cap.
- A non-resizable buffer in it that does not fit the line is refused by the
  allocator, and the run ends with `ERR_MEMORY_LIMIT`.
- A resizable buffer from the host never reaches the allocator. It keeps
  its own `maxByteLength`, even above the cap. A guest `resize()` past the
  line still ends the run.
- With `memoryMb: 0` nothing is lifted.
- The allocator refuses a request that cannot fit: when the buffer bytes
  already counted, plus the object bytes at the last full collection, plus
  the request are over the hard line, it returns null before any memory is
  handed out. A callback after every full collection records the object
  bytes; the allocator itself only reads them. So the object bytes it counts
  are the ones seen at the last full collection (0 on a fresh instance until
  the first one), and a request can pass that the 10 ms check then catches.
  On a refusal V8 runs up to two full collections, retrying after each (it
  skips them once a recent full collection freed too little), then its
  last-resort collection (two to seven full collections), then one last
  retry (`HeapAllocator::RetryCustomAllocate`). The last-resort collection
  always calls the near-heap callback first; that records the memory reason
  and terminates, so the run ends with `ERR_MEMORY_LIMIT`. Catching the
  `RangeError` does not save the run.
- The runtime sets `--no-concurrent-array-buffer-sweeping`, so V8 frees dead
  buffers inside the collection instead of on a background thread. Without
  it, a retry often ran before the frees landed, and runs inside their limit
  that only dropped buffers failed: on Linux under load, 25 to 28 of 40
  fresh instances. Measured cost: none on calls without buffers, about 4 % on calls that drop big
  buffers, and a lower peak with many small ones (180 to 48 MB in one test).
- The allocator asks for a collection when the buffer bytes are more than
  a step above their count at the last full collection (workerd's rule, as
  on 0.x). The step is the smaller of 64 MB and half the hard line, at least
  4 MB; 64 MB with `memoryMb: 0`. Freed buffers lower the base. Into V8 the
  allocator only calls the thread-safe `request_interrupt`; the collection
  runs on the loop thread holding the isolate, at the next interrupt check. The memory
  check applies the same rule to V8's external memory total (`external_memory`
  in its heap statistics: buffer bytes, `resize()` included, plus external
  strings), with or without a limit, as on 0.x: every 10 ms, at turn ends,
  after result serialization, after prefix evaluation and after a `resize()`
  that grew a buffer. The price: a buffer grown past a step and then
  dropped can stay held, up to one step, until more growth. Measured on
  Linux with `memoryMb: 0`: a warm call that makes 150 buffers of 8 MB and keeps only the last 4, called
  for 15 s, peaked at 135 to 152 MB of child memory instead of 455 to 461
  (with a collection after every 64 MB of new buffer bytes, the rule before).
- A resizable `ArrayBuffer` lives in pages it reserves up front, outside the
  allocator: its initial length, `resize()` and a `transfer()` from it
  bypass the counting (only the size cap above applies). A `transfer()` from
  a non-resizable buffer and `transferToFixedLength()` are counted.
  `ArrayBuffer.prototype.resize` is replaced at boot (in the snapshot) by a
  native function that calls the original and then, if the buffer grew,
  runs the memory check: over the line, the run ends
  inside `resize` with `ERR_MEMORY_LIMIT`, which the guest cannot catch,
  before it can write into the new pages. The replacement has the original's
  name, length, `[native code]` text and property attributes, and throws the
  original's errors, with two differences in the `TypeError` text for a bad
  receiver: a primitive arrives boxed (`[object Number]` where the original
  prints `42`), and `undefined` or `null` arrives as the global object
  (`#<Object>` instead of `undefined` or `null`). If the wrapper cannot find
  the original or the memory check, it throws `[iso4] ArrayBuffer resize is
  unavailable` and resizes nothing.
- What is still possible, measured: a new resizable buffer just under the
  cap, filled with one `fill()`, or a `transfer()` of a resizable buffer to
  just under the cap
  (which zero-fills inside the builtin), is written before any check runs.
  At `memoryMb: 128`, straight-line code creating and filling K such
  buffers (K = 2, 8, 32) was stopped by the 10 ms check after 2 buffers
  (`transfer`: after 1), peak RSS about 270 MB, on macOS and on Linux; the
  process survived a 2 GB container every time. With the 10 ms check off,
  8 buffers were all written (about 1 GB). So the overshoot is about two
  hard lines, bounded by the 10 ms check.
- V8 aborts the process on any single external-memory change of 32 GiB or
  more (`CHECK` in `AdjustAmountOfExternalAllocatedMemory`). The size cap
  keeps guest buffers under it. Accepted gap: a resizable buffer from the
  host with a `maxByteLength` of 32 GiB or more, grown by 32 GiB or more in
  one step, aborts the child and every run in it.

This is a fix from outside V8. The better fix is to build V8 ourselves with
Cloudflare's external-memory patch (workerd,
`patches/v8/2026-04-15-Track-external-memory-separately-from-the-global-allocation-limit.patch`)
and handle buffers inside V8. That is later work.

V8 keeps two parts of its heap: a young generation for new objects and an old
generation for objects that survived a collection. The hard line is split
between them, so the old generation's own limit is a little under the hard
line (about 0.8 to 0.9 of it, depending on the cap).

V8 calls the near-heap callback when the old generation reaches that limit: at
the end of a collection, from its last-resort allocation retry, and from its
check for collections that free too little. The callback:

- On the first call on a live isolate: records the memory reason, calls
  `terminate_execution`, and raises the old-generation limit once, to at least
  twice the hard line (max(current + 32 MB, 2 × hard)). The terminate only
  lands at the next interrupt check, and the allocation in flight must finish,
  or V8 aborts.
- On a later call on the same live isolate: raises nothing. If V8 still needs
  room, it aborts the child with the fatal line below.
- During teardown: always grants 1 TiB. With incremental marking on,
  disposing the isolate finishes it with a full collection (`Isolate::Deinit`
  → `Heap::StartTearDown` → `CppHeap::StartDetachingIsolate`), which can call
  the callback; with `--noincremental-marking` there is no marking to
  finish. No guest code runs any more, and a refusal would abort the
  process. The callback's data outlives the isolate for the same reason.

V8 does not size-check a large object allocated in the young generation when
the allocation succeeds without a collection. So a flattened string can land
past the cap with no callback at all, and the heap limit and the allocator
budget each hold only their own part to the line. The runtime therefore reads `used_heap_size +
external_memory` (objects plus buffers) at the end of every turn, before an
early Result goes out, and after prefix evaluation (the shape of workerd's
`IsolateLimitEnforcer::exitJs`; isolated-vm checks the same sum after a
collection).

- Under the hard line, nothing happens.
- Over it, both parts still count dead objects and dropped buffers, so the
  runtime runs one memory-pressure collection
  (`MemoryPressureNotification(kCritical)`, one full collection, sometimes
  two). The run fails if the callback fired during it or if objects plus
  buffers are still over the line. Otherwise it goes on. Measured in the
  failing case with the earlier low-memory collection (two to seven full
  rounds), live data at 1.25 hard lines, release build, one machine: about
  10 ms at 128 MB, 40 ms at 300 MB, 0.2 s at 1024 MB.
- With the heap alone over 1.5 hard lines, the run fails without collecting,
  even if the heap is garbage. A collection moves live young objects into the
  old generation, and that much could exceed the callback's one raise and
  abort the child. This shortcut reads the heap only: a dropped buffer stays
  in `external_memory` until a collection, so buffers always get one first.

The check and its collection run after the turn's guard is cleared. They count
as wall time, not CPU time, so a finishing turn can report `wallTimeMs` above
its limit by up to the collection time. The run whose turn ends over the line
gets `ERR_MEMORY_LIMIT`, and its co-resident runs get `ERR_INSTANCE_RESET`. A
cold start fails the same way, which does not break the prefix. A run whose
Result already went out early (a `waitUntil` tail or an open stream) keeps its
success Result while the instance resets, as with a guard kill in its tail: a
tail still running is reported truncated, and a tail that finished in that
turn keeps its own status.

One gap stays open. Live data between the old generation's limit and the hard
line passes the turn check without a collection. V8's next collection, possibly
in a later run on that instance, can still fire the callback there.

Some allocations still end in V8's fatal out-of-memory abort, which takes the
whole runtime child and every run in flight on it. Measured on a one-off with a
128 MB cap:

- flattening a 256 MB string whose parts were already in the old generation
  (`CALL_AND_RETRY_LAST`);
- `new Array(50 * 1024 * 1024).fill(0)` (`Reached heap limit`);
- `JSON.parse` of an array of 6 million or 20 million `{}` (`Reached heap
  limit`).

The last two keep allocating inside one builtin after the first callback has
spent the raise. Also measured: a live 256 MB young string under a 128 MB cap
aborts the child (`Reached heap limit`) when a full collection runs before its
turn ends (a test build whose check still collected above 1.5 lines; that is
why the check does not). Derived from V8's source, not measured: a live young
large object of about twice the hard line or more meets the same end whenever
V8 collects before its turn ends.

The child registers V8's OOM error handler on every user-code isolate, with
that isolate's record of its prefix and executing run as the handler's data,
so before that abort it writes one line, to the `crash` file next to its
socket and to its stderr:
`[iso4-v8] fatal cause=oom-heap phase=run run=42 prefix=7 msg="Reached heap
limit"`. `cause` is `oom-heap` or `oom-other`; `phase` is `run`, `oneoff`
for `sandbox.run()`, `cold-start` while the prefix evaluates (`run` names
the run that triggered it), `idle` between runs, or `none` outside any
isolate; a value that does not apply is left out. `key` follows `prefix`:
the child's `--key`, quoted and escaped like `msg`, on every kind of line,
left out when the child has no key. `msg` comes last, holds
V8's message and ` (<detail>)` if V8 gave one, escapes `"`, `\` and control
bytes as `\"`, `\\` and `\xHH`, and is cut so the line stays within 1024
bytes. The record belongs to the isolate, so heap OOMs raised on V8 worker
threads (parallel scavenge or evacuation, background `LocalHeap` allocation)
name the same run. The line names the run whose turn was executing; a
co-resident run's continuation resumed inside that turn is reported as the
turn owner. OOMs raised with no current isolate (Zone exhaustion on
background compile threads) reach the process-wide callback the child
registers before V8 initializes, with `phase=none`. A V8 fatal error (a
failed `CHECK`) writes `cause=v8-fatal`, `key` and `msg` only. The signals
SIGSEGV, SIGTRAP, SIGABRT, SIGBUS and SIGILL write `cause=` with the signal
name and `key`, nothing else; the handler then ends the process with that same
signal, so the host sees the true cause (V8's own abort is a trap
instruction in this build, so an OOM death is SIGTRAP). One death writes one
line, whichever of these it passes through first. With the OS sandbox
on (§1.2), a call off the syscall allow list writes `cause=seccomp
syscall=<n> arch=<arch>` and `key`, then aborts: that death is SIGABRT. A
SIGSYS the filter did not send (one from another process, or the child's own
`tgkill` to its own pid) writes `cause=SIGSYS` and `key`, aborts, and dies by SIGABRT. On the OOM path V8 still
prints its own output around the line: its `<--- Last few GCs --->` block
before it, and after it a `# Fatal error` block with `API fatal error
handler returned after process out of memory` and a C stack trace. The host inherits the child's stderr
and sees the line unparsed. Core writes no line itself: it calls the fatal
hook an embedder passes as `EngineOptions::on_fatal` to `Engine::start`, and registers none of these V8
callbacks when no hook is set, so V8 prints its own messages, like any plain
V8 embedder.

Capacity reserves the **hard** line: `admit_isolate` must not admit an
isolate whose real ceiling could tip the container past the 90% admission
line — the banded ceiling for a prefix instance, the bare cap for a one-off.
Two things pass that ceiling. The callback's one raise lets the heap grow to
twice the hard line or more; past the raise the child aborts. A large object
allocated in the young generation can pass the cap with no callback, at any
cap, up to V8's largest single object (about 1 GB, not measured), and is held
until its turn ends and the check fails the run; that was true before the
check as well. Admission counts neither.
`maxConcurrentRuns`'s default divides the budget by the banded number, the
wider of the two. Nothing else changes — the watermarks read the child's
measured RSS, never a configured cap.

**CPU time** is the executing thread's CPU clock, bracketed: the bracket
opens every time V8 enters JS execution (`script.run`, `module.evaluate`,
microtask checkpoint, callback dispatch) and closes every time control
returns to the Rust event loop waiting for a host response. So
`await fetch(...)` does not count against the budget; tight loops do. The cap
is enforced by a thread that calls `isolate.terminate_execution()` when the
bracketed CPU exceeds `cpuTimeMs`.

A thread clock rather than wall (#196) because a turn's thread shares the
container's cores with other threads, and a wall bracket charges a run for the
time it sat descheduled waiting for one. Measured on a 2-core container when every
instance still ran on its own thread, one compute run read 2.1 ms at 6 slots
and 86.1 ms at 256 — the same guest code, the same ~5 ms of real work. So the same run
now reports the same figure whatever else is co-resident, and a starved run
gets its whole allowance and simply takes longer in wall terms, with
`wallTimeMs` still bounding it. What a thread clock cannot see is V8's own
background threads (GC, compilation); that work is real but unattributable —
V8 does not say which pool thread served which isolate — so the reported
figure runs modestly under true cost rather than wildly over it. TurboFan
and Maglev compiles stay in the background: a top-level lock clears V8's
request to install their code, so after every lock the runtime asks again
(`crates/core/src/code_install.cc`). Sparkplug's install request is lost the
same way and is not re-requested, so Sparkplug compiles inline and is counted
here. Turning all background compiles off instead, which a workerd comment
says Cloudflare's internal embedder does, would put every compile into this
figure and the allowance formula; measured, it cost one-off runs 7-19%
throughput.

**Wall time** (`wallTimeMs`) caps the run's OWN logic time: execution plus
async waits, each wait counted until its answer arrives at the runtime. It
catches runaway-await cases (e.g., a host fetch that never resolves), while
engine time — turns for co-resident runs, delivery backlog — neither erodes
the budget nor is capped by it. Enforced as a per-run deadline that slides
by exactly the engine time the run absorbed. What the clocks count:

```
 enqueued
            ┌──────┬───────┬────────┬──────┬───────┬──────┐
┄┄┄┄┄┄┄┄┄┄──┤ own  │ await │ other  │ own  │ await │ own  ├──▶
not counted │ turn │ bridge│ runs'  │ turn │ timer │ turn │  Result
            └──────┴───────┴────────┴──────┴───────┴──────┘
            ▲ dispatch                          processed ▲
            ├─────────────────────────────────────────────┤ durationMs
            ├──────────────┤        ├─────────────────────┤ wallTimeMs
            ├──────┤                ├──────┤       ├──────┤ cpuTimeMs
```

- `cpuTimeMs` — CPU burned during the run's own turns, read from the
  clock of whichever loop thread runs each turn; the bracket pauses at
  every await, and time descheduled under contention never enters it, so the
  figure does not move with how many runs share the host. Bridge round-trips
  are itemized separately in `bridgeCalls[]`.
- `wallTimeMs` — the run's own logic time: execution plus genuine async
  waits, each wait counted until its answer arrives — a busy loop
  delivering it late adds nothing. A wait counts in full even when the
  engine runs other code meanwhile, so co-resident runs' wall times
  overlap; the excluded "other runs'" slice is only engine time after the
  answer was already in.
- `durationMs` — the full picture, dispatch to the processed conclusion:
  wall plus the engine's time (co-resident runs' turns, backlog drain).
  Time queued before dispatch counts in none of the three, including a
  one-off's wait for its first turn on a core (§6.4); a later wait for a
  core lands in `durationMs - wallTimeMs`. The host-side wait for a run
  slot is reported beside them as `queueWaitMs` (§6.4).
- The wall deadline fires in **arrival order**: an answer that reached the
  runtime while budget remained is always delivered, even when the loop only
  processes it later; arrivals after the deadline can never delay it. Since
  only own time erodes the budget, `durationMs` can exceed the `wallTimeMs`
  limit on a busy instance — the run is never charged for the engine.
- Timers are inputs due at T: under load they fire late, never early, and
  the delay is measured from the frozen clock's last sync, so CPU burned
  before `setTimeout` in the same turn shortens the real wait. Arrival
  stamps are exact within one connection, best-effort (~µs) across
  connections feeding the same instance.

**Result serialization is guest execution.** V8's `ValueSerializer` follows
structured-clone semantics: a getter on an exported object (or on a `call()`
return value) is invoked during serialization, and its computed value is what
crosses. All three budgets therefore stay armed until the result blob exists —
the CPU and wall guards cover export extraction and serialization, and the
memory budget covers whatever a getter allocates. A getter that never returns
is terminated like any other runaway guest code, and the time spent
serializing a large result counts against `cpuTimeMs`/`wallTimeMs`. A run
whose guard fires during serialization fails with the timeout error; it never
returns a partial result. workerd enforces its limits across serialization
the same way.

**Bridge payload sizes**: `maxBridgeCallBytes` caps what untrusted sandbox
code can send to host handlers per call (violation:
`ERR_BRIDGE_PAYLOAD_TOO_LARGE`, fatal). The inbound direction has no
dedicated knob: a run's `memoryMb` is its natural allowance — a response the
sandbox couldn't hold is pointless — enforced by the session demux per run
when it routes the frame (64 MiB framing default when `memoryMb = 0`).

**Export size** (`maxExportBytes`): Rust serializes all exports into one V8
blob and measures that blob. If it exceeds `maxExportBytes` the run fails with
`ERR_EXPORT_TOO_LARGE` before the `Result` frame is written. The check is on
the bytes that actually cross the socket, so it costs nothing extra.

**Stdout/stderr sizes** (`maxStdoutBytes`, `maxStderrBytes`): Rust tracks
running byte totals during console capture. Any line whose addition would
push the total over the configured cap is silently dropped; the run continues
normally. Zero disables the cap.

**Grace budget** (`graceMs`): after a run's value has been serialized
and the early Result shipped, background work registered with `waitUntil`
keeps running under its own budgets — this wall cap for the whole registered
set (enforced as a loop deadline of the instance's turn loop, so a boundary
stop is clean), plus a fresh CPU allotment sized like `cpuTimeMs` whose guard terminates a runaway continuation mid-turn — a
taint on a warm instance, like any fired guard. `maxBridgeCalls` keeps
counting on the run's counter through grace, so one run has one bridge
budget. Grace wall and CPU time are metered separately and reported on the
`RunComplete` frame; they are never billed to the run's own
`durationMs`/`cpuTimeMs`. Zero disables the grace phase: registered work dies
when the value settles. Cloudflare's `ctx.waitUntil` (30 s) is the model.

Hardening from the pre-merge security review: the grace loop ends
the phase as soon as the CPU guard kills a background task, so the connection
slot frees at once instead of being held for the rest of `graceMs` (a
slot is only held long-term by work that is genuinely still running — freeing
it during live grace requires the run-tagged post-Result frames the
streaming design introduces,
recorded there as a requirement). The grace loop reads each registered
promise's state directly from Rust, so a guest that replaces
`Promise.allSettled` cannot affect it. The rejection text carried
on the final frame is capped (256/2048 bytes), and an oversized grace report
is substituted by a minimal one rather than costing the connection. A host
`AbortSignal` firing during the epilogue cancels the background work
gracefully (a `Terminate` truncates the grace phase; the report still
arrives). Grace console output shares the run's remaining
`maxStdoutBytes`/`maxStderrBytes` budgets rather than getting fresh ones —
deliberate, one cap per run.

`waitUntil(value)` itself is a runtime-owned global (reserved name, installed
non-enumerable like the web classes) and is also importable as
`import { waitUntil } from 'iso4:runtime'` — the second runtime-owned module
specifier after `node:async_hooks`. It is available to run code only: setup
code (the prefix) gets a catchable error, since setup must finish inside the
warm-up budget. Registered values that are not promises
count as already-settled work. The host sees the outcome as
`result.waitUntil?: Promise<WaitUntilResult>` — present only when work was
registered, always resolving (never rejecting) with the grace status
(`settled` / `truncated` / `failed`), grace-time telemetry, and console
lines. A rejected background promise is a normal `failed` outcome (the code
finished via its error path — no taint, the instance is reused); only a
guard-fired mid-turn kill taints.

### 4.2 Globals (block-listed, not allowlisted)

Globals are _not_ a free-for-all. The runtime owns a fixed set of reserved
names that the host must not shadow:

- `console` — owned by the runtime for output capture.
- `waitUntil` — the grace-phase registration function (§14).
- `setTimeout` / `clearTimeout` — native timers on the instance loop's
  deadline heap (§7 item 8): no bridge, no host involvement, virtualized
  onto the frozen clock. `setInterval` does not exist and is not reserved —
  it is incoherent for run-scoped code (an interval never settles), a
  closed question rather than a pending tier.
- The web runtime the runtime installs: `Headers`, `Request`, `Response`,
  `TextEncoder`, `TextDecoder`, `URL`, `URLSearchParams`.
- `NaN`, `undefined` and `Infinity` — non-writable, non-configurable
  properties of the global object, so a host global under one could never
  take effect. Refused for every value kind instead of being dropped.
- `__proto__` — assigning it replaces a prototype (of `globalThis`, or of
  the client's dispatch table) instead of creating a property.

These are **enforced**, not merely documented: a host global using one of these
names is rejected with `ERR_RESERVED_NAME`. Allowing a host to shadow
`Response` would leave user code building objects the codec cannot recognise.

> **Correction (this section previously claimed otherwise).** These were
> listed here as "V8 built-ins" alongside `crypto`, `Event`,
> `AbortController` and `AbortSignal`. They are not. Plain V8 provides none
> of them — they are embedder-supplied in Node, Deno and browsers, and a bare
> iso4 sandbox had **no** web globals at all beyond `console`. `Headers`,
> `Request`, `Response`, `TextEncoder`, `TextDecoder`, `URL` and
> `URLSearchParams` are now installed by the runtime (see §4.2.1 below);
> `crypto`, `Event`, `AbortController` and `AbortSignal` still do not exist
> and are **not** reserved. `waitUntil` joined the reserved list with the
> grace-phase feature.

Any name **not** on that reserved list may be provided by the host as a
global. The host passes `globals: { fetch: fn, myTool: fn, transform: fn }`
and each name becomes a bridge stub in the sandbox's global object —
callable from user code just like a built-in.

`fetch` is not special in this mechanism. It is simply the most common
global name hosts will provide. It goes through the exact same bridge path
as `myTool` or any other host-provided global (see §12.1).

Everything else the host wants to expose goes through `imports`. Globals are
for things user code expects to find as a bare name (`fetch(url)` not
`import { fetch } from 'host:net'`). When in doubt, prefer `imports` —
they are statically greppable and cannot accidentally shadow a built-in.

Host-provided globals are **enumerable by default**, the way browsers keep
`fetch` enumerable on `window`. The object global forms accept
`enumerable: false` as a per-global opt-out — useful when an injected
capability should not be swept up by enumeration-driven sandbox code; the
bare-function and bare-string shorthands are always enumerable by design. The
flag is stored with the prefix declaration, so the between-runs placeholder
installs with the same attribute and the enumerated surface never differs
between prepare time and run time. Non-enumerable is hygiene, not secrecy:
the name still appears in `Object.getOwnPropertyNames` (language semantics,
identical in every engine) and stays callable by anyone who knows it — a
capability that must be undiscoverable belongs in `imports`, which nothing
can enumerate.

The runtime's own plumbing is never enumerable: every name under the
`__iso4_` prefix (the `__iso4_call` dispatcher, shim handler keys) and the
web classes install with `enumerable: false` regardless of any flag, so
enumeration-driven sandbox code (`for (const k in globalThis)`, serializers,
environment snapshots) never trips over internals. `__iso4_` is therefore the
runtime-internal namespace: a host global under that prefix would install
non-enumerable too; do not name globals into it.

Hosts that generate global names (one per API namespace, say) check them
against the `SANDBOX_GLOBALS` set from `@iso4/sandbox/utils` — every name a
fresh sandbox defines, V8 built-ins included. Of those, only the runtime-owned names above
are enforced. A host global named after any other V8 built-in replaces it.
An integration test compares the set against a live sandbox, so a
V8 bump that adds a global fails CI until the set is updated.

The `RESERVED_WORDS` set (same entry) is the other half: names that cannot be
a binding in module source (reserved words plus strict-mode `eval` and
`arguments`). A host-module key under one is refused before the run, except
`default`, which maps to the module's default export (iso4 emits
`export default`). `is_valid_export_identifier` in `v8/modules.rs` mirrors
the list.

Any string is a valid host global name; `ERR_RESERVED_NAME` is the only
name check. Every host global is a property of `globalThis` (`enumerable:
false` only hides it from enumeration), so a name that is not a JavaScript
identifier, or is in `RESERVED_WORDS` other than `eval` and `arguments`
(`my-tool`, `user.lookup`, `class`, `1abc`), is reachable only as
`globalThis[name]`, not by bare name. Hosts that mirror external names one
to one rely on this. If iso4 ever adds a global that is not a property of
`globalThis` (a lexical binding only), the identifier rule would apply to
that kind. A name that is not a well-formed string (a lone surrogate, as in
`'y\uD800'`) is refused on the client with a plain `TypeError` before
anything is sent. Import specifiers cross the wire as UTF-8 too and get the
same refusal.

Host-module export names follow the full Unicode `IdentifierName` grammar
(`ID_Start`/`ID_Continue` plus `$`, `_`, and ZWNJ/ZWJ after the first
character), so `café` and `π` are valid. This is exactly what V8 accepts.
The client uses a Unicode property regex; the runtime uses the
`unicode-ident` crate's XID tables widened by the few code points in ID but
not XID.

Hosts check names up front with the `@iso4/sandbox/utils` entry, which
imports nothing from the client and never loads the binary. It is the only
place that exports
`IDENTIFIER_NAME` (the client regex), `RESERVED_WORDS`, `SANDBOX_GLOBALS` and
two predicates. `isValidExportName` answers whether a string can be a key
of a host-module object in `imports`: an identifier that is not a reserved
word, or `default` (the module's default export, never
`export const default`). The client's host-module key validation calls it.
`isValidGlobalName` is the global-name check `prepare()` and `run()` apply:
a well-formed string that is not runtime-owned. The runtime-owned half is
enforced only by the runtime (`check_not_reserved`); `names.ts` keeps a copy
of `RESERVED_GLOBAL_NAMES`. A test runs every name in the copy and every
`SANDBOX_GLOBALS` name as a global against the runtime, so the copy cannot
list a name the runtime accepts, and cannot miss a reserved name a fresh
sandbox defines. A runtime-only reserved name outside both would go
unnoticed.

### 4.2.1 The web runtime

The sandbox ships a minimal, deliberately incomplete web runtime so that
request/response-shaped code can run and so `Request`/`Response` can cross the
boundary as real objects rather than flattening.

Installed: `Headers`, `Request`, `Response`, `TextEncoder`, `TextDecoder`,
`URL`, `URLSearchParams`.

**Implementation.** Each of the three serializable classes is a JS class
extending a native `FunctionTemplate` shell whose instance template declares one
internal field. The field is what makes serialization work: V8 routes objects
with internal fields to `WriteHostObject` off a map field read, leaving
`HasCustomHostObject()` `false` so no embedder callback fires for ordinary
objects. workerd depends on the same property. Behaviour above the shell is JS,
installed once into the build-time startup snapshot (§11.7). *Which*
type an instance is comes from a private-symbol tag stamped at construction —
never from `instanceof` or `globalThis` lookups, both of which guest code can
redirect. Private symbols are unreachable from guest JS, so the identity can
be neither forged nor destroyed by a run.

**Deliberate deviations from spec**, in scope terms rather than bugs:

- `.body` is a minimal reader-shaped stream (`getReader()`, `cancel()`,
  async iteration), not a full WHATWG `ReadableStream`. It is `null` only
  when there is no body. On a buffered body it is made on first access and
  reading it consumes the body; the body stays buffered on the instance, so
  an instance whose `.body` was only checked still crosses the boundary.
  `text()`, `json()`, `arrayBuffer()`, `bytes()` drain streamed bodies
  transparently.
- No `Blob` or `FormData`, so no `blob()`/`formData()` and neither works as a
  body initializer.
- No `crypto`, `AbortController`, `AbortSignal`, `Event`, `structuredClone`,
  `queueMicrotask`. (`setTimeout`/`clearTimeout` exist as native runtime
  globals — §7 item 8.)

`URL` is not on this list: parsing and every component setter run natively on
ada (the parser Node.js uses, vendored into the runtime binary via the
`ada-url` crate), so component semantics — IDNA, relative resolution,
non-special schemes — match Node by construction. The class is gated end to
end on the WPT URL corpus (`crates/core/tests/wpt/`), and the `URL.parse`
and `URL.canParse` statics are included. `URLSearchParams` remains JS.

Widening this set is additive and does not change the wire format
(`docs/protocol.md` §4.4), which is why the tier was chosen deliberately rather
than aiming at full compliance up front.

### 4.3 Imports

The full extension point. `imports` is a flat map keyed by specifier; the
value type is the discriminator:

- **String value — source module.** The host provides ESM source as a
  string. V8 compiles and evaluates it inside the isolate; transitive
  `import`s resolve back through the same map. Zero per-call bridge cost.
- **Object value — host module.** The host provides a JS object whose
  shape becomes the module's exports. The client walks the object
  recursively and ships the **shape as plain data** over the wire:
  function leaves as bare markers, data leaves as V8 value blobs, nested
  objects as trees. No JS source is ever generated from the data. The
  Rust runtime builds the module natively:

  ```js
  // Rust-emitted module for { search: fn } — a fixed-shape template.
  // Only identifier-validated export names and integer indices appear;
  // the values array rides on the module's import.meta, populated by a
  // native V8 callback.
  export const search = import.meta.__iso4[0];
  ```

  Data leaves are materialised with the value codec (`blob::deserialize_value`);
  each function leaf becomes an async trampoline built by a fixed factory
  — `(id) => (async (...args) => await globalThis.__iso4_call(id, ...args))`
  — with its **handle ID passed as a number**, never printed into source.
  Handle IDs are assigned by the runtime in tree-walk order over the
  declared bindings, and the runtime owns the `id → (specifier, path)`
  table: when a trampoline fires, the dispatcher resolves the ID before
  the `BridgeCall` frame is written, so the frame (and the bridge-call
  record) carries the real `tools:search.query`-style name and the IDs
  never leave the runtime. The TS client routes the call through a
  location-keyed handler map (`(specifier, path) → fn`).

  A **path** is the list of keys from the top-level export to the leaf,
  and it crosses the wire as that list of segments, never joined. Nested
  keys may contain dots: `{ api: { 'a.b': f1, a: { b: f2 } } }` declares
  two leaves, `["api", "a.b"]` and `["api", "a", "b"]`, each dispatched to
  and rebound on its own handler. The joined `tools:search.query` form is
  only the readable name in bridge-call records and error messages. Nested
  keys must be well-formed strings (no lone surrogates); the client refuses
  others with a `TypeError`.

  `__iso4_call` is a reserved bridge stub the runtime installs itself
  whenever the declared imports contain a function leaf. There are **no
  generated bridge-global names** — nothing to sanitise, no collision
  class. Nested objects mixing data and functions are walked recursively
  (shape depth capped at 64, see below) and Just Work — `db.users.create()`
  is a single dispatcher call to one handle ID, no more expensive than a
  flat call.

  The same dispatcher is the foundation for **callable handles**
  (Phase 13): functions *returned* from a bridge call get registered the
  same way and materialise into the same trampolines, so
  request/response objects (`res.json()`) become purely additive.

```ts
imports: {
  // string → source module
  "lodash-es": lodashEsmBundle,

  // object → host module (shape shipped as data; Rust builds the module)
  "host:tools": {
    search: async (q) => mySearch(q),
    version: "1.0",
    cfg: { mode: "prod", helpers: { greet: () => "hi" } }, // nested mix is fine
  },
}
```

Both flavors materialise as standard ESM source-text modules inside the
isolate; the host-module template is Rust-emitted and contains no
host-provided text. The runtime resolver looks up each specifier in
`imports`. A missing specifier surfaces as `ERR_MODULE_NOT_FOUND`, whose
message names it and, for a nested import, the module that imported it.
Every other linking failure (a missing named export, say) is `ERR_IMPORT`
with V8's message; a source import that does not compile is `ERR_USER_CODE`
with `name: 'SyntaxError'`, like any other syntax error.

The object form imposes these restrictions on the value tree:

- **Function leaves** must take serialisable data and return serialisable
  data. In v1 the trampoline is always `async` because bridge calls
  cross a UDS round trip; the sandbox always `await`s the result.
  Synchronous delivery is Phase 11 (see the sync-leaves note below).
- **Function arguments may not themselves be functions** (no callback
  support in v1). Bridge rejects with `FunctionArgumentNotSupported`.
  Passing host functions back to the sandbox via *return values* is
  Phase 13 (callable handles).
- **Data leaves** must be representable in V8's serialization format — see
  `HostExportData` and §5.1 for the set. They are **not inspected at
  registration**: the value goes straight to the serializer, which is the
  single gate on what may cross. A pre-walk would duplicate the serializer's
  work on the Node main thread at O(values), and any hand-maintained allowlist
  would drift from V8's real capabilities. Unsupported values therefore fail
  with the serializer's own data-clone error when the payload is encoded — still
  before anything reaches the sandbox, but without a path annotation.
  One consequence: a **cycle through a plain object** still throws, because the
  shape walker must descend plain objects to find function leaves and cannot
  tell nested shape from cyclic data. Cycles inside any other container
  (arrays, `Map`, `Set`, class instances) cross fine.
- **Shape depth is capped at 64 levels** (a node's path length from its
  top-level export). The runtime decodes and walks the shape recursively on a
  fixed-size thread stack, and the Rust child is shared, so an unbounded
  shape would be a crash of every tenant, not of one run. The client refuses
  a deeper shape at registration with the offending path; the runtime
  independently refuses it at decode (`docs/protocol.md` §5.2). Because
  plain objects always describe shape, deep plain-object *data* counts
  against this cap too; data inside any other container is bounded only by
  V8's own deserializer depth (`docs/protocol.md` §4.4.6).
- **Stateful object handles** (`createReadStream` returning a stream)
  remain unsupported; nothing changes there.
- **Class instances with prototype methods** — methods on the prototype
  are *not* discovered by the walker (own enumerable properties only).
  Copy methods onto the instance explicitly if you want them exposed.

Rebinding on `prefix.call()` is keyed on the same shape: only function
leaves declared at `precompile()` time may be rebound, and only with the
same signature. TypeScript enforces this via `RebindImports<I>` at compile
time. At run time the client checks the rebind **locations**
(`specifier` + leaf path) against the shape it kept from `prepare()` and
rejects the run before sending (§5.2): `ERR_UNDECLARED_BINDING` for
locations never declared, `ERR_FROZEN_BINDING` for declared-but-frozen ones
(source modules, data leaves). The Rust runtime repeats the same check on
the `PrefixRun` payload against the shape stored with the prefix, so a
non-TS client cannot skip it.

#### Implementation note: how host modules are built (shape-as-data)

Two earlier iterations informed the current design:

1. **Synthetic V8 modules** (original Phase 7):
   `v8::Module::create_synthetic_module` binds exports natively, but the
   synthetic module object holds a native evaluation-steps pointer. Any
   prefix that makes the module reachable from the snapshot heap (a
   namespace stash, a closure over an imported binding) would then
   require V8 external-reference bookkeeping on snapshot creation *and*
   every restore — a crash, not an error, when missed.
2. **Client-side source generation**: the TS client walked the object and
   emitted ESM text (function leaves as `__iso4_call(<id>, …)` stubs,
   data leaves as printed JS literals). Snapshot-safe, but emitting code
   from data is an injection-adjacent surface, and Rust only ever saw
   opaque generated source — bridge records needed TS-side name
   resolution.

The shipping design keeps the best of both: the shape crosses the wire as
**plain data**, and the Rust runtime emits only a fixed template
(`export const <name> = import.meta.__iso4[<i>];` — identifier-validated
names, integer indices) while building every value natively and handing
the values array to the module through V8's import-meta callback. The
module is an ordinary source-text module, so the prefix's host-module
bindings are plain JS with no native pointers — they re-evaluate cleanly
in every run; and the
runtime owns the handle table, so bridge frames and records carry fully
resolved names.

#### Implementation note: sync function leaves (Phase 11)

The wire shape tags each function leaf async or sync, and the runtime
picks the matching trampoline factory: async (`__iso4_call`, returns a
Promise) or sync (`__iso4_call_sync`, blocks the isolate and returns the
value directly):

```js
// async leaf trampoline (built by the async factory)
(async (...args) => await globalThis.__iso4_call(id, ...args))
// sync leaf trampoline (built by the sync factory)
((...args) => globalThis.__iso4_call_sync(id, ...args))
```

**How a leaf is classified.** Default by inspecting the host handler:
`fn.constructor === AsyncFunction` (the robust check). **Do not** use
`fn.toString()` parsing for the `async` keyword — it silently misclassifies
bound async functions, which stringify to `function () { [native code] }`
with the keyword stripped (verified). A sync handler (`() => x`) → sync
stub; an async handler (`async () => x`) → async stub.

**Important semantic caveats this classification does not capture, so an
explicit per-leaf override must remain available:**

- Detection only chooses the **sandbox-side calling convention** (Promise
  vs blocking value). It does not change host-side behaviour: the host
  dispatcher always `await`s the handler before replying, so an async
  handler can back a sync sandbox stub and vice versa. `readFileSync` in
  the sandbox can be backed by `async (p) => await fs.readFile(p)`.
- A sync function that returns a Promise (`() => Promise.resolve(1)`) is
  classified "sync" by the constructor check but behaves async. The host
  awaits the result regardless, so this still works; the only effect is
  the sandbox sees a blocking stub.
- Sync stubs **block the isolate** (no concurrency, no `Promise.all`
  parallelism, microtasks paused during the wait). That is the point of
  sync, but it means auto-classifying every plain arrow function as sync
  could surprise authors who wrote `() => x` without intending blocking
  semantics. **Open question for Phase 11:** is the constructor-based
  default the right policy, or should sync be strictly opt-in
  (`{ sync: true, handler }`) with async the default for everything? The
  CPU-budget bracketing and wall-clock preemption from Phase 3 already
  make blocking safe; the question is purely ergonomic.

Mechanically this is purely additive over today's design: a second
reserved dispatcher stub (`__iso4_call_sync`), a second trampoline
factory, and one blocking bridge callback in Rust. The handle table, the
ID assignment, and the shape walker are unchanged — sync-ness is a
property of the *trampoline*, not of the handler map entry.

---

## 5. Result extraction

User code is always parsed as ESM. Results come back via `export`:

```js
// User code
const res = await fetch('https://api.example.com/data')
const data = await res.json()
export default data
export const fetchedAt = Date.now()
```

```ts
// Host result
{
  ok: true,
  exports: {
    default: { /* ...data... */ },
    named: { fetchedAt: 1700000000000 },
  },
  stdout: "",
  stderr: "",
  durationMs: 142,      // complete wall-clock, measured in the runtime
  wallTimeMs: 97.2,     // own logic time: execution + async waits (to arrival)
  cpuTimeMs: 12.4,      // CPU burned in the run's own turns; bridge waits excluded
  bridgeCalls: [        // recorded in the runtime; metadata only, never payloads
    { name: "fetch", startMs: 0.4, durationMs: 2.3, argBytes: 180, responseBytes: 41208, ok: true },
    { name: "charge", startMs: 2.9, durationMs: 0.1, argBytes: 40, responseBytes: 0, ok: false, reason: "dropped" },
    // reason ∈ blocked | error | unanswered | dropped — see types.ts BridgeCallFailureReason
  ],
}
```

### 5.1 What can be exported

The boundary carries **data, not behavior**. Values travel as V8
serialization blobs (`docs/protocol.md` §4), so anything V8's own format can
represent crosses as a **real instance**:

- Primitives: `undefined`, `null`, booleans, numbers, strings
- `BigInt` (arbitrary precision)
- `Date`, `Map`, `Set`, `RegExp`, `Error` (and its subclasses)
- `ArrayBuffer`, every `TypedArray`, `DataView` — element type preserved, and
  a `subarray` window carries only its window
- Arrays (including sparse ones — except as bridge call arguments, §12.1)
  and plain objects
- Cyclic and shared references — object identity survives the round trip

Behavior does not cross. These cannot be carried:

- Functions and classes
- Promises (must be `await`ed before exporting)
- Symbols
- `WeakMap` / `WeakSet` / `Proxy`

**A Promise export is dropped whatever its state.** Nothing awaits it on the
export path: `export default Promise.resolve(42)` is skipped exactly like
`export default new Promise(() => {})`, because the serializer sees a Promise
either way and V8's format cannot carry one. Write
`export default await something()` — the module's evaluation promise settles
before the runtime reads the namespace, so the awaited *value* is what gets
exported. A call's return value is the exception and behaves the opposite
way: `prefix.call()` awaits a returned Promise and gives you its value
(§5.3).

How a refusal surfaces depends on the position:

- **Exports are skipped, never fatal.** An export whose value cannot cross —
  directly (`export default () => {}`) or nested
  (`export default { fetch }`) — is simply **absent** from `exports`, with
  its name reported in `skippedExports` so nothing is silently hidden. The
  whole offending export is dropped (whole-export skip, no partial pruning);
  sibling exports keep crossing. This is what makes
  `export default { fetch }` a first-class module shape: a plain `run()` on
  it reads the module's declaration exports instead of failing.
- **Everything else stays loud**: a call's return value (§5.3) and bridge
  values report `ERR_EXPORT_NOT_SERIALIZABLE` (sandbox → host) or a
  `TypeError` in the host encoder / `ERR_HOST_BRIDGE` (host → sandbox),
  since there the value *is* the result and skipping would mean silently
  returning nothing.

The same value contract applies in both directions — bridge call arguments,
bridge return values, host-module data leaves, call arguments/results, and
exports. The one carve-out is arrays with holes in bridge call arguments
(§12.1).

Two behaviours worth knowing:

- **Class instances flatten silently** to their own enumerable properties
  (`new Tenant()` → `{ id: "t1" }`; methods and prototype are gone). Node's
  serializer offers no hook to reject them, so this is an accepted trade-off
  rather than an oversight — copy what you mean to send into a plain object.
- **`"__proto__"` as an own key crosses as a plain own key.** It is defined,
  never `[[Set]]`, so the receiving object's prototype is untouched and no
  prototype pollution is possible.

Note for hosts: Node `Buffer` is a `Uint8Array` subclass, so it crosses
fine — but it always comes back as a plain `Uint8Array` (data preserved,
subclass identity not).

The **typed** contract matches the runtime one: `HostExportData` describes
exactly the list above, so what the type accepts is what V8's format carries.
Nothing on the host walks a value to check it — the serializer is the single
gate, and a value it refuses fails at encode time with its own data-clone
error. The one exception is the hole check on bridge call arguments (§12.1).

### 5.2 Errors

Every run resolves to one of three outcomes, discriminated by `status`:
`'completed' | 'failed' | 'aborted'`. `ok` is kept as a convenience alias for
`status === 'completed'`, so the common guard stays `if (result.ok)`; reach for
`switch (result.status)` when a deliberate abort must be told apart from a
genuine failure.

A completed run:

```ts
{ status: "completed", ok: true, exports: { … }, stdout, stderr, durationMs, wallTimeMs, cpuTimeMs, bridgeCalls }
```

All three outcomes carry the run's timings (`durationMs` wall, `cpuTimeMs`
active execution) and `bridgeCalls` — per-attempt metadata recorded inside
the Rust runtime; a failed entry says why (`reason`: `blocked` runtime-side,
`error` from the host, `unanswered` when the run ended first, `dropped` when
the abort beat the dispatch); see §5 above. Aborted runs carry these too: graceful termination (§14.7) has the
runtime send a real result frame on abort, so timings and `bridgeCalls` reflect
work done up to the abort. They report zeros and an empty `bridgeCalls` only
when graceful termination falls back to socket teardown (a CPU-bound run not
reading frames, or a signal already aborted at entry).

If user code throws (uncaught), or the runtime kills the isolate (memory, CPU,
wall), the run **fails**:

```ts
{
  status: "failed",
  ok: false,
  started: true,  // see below
  error: {
    name: "TypeError",
    message: "Cannot read property 'x' of undefined",
    code: "ERR_USER_CODE",  // or ERR_MEMORY_LIMIT | ERR_CPU_TIMEOUT | ERR_WALL_TIMEOUT | …
    stack: "...",
    fields: { … },  // all other own-enumerable props of the thrown error, if any
  },
  stdout: "...",  // whatever was emitted before the throw
  stderr: "...",
  durationMs: 42,
  cpuTimeMs: 3.7,
  bridgeCalls: [ … ],
}
```

`name`/`message`/`stack` are reserved: always read from the error's dedicated
properties, never mixed into `fields` — so a thrown object's own `code` or
`stack`-named field can't collide with or spoof the top-level values. Thrown
primitives normalise to `{ name: "Error", message: String(value) }` with no
stack and no fields.

If the host aborts the run via `run({ signal })` — a pre-aborted signal at entry
or an abort that fires mid-run (see §14.7) — the run is **aborted**. This is a
deliberate outcome, not a failure, so it gets its own `status`. `error` is
retained (its `code` is always `ERR_ABORTED`) so existing `!result.ok` /
`error.code` checks keep working, and `reason` carries whatever value was passed
to `AbortController.abort(reason)`:

```ts
{
  status: "aborted",
  ok: false,
  started,  // see below
  error: { code: "ERR_ABORTED", name: "AbortError", message: "run was aborted" },
  reason,   // the value passed to abort(reason), or undefined
  stdout, stderr, durationMs,
  cpuTimeMs,    // real, from Rust's graceful abort result (0 on teardown fallback)
  bridgeCalls,  // records up to the abort (empty on teardown fallback)
}
```

Failed and aborted results carry **`started`**. `false` is a promise: no
sandbox code ran for this run, prefix code on its cold start included, so
repeating it is safe. When that is not certain it is `true`; a wrong `false`
would run side effects twice, a careful `true` only costs a repeat. One field
covers refused, aborted and crashed runs, so a caller needs one check instead
of a list of codes. The runtime says when the first code is about to run
(`Started`, `docs/protocol.md` §5.13), and runs that code only once the message
has left the process. A completed result has no such field.

**When the process or its connection is lost**, the run fails too:

- `ERR_CHILD_CRASHED`: the supervisor (§17) saw the process exit.
- `ERR_CHILD_UNREACHABLE`: the connection was lost or could not be opened, and
  no exit was seen within 500 ms (5 s while a dead supervisor is being
  replaced, no wait when the host itself closed a connection that still
  worked). Also: no process can be started; then calls fail at once with the
  reason in the message, until a try of the supervisor works. And a call that
  repeated crashes kept waiting for the next process for 10 s (§17).

The sandbox outlives its process; `alive` is `true` until `dispose()`. Only
what was sent to the process fails. A run that still waits in the host, for a
slot, a connection or the next process, goes to the next one; an abort, a
`dispose()` or the 10 s above end the wait. A sent run is never repeated, not even one that is
proven not started: that is the caller's choice. There are two exceptions: a
prefix that went with the last connection (§11.3), and a process
that ends on purpose (a drain, §17): its refusal says that it was idle and runs
nothing, so the host asks once more, on the next process. A run with a streamed
body is not asked again, since its start may be read already. The host keeps the bytes of
every `Precompile` whose prefix it holds and sends them again on the first call
in a new process (§11.3). A prefix that broke stays broken there. What an
explicit `maxConcurrentRuns` does not pin starts over with the new process.

The result is _always_ an object; `status` (or the `ok` alias) discriminates.
The rule for throwing: only for mistakes the developer can fix in their own
code. Everything that depends on the state of the runtime is a result.
`run()` and `prefix.call()` throw for `sandbox.dispose()` while a run is
going, and for **setup errors**: options that are invalid before anything
runs. `createSandbox()`, `prepare()` and `readExports()` have no failed
result, so they throw an `Error` with those codes. Setup errors reject `sandbox.run()` and
`prefix.call()` exactly as they reject `prepare()` — a plain `Error` whose
`code` is a `SetupErrorCode` (`ERR_RESERVED_NAME`, `ERR_UNDECLARED_BINDING`,
`ERR_FROZEN_BINDING`, `ERR_INVALID_REBIND`, `ERR_PREFIX_DISPOSED`,
`ERR_PREFIX_BROKEN`, `ERR_PREFIX_ID_TAKEN` from `prepare()` only), or an
`Error` (`TypeError`, `ValueEncodeError`, …) without
an iso4 code that the client raises for a malformed option (a limit,
`memoryMb`, a global name that is not a well-formed string, host-module
shape, unencodable `globals`/`call.args` value). A setup error is a programming error, not an
outcome: nothing ran and retrying the same options can never succeed, so it
does not belong next to `ERR_USER_CODE`, and `RunErrorCode` does not list it.

The TS client checks first: reserved global names on `run()`/`prepare()`,
and on `prefix.call()` every global and import rebind
against the shape it kept from `prepare()`. A refusal throws before a pool
slot is taken or a frame is sent. The Rust runtime is the authority and
repeats every check except `ERR_INVALID_REBIND` (it never sees the value),
with the same codes and messages, so a non-TS client gets the same answer;
the client throws the runtime's refusal in the same shape, which also covers
what it cannot know in advance, such as a prefix broken by a cold start it
did not see. A prefix the runtime does not hold under that id and code hash
(§11.3) is not a setup error: the run fails with `ERR_PREFIX_UNKNOWN`. An already-aborted signal wins over validation and resolves as
aborted, except disposal: using a disposed prefix always throws
`ERR_PREFIX_DISPOSED`, and using a broken one (§16.4) always throws
`ERR_PREFIX_BROKEN`. Everything else — user code, limits,
bridge failures, abort, capacity and queue refusals, a lost process — is a result. That
includes `ERR_MODULE_NOT_FOUND`, `ERR_IMPORT`,
`ERR_CALL_TARGET_NOT_FOUND`, `ERR_CAPACITY_MEMORY`, `ERR_CAPACITY_CPU`,
`ERR_QUEUE_FULL`, `ERR_PREFIX_UNKNOWN`, `ERR_TYPE_NOT_SERIALIZABLE`,
`ERR_CHILD_CRASHED` and `ERR_CHILD_UNREACHABLE`.

### 5.3 Host → sandbox calls

Bridge calls run sandbox → host. The call API is the other direction: invoke a
function that already lives inside the sandbox, with real typed arguments, and
get its return value back — what `export default { fetch(request) }` needs to
be a first-class shape.

```ts
// direct run — the module just evaluated, so its namespace is right there
await sandbox.run({
  code: `export default { async fetch(request) { return new Response('hi') } }`,
  call: { export: 'default.fetch', args: [request] },
})

// prepared prefix — the common case, nothing compiled per request
const prefix = await sandbox.prepare({ id: 'checkout', code: bundle })
await prefix.call({ export: 'default.fetch', args: [request] })

// rebinding globals per call — orthogonal, comes free
await prefix.call({ export: 'default.fetch', args: [request],
                    globals: { fetch: perRequestFetch } })
```

The semantics:

- **Addressing is always relative to the module's exports**, never
  `globalThis`: a top-level exported function (`"handler"`) or a method on an
  exported object (`"default.fetch"`). For `run({ code, call })` the path
  resolves against the freshly evaluated module; for `prefix.call()` against
  the prefix module — live per run since prefixes re-evaluate (§11.6), so
  module-scope closure state is reachable.
- **`call` present ⇒ the result carries `value`** (the function's return
  value, awaited first when it is a Promise); **absent ⇒ `exports`. Never
  both.** Logs, `durationMs`, `cpuTimeMs`, and `bridgeCalls` are unchanged in
  either case; the wire's completion payload carries exactly one value blob
  either way.
- **The receiver is the object the final path segment was read from** —
  plain `a.b.c()` semantics (the namespace itself for a single segment), so
  handlers reading `this` work. A `globalThis` receiver would fail *silently*
  (`this.tag` → `undefined` in a 200 response); only the correct receiver or
  a loud error are acceptable, the same conclusion workerd reached
  (`ExportedHandler::self`). Path reads follow the prototype chain, so
  `export default new Worker()` resolves prototype methods. `export default
  class` does **not** work (its methods live on the prototype of *instances*)
  and fails cleanly with `ERR_CALL_TARGET_NOT_FOUND` — the code covering both
  "does not resolve" and "not callable".
- **Arguments cross as one V8 blob holding the array** (identity between
  arguments preserved — the `BridgeCall` convention), through the
  host-type-aware leg, so a real `Request` crosses in and a real `Response`
  crosses back. Args are host-authored (the trusted direction): no dedicated
  size limit, the frame read is capped by `memoryMb` exactly like bridge
  responses. The return value respects `maxExportBytes`.
- **A sync return value completes inside the start turn**; an async handler
  suspends on the same turn machinery as the module evaluation promise, so
  mid-request bridge calls work for free and turns track bridge round
  trips, not `await`s. Path resolution and the call run inside the CPU
  budget, under the run's guards.
- A throw inside the handler is `ERR_USER_CODE`, exactly like one-off run code.

This is a **capability, not a perf win** (recorded so it is not re-argued):
against the pull-over-the-bridge baseline a call frame saves ~2 % of a
request at every handler size measured. The warm-isolate roadmap (§13.2.1,
warm instances) later makes the same API fast without changing its shape.

`sandbox.readExports({ code })` rounds out the deploy path: load a module
once and read its declaration exports (IaC-style limits/connections), with
handler exports skipped and reported. It is API surface, not protocol —
internally it is a plain run, which the export-skip rule (§5.1) already turns
into a declaration reader; a warm-isolate implementation can slot in behind
the same signature later.

---

## 6. The wire and protocol

Length-prefixed binary frames over a Unix domain socket. The canonical
reference is `docs/protocol.md`; this section is the design summary.

Access control on that socket is the directory it lives in: an owner-only
(0700) one, shared by the sandboxes of one app or, where the app is not certain, a
fresh one per sandbox (§17). The socket is bound
inside it, so the kernel refuses any other local user at
`connect(2)` time. There is no application-level secret — a same-uid process
can reach the socket, but a same-uid process can equally read this process's
memory, so a token would add nothing. This is the same model workerd,
postgres and ssh-agent use: the filesystem is the ACL.

### 6.1 Frame format

```
┌─────────────────────┬──────────────────┬─────────────────────────┐
│  length  (4 bytes)  │  type  (1 byte)  │  payload  (N bytes)     │
│  uint32 big-endian  │  see tables      │  message-specific       │
└─────────────────────┴──────────────────┴─────────────────────────┘
```

`length` covers `type + payload` — so `length = 1` means type byte only,
no payload.

### 6.2 Message types

Direction is always known from context (each side knows whether it is
reading TS-sent or Rust-sent frames), so type bytes are scoped per
direction. Both tables start at `0x01`.

**TS → Rust**

| Byte   | Name             | Purpose                                                                |
| ------ | ---------------- | ---------------------------------------------------------------------- |
| `0x01` | `Authenticate`   | First message on connect: version, peer role + V8 format probe          |
| `0x02` | `Run`            | Start a sandboxed execution in a fresh isolate                         |
| `0x03` | `Precompile`     | Store prefix code under a `PrefixId` (nothing is evaluated, §16.4)      |
| `0x04` | `PrefixRun`      | Execute against a prepared prefix (served by a warm instance, §13.2.1) |
| `0x05` | `DisposePrefix`  | Give up a stored prefix; the last hold drops it and its instances      |
| `0x06` | `BridgeResponse` | Reply to a `BridgeCall` from Rust                                      |
| `0x07` | `Terminate`      | Abort a run — soft (turn-boundary abandon) or hard (mid-turn kill) by mode byte; Rust replies with an `ERR_ABORTED` result (§14.7) |
| `0x08` | `Stats`          | Ask for a registry snapshot (empty payload)                            |
| `0x0D` | `Close`          | Orderly close of the connection (empty payload; no reply)              |
| `0x0E` | `ListPrefixes`   | Ask which prefixes the child holds; supervisor role only               |
| `0x0F` | `Drain`          | Take no new runs and exit once idle; supervisor role only, answered drained or busy; a Node peer is refused |
| `0x10` | `Revoke`         | Drop a prefix if it holds this hash; supervisor role only, no reply    |
| `0x11` | `Grant`          | The memory ceiling and its lease (§17); supervisor role only, no reply |
| `0x12` | `Piece`          | One piece of a large run message (§6.4); empty: the message is dropped |
| `0x13` | `Shed`           | Free this much by dropping idle instances (§17); supervisor role only, no reply |

`0x09`–`0x0C` are the streaming frames (`docs/protocol.md` §2.1). Next free
TS → Rust byte: `0x14`.

**Rust → TS**

| Byte   | Name               | Purpose                                                |
| ------ | ------------------ | ------------------------------------------------------ |
| `0x01` | `BridgeCall`       | Sandbox called `fetch` or a host-module function       |
| `0x02` | `Result`           | Final result for a run (always sent exactly once)      |
| `0x03` | `PrecompileResult` | Outcome of a `Precompile` (ok or error)                |
| `0x04` | `Log`              | Internal runtime diagnostics                           |
| `0x05` | `Hello`            | Handshake answer: status, the child's id, kind and key + V8 format probe |
| `0x06` | `StatsResult`      | The registry snapshot answering a `Stats` request      |
| `0x0C` | `DisposePrefixResult` | A `DisposePrefix` is done: the prefix is dropped    |
| `0x0D` | `ListPrefixesResult` | The held prefixes (id, hash, state, cap), or a refusal |
| `0x0E` | `StatsPush`        | Every tick, to supervisor peers only: memory, isolates, runs, the idle time, and the loop threads in a turn with their ages |
| `0x0F` | `DrainResult`      | Answer to `Drain`: drained, busy, or refused                           |
| `0x10` | `Started`          | A run's code is about to run (§5.2)                    |
| `0x11` | `Piece`            | One piece of a large run message (§6.4)                |
| `0x12` | `SlotLimit`        | How many runs this sandbox may have in flight (§6.4.2) |

`0x07`–`0x0B` are `RunComplete` and the streaming frames (`docs/protocol.md`
§2.2). Next free Rust → TS byte: `0x13`.

There is **no `StdioChunk` frame**: `console.*` output is buffered in the
runtime and rides inside the `Result` frame, so a run's stdout/stderr arrive
with its outcome rather than eagerly.

### 6.3 Payload encoding

Structured data (arguments, results, exports) uses V8 serialization blobs
(`docs/protocol.md` §4). Plain UTF-8 for captured stdout/stderr lines and log
strings.

### 6.4 Session lifecycle and concurrency

The `Runtime` admits runs through a **slot pool** and serves them over
**shared, lazily opened connections** to the Rust process — two separate
concerns. A slot is a pure admission ticket, and callers beyond the
current number queue FIFO. How many exist is the runtime's decision, not a
configured constant — see §6.4.1; `maxConcurrentRuns` pins it instead. Connections multiplex runs by
run id: each carries several concurrent runs (an internal per-connection
cap bounds how many, which also bounds the blast radius of a
connection-level failure), one more is opened only when every open
connection is at the cap, a surplus one is closed once it has carried
nothing for 30 s (one is always kept; `dispose()` closes them all), and a
broken one is dropped so the next run opens a replacement. An orderly close
(the idle reap, `dispose()`) sends a `Close` frame first; a broken
connection is torn down without one, so the runtime can tell the two apart
and log only the second. Grace-phase
(`waitUntil`) runs do not count against the cap — their frames ride an
existing connection, and counting them would open connections (two runtime
threads each) for epilogue traffic. When a connection ends, its runs end with
it: one between two turns at once, and one inside a turn after 50 ms more of CPU
time, as by a hard abort (§14.7), so that a short turn resets no warm instance
that others use. Members take turns between turns, never inside one: a turn that
computes long holds its core for everybody up to its CPU limit. A run whose
connection ends before its own code has started, also during the first evaluation of
its prefix, never starts it; the evaluation goes on to its own limit, since it
belongs to the instance.

```
Runtime (TypeScript)
  slot pool (admission, the runtime's allowance) ──▶ connection registry
      connection ──UDS──▶  Rust process     (≤ cap runs multiplexed,
      connection ──UDS──▶  same process,     routed by run id)
      ...opened when all are at the cap; count ≈ foreground concurrency / cap
```

A large message does not hold up the other runs on its connection: a run
message over 64 KiB travels in pieces of at most 64 KiB, and other runs'
messages go in between (`docs/protocol.md` §5.14). Only its own run's later
messages wait for it. Messages in pieces take turns, and those under way in
one direction add up to at most 64 MiB, the size of the largest single
message, so interleaving does not raise what a connection can make the child
hold. A large message that waits for room there starts before every later one
that needs room. The child holds memory only for bytes that arrived. A run
that is still arriving counts as running: a `Drain` answers `busy`.
`Precompile` is not split, but a large one counts in the 64 MiB. In the
child's outbound queue (16 MiB) the oldest message under way in pieces is not
counted, as a frame being written never was, so a small message beside one
large value does not wait for room. Large messages enter that queue in the
order they came, the first one also while small ones wait in it. The values
under way, a large whole frame being written and the queue add up to at most
128 MiB, `Started` messages of a few bytes aside.

When `prefix.call()` or `sandbox.run()` is called:

1. Take a run slot (or queue FIFO if `maxConcurrentRuns` are executing —
   the caller's `AbortSignal` is honoured while queued).
2. Pick a shared connection below the run cap, or open one; send `Run`
   (one-off) or `PrefixRun` (prepared prefix) on it.
3. The connection's frame router delivers `BridgeCall` / stream frames to
   the run they name and settles the run at its `Result` — every frame in
   both directions leads with the run id.
4. Resolve the caller's Promise and release the slot at the `Result`. A run
   with pending `waitUntil` work holds no slot during its grace phase: the
   grace frames ride the shared connection, routed by run id, until its
   `RunComplete`.

This means five agents calling `prefix.call()` simultaneously each get
their own run slot; each run joins a warm instance with room or starts
another, as the registry decides (§13.2.1). Runs take turns on the core
loops: up to one turn per core executes at once, and a run that awaits
frees its core. A long synchronous turn holds its core until it ends, so
with few cores a later call can wait for its first turn.

`maxConcurrentRuns` in `SandboxOptions` **pins** admission; left unset, the
number follows the workload (§6.4.1). Additional callers queue behind it
(backpressure). Enforcement is the host's alone: the Rust process decides
the number but never rejects on it, and accepts every connection it is
given. One-off runs and warm instances take turns on the core loops
below. The runtime bounds *memory*, not connection count —
see §13.2.1. Outside the pool the host
keeps one dedicated control connection for `Stats`, so a snapshot answers
while every run slot is busy; `stats()` reports the host-side connection
count as `openConnections` and the live admission number as `slotLimit`.
Those two, `activeRuns` and `queueDepth` are the numbers of the sandbox object
that asks. All others (warm and idle instances, idle memory, budget, RSS,
admission line, pressure, prefixes) are the whole process's, also when other
sandbox objects use it. The runtime counts `activeRuns` per member, over all
its connections and with runs that only have `waitUntil` work left.

**Core loops.** One-off runs and warm instances share one thread per core
(the same quota-aware count the allowance seed uses) and one ready queue, as
in workerd: any free loop thread takes the next ready one-off or instance,
locks its isolate (V8's `Locker`) and runs one turn until the run awaits.
If work is already waiting it goes straight back on the queue; otherwise it
parks until a host message, a timer, a deadline, an abort or a closed
connection wakes it. Every waiting turn stands in the line of its member
(§11.3), served by the arrival of what it serves: a new run at submit, a
reply or abort when it came, a timer at its deadline. The members take turns:
a free thread takes the first turn of the waiting member served least
recently. A member that was idle is next in turn, but saves up nothing; with one
member the line is plain arrival order. A turn counts as one however long it
is: a long CPU run keeps
its thread until it ends or hits its CPU limit; there is no time-slicing.

A warm instance can hold messages and timers of several members. It stands
in the line of each member something in it waits for, and leaves them all
when one of them is served: that turn serves this member alone, its oldest
message and its deadlines due before that. So a member gets neither more nor
fewer turns by sharing an instance, and waits behind another member's calls
on it for at most the turn that is running.

The wait before a run's first turn is in none of the three clocks (§4.1).
Every fresh run holds a place until its first turn begins: a one-off, and a
prefix call that spawns, joins or reuses an instance. Runs coming back
from a wait hold none. A member's next fresh run is refused with
`ERR_CAPACITY_CPU` once the cap of places is taken (1,024 by default;
`EngineOptions::max_waiting`, the child flag `--max-waiting`, set once at
start), once the places still free are kept for other members, or once its
own oldest waiting turn, of any kind, has waited over 20 ms; other members'
old turns do not count. The message says which. Half of the places are split
evenly among the connected members, at least one each. A member below its
share gets any free place. Above it, a member gets one only if the places
free after that cover what the other members have not used of their shares;
one member alone can take them all. The frontend tells the engine which
members are connected (`Engine::add_member`, `drop_member`); another caller,
such as a supervisor's connection, counts while it has something waiting. Every fresh run meets this CPU line first,
then the memory lines (§13.2.1), then the embedder's own check
(`EngineOptions::admission`, below); the first that refuses answers. Nothing
ran; the caller may retry later.

The embedder's check is a core trait, `Admission`, asked for every fresh run
once the engine's own lines passed. It sees an `Ask`: the kind (`OneOff`,
`Spawn`, `Join`, `Reuse`), the cap of the isolate the run would start or of
the instance it would join, and `starting_bytes`, the caps of isolates this
engine admitted that are still starting. Those are not fully in the child's
RSS yet, so parallel admissions would otherwise all spend the same room. A
one-off's cap counts until its first turn ends, a new instance's until its
isolate is created and its prefix evaluated, or until either ends without
one. The count is conservative: an isolate in that window may already show
in RSS too. With a check installed, an instance whose calls all ended before
one created its isolate is dropped, not pooled. The check runs under the
warm registry's lock, so it must not block or call into the engine. A refused further spawn joins an existing
instance instead, asked again as a join, as a memory refusal does. No check is installed by
default; the server installs one that refuses nothing until a supervisor sends
a memory ceiling (§17). A call queued on a busy or parked warm instance
keeps its place until its turn, so a stalled instance's queue counts against
the cap for every prefix. An abort or a lost connection does not wait for
a core: a queued or parked run leaves the queue at once, frees its place and
answers `ERR_ABORTED`, as does a warm call queued or parked on its instance,
once that instance's current turn, if any, ends (0.x waited for a permit; a
run in grace still takes a turn). A one-off that already had an isolate keeps its
memory reservation until a core tears that isolate down. A parked run whose
wall limit passed during the wait answers `ERR_WALL_TIMEOUT` instead, unless
a timer or message came due first: then it answers the abort's own error,
its wall counted to that item.

A run whose `Started` message (§5.2) queues behind other output of a slow
host is set aside: it leaves its core, is no turn, and has its first turn once
the message is out. Until then it keeps its place and its memory; a one-off
takes its place back when it is set aside, so the count can pass the cap by
one per core. Compiling may happen again then. Its limits start with its code; the wait has no limit
of its own while the host keeps reading. Only an abort, a lost connection or
the end of its instance ends it; a default `dispose()`, a revoke or a drain
does not.

A run that had to queue reports the wait on its own result as
`queueWaitMs`; a run admitted straight away carries no such field, and the
immediate path reads no clock. The wait happens before the frame is sent,
so it is outside `durationMs` and the two budgets inside it (§4.1) — it is
the number that separates "the code got slower" from "admission is full".

#### 6.4.1 The concurrency number is derived, not configured

One number cannot suit every workload. A run that waits 200 ms on an
upstream call and burns 0.05 ms of CPU wants thousands in flight; a run
that holds a core for 3 ms wants a handful. Measured across 47 throughput
curves, one slot per core delivers ~3 % of the throughput the same container can
reach, and a hand-set number is only right for the workload it was set for.

So the runtime derives it from the work it is actually serving:

```
slots = 5 × cores × wall^0.7 ÷ cpu^1.2
```

`wall` and `cpu` are per-run milliseconds the runtime already measures.
Longer runs need more slots; CPU-hungry runs need fewer. Nothing classifies
the workload — a synchronous transform, a 1 ms database lookup and a 300 ms
HTTP call all fall out of the same expression. The exponents are fitted,
not derived: plain Little's law (`cores × wall ÷ cpu`) overshoots short
runs badly enough to cost a sixth of the achievable throughput.

**Inputs are uncontended minima, not averages.** Both times inflate under
load, and the formula multiplies by one and divides by the other — fed
loaded readings it would ask for more slots and inflate them further. Each
prefix keeps a decaying minimum of each (`warm.rs`), which is that run's
shape with nothing in the way. Prefixes fold into one shape by
arrival-weighted mean, so the busiest decides most of the number; a mixed
workload therefore lands between what its halves would each ask for, which
is a known compromise (#142).

**Recomputed after completions 1, 2, 4, 8 and 16, then every 32, not on a
timer.** New information *is* a completed run, so the number tracks fast under
load and costs nothing idle, where a stale figure cannot hurt because nothing
is arriving to spend it. The early recomputes let a fresh runtime leave its
cold-start value within a few runs; before completion 32 one recompute may
grow the number to at most 50x the larger of the current number and the core
count, while shrinking is never capped.

**The runtime grants, the host enforces.** While one sandbox object uses the
process, every `Result` frame carries the current number, so the host is at
most one run behind for four bytes on a frame it already reads — no poll, no
second channel. It is an allowance the
host holds, not tickets it spends: the host admits while its in-flight
count is below the number, and a completing run frees its own share with no
message. Enforcement stays host-side because that is the last point where
saying "not yet" is free — nothing serialized, no connection held, and
cancelling is dropping an entry from an array. Several sandbox objects on one
process each enforce their own part of the number (§6.4.2).

**Shrinking never interrupts a run.** Runs already executing finish; each
completion walks the in-flight count down towards the new number instead of
handing its slot to a waiter, and the queue resumes once it arrives.

The queue bound is deliberately *not* a multiple of this number. A shed
threshold that moved with it would tighten exactly when load rises, so
`maxQueuedRuns` defaults to a flat 10 000 — a memory bound, above the ~8 k
concurrent runs one host process was measured to sustain.

`BridgeCall` / `BridgeResponse` pairs are sequential **within a single
run** in v1: Rust sends one `BridgeCall`, waits for `BridgeResponse`,
then continues. No intra-run multiplexing. This is fine because the
bridge is fast (~30–100µs) and in-isolate JS is blocked during the
wait anyway.

#### 6.4.2 Several members split the number

The number is one for the process, however many members (§11.3) use it. Each
member without a pin gets a part, worked out in `crates/server/src/shares.rs`
from what every member had in flight at most in the last 0.5 to 1 s, its peak:

- What pinned members (`maxConcurrentRuns`) had in flight is taken off first.
  Their own number is used as it is and never lowered, also when all together
  are more than the total.
- A member that ran something gets what the others leave. Each of them keeps
  its peak, but never more than an even part, so two that flood get half each.
- A member that ran nothing gets the even part, so it can start at once.
- Nobody gets less than one place.

With one member there is no split: it reads the number off its `Result`s, no
other frame is sent, and a run costs it a few atomic operations more. With
several, a `Result` carries 0 and the runtime sends `SlotLimit` (docs/protocol.md
§5.17) on one connection of the member, so an idle member hears of a change
too and an older number cannot overtake a newer one. A new member starts with
one run per core, like every sandbox, until its first `SlotLimit`, which
follows the handshake.

A thread that exists only while there are several members works out the parts,
every 100 ms while something runs and at once when a member joins, leaves or
starts its first run after a pause. It counts the peak and not the moment
because short runs come and go thousands of times a second while their peak
stays; for the same reason a change of less than an eighth of the last number,
rounded down, is not sent. A
member gets at most one message per look, and looks are at least 10 ms apart.
The message goes to the connection's writer thread, so a member that does not
read holds up neither the others nor the engine.

**Promised:** every member can always run something; a member that runs more
than its even part is told a lower number about 100 ms after another starts to
need places, unless the change is one of the small ones that are not sent; what a member no longer uses goes to the others after about a
second, and at once when its last connection ends. **Not promised:** that the
runs of all members never exceed the total. A lower number ends no run, so
long runs keep their places until they end, and each part assumes that the
others stay as they are: members that grow at the same moment, a new one and
pinned ones can exceed the total together. The memory lines (§13.2.1) and the
places for waiting runs hold regardless.

---

## 7. Non-goals and known limitations

Documented up front so we don't drift into rebuilding secure-exec:

1. **No `node:*` builtins** (one exception). If a user does
   `import fs from "node:fs"`, it fails with `ERR_MODULE_NOT_FOUND` unless the host
   explicitly provided it via `imports`. The host can ship a curated
   `node:fs` if they want; the runtime won't. The sole runtime-provided
   `node:*` module is `node:async_hooks`, which exposes a minimal
   `AsyncLocalStorage`. See §16. A host-declared
   import of the same specifier takes precedence over the built-in.

2. **No callbacks across the boundary.** No host-shipped callbacks, no
   event listeners on host objects, no `array.forEach` style host
   callbacks. Pure data in, pure data out. (The native `setTimeout` global
   is not a counterexample: its callback never crosses the boundary — see
   item 8. Future tier-2 may add a callback handle table. Not v1.)

3. **Streaming, both directions (#96 inbound, #128 outbound).** Host →
   sandbox: a `Request`/`Response` body that outgrows a 64 KiB probe crosses
   as a stream handle pumped under credit-based flow control
   (`docs/protocol.md` §5.5); the sandbox reads it through `.body` or the
   body helpers. Small bodies keep the buffered path, and data globals stay
   buffered (their values replay per instance). Sandbox → host: a session
   call's RESULT may carry a `Response`/`Request` whose body streams — a
   hydrated inbound stream passed through (`new Response(request.body)`,
   the workerd proxy pattern) or an async iterable of `Uint8Array`/string
   chunks; the host receives a real `ReadableStream` and its reads drive
   the guest's production (roles mirrored, same constants). The run
   succeeds at its Result; body failures are stream events. Streams on any
   other leg (exports, bridge arguments) are refused with an actionable
   error. Cancellation is web-streams-faithful (guest `cancel`/generator
   `finally` runs, one budgeted turn, never taints); an outbound stream
   with no host read or cancel for 10 s is dropped (the consumer is
   in-process JS — no socket errors on abandonment). `clone()` tees a streamed body per the fetch spec
   (the slower branch's backlog lives in the guest heap, which the isolate
   memory cap bounds), and reading through `.body` marks `bodyUsed`,
   matching Node. Total body size on streaming legs is bounded by flow
   control plus the guest heap cap rather than the 16 MiB buffered-path
   cap; outbound bodies have no total-size cap at all (the consumer holds
   the tap). Pass-through relays host→child→host.

4. **No `eval` / `new Function` in run code.** Code generation from strings
   is a `prepare()`-time capability: it is allowed while prepared setup code
   evaluates (whose output is reproducible from the stored source — the
   zod-style compile-fast-paths-at-setup pattern works there), and disabled
   the moment per-run code starts, on one-off runs and warm instances alike.
   Run code calling `eval` or `new Function` gets a catchable `EvalError` at
   the call site; the run itself continues. Same line workerd draws between
   startup and run time, for the same reason: everything that executes per
   run should be code the host actually handed over, not strings assembled
   from per-run input. There is no override.

5. **No WebAssembly — for now.** The `WebAssembly` global is deleted from
   every context at boot (`webtypes::delete_removed_globals`, alongside
   `SharedArrayBuffer`), so guest
   code sees `typeof WebAssembly === 'undefined'` and feature-detects like
   a browser without wasm. Deleting the global — not just denying codegen —
   also closes the `WebAssembly.Memory({ shared: true })` constructor, which
   mints a real `SharedArrayBuffer` that the `SharedArrayBuffer` deletion
   alone cannot reach. Underneath,
   `set_allow_wasm_code_generation_callback(_ => false)` denies compilation
   isolate-wide as defense in depth (denial surfaces as a catchable
   `WebAssembly.CompileError`: "Wasm code generation disallowed by
   embedder"). Reintroducing wasm as a supported capability is planned for
   a later phase (#122).

6. **No shared state between runs — as a contract.** One-off `sandbox.run()`
   is always a fresh `v8::Context`, and no run may *depend* on state left by
   another. Prefix runs are served by warm instances, so state can in fact
   survive between calls on one instance as a cache that may vanish at any
   moment; the contract, the per-instance turn loop (several runs in flight,
   one turn at a time, per-run state separation), and the supported
   lazy-init pattern are §13.2.1.

7. **No filesystem.** No FS module is provided. If host code wants to expose
   read-only files, it does so via a custom import.

8. **Timers are native and virtualized; no `setInterval`.** `setTimeout`
   and `clearTimeout` are runtime globals implemented entirely inside the
   instance loop (a per-run ordered timer set feeding the loop's deadline
   arithmetic — no bridge, no IPC, no thread per timer). Semantics:
   ids are per-run numbers; `clearTimeout` can only reach the calling
   run's own timers; extra `setTimeout(fn, ms, ...args)` arguments are
   passed through; a non-function callback throws `TypeError` (no
   string-eval form); NaN/negative delays fire immediately; equal
   deadlines fire in creation order; at most 10 000 timers may be pending
   per run (their bookkeeping lives outside the isolate heap, so the cap —
   workerd's number — bounds what `memoryMb` cannot see). A sleep costs no
   CPU budget but counts against the wall budget, so `setTimeout(f, 1e9)`
   dies as `ERR_WALL_TIMEOUT`. Timers work during the `waitUntil` grace
   phase and `graceMs` caps them. A run that settles with timers pending
   drops them — they never fire into a later run. At prefix top level
   `setTimeout` throws a catchable error (no loop exists while a prefix
   evaluates; workerd rejects the analogous case the same way); functions the
   prefix *defines* may use it freely when called from run code. The
   clock interaction is deliberate (limitation 11): delays are scheduled
   from the frozen clock and a firing timer advances the clock to exactly
   its scheduled time, so `Date.now()` across `await sleep(500)` moves by
   exactly 500 — never by real elapsed wall time. `setInterval` is **not
   deferred — it is incoherent** for run-scoped code (an interval never
   settles, so it either does nothing or runs until the wall kills it)
   and will not be added.

9. **Functions on host-import return values are stripped.** If
   `imports["foo"].bar()` returns `{ data: 1, fn: () => {} }`, the sandbox
   sees `{ data: 1 }`. Same rule as exports.

10. **Identity is not preserved across the boundary.** Not relevant in v1
    because nothing crosses by reference; flagged here for future tiers.

11. **The clock is frozen while sandbox code executes.** `Date.now()`,
    no-arg `new Date()` / `Date()`, no-arg `Intl.DateTimeFormat`
    `format()`/`formatToParts()`, and `Temporal.Now.*` are V8's unmodified
    builtins; what is frozen is the wall clock V8 itself reads from its
    platform (`clock_platform.cc` overrides `CurrentClockTimeMillis`, the
    one entry point behind all of them, the workerd model). The per-isolate
    value advances — monotone, whole milliseconds — only
    when the runtime regains control at an event: run entry, each bridge
    response, each stream frame (all to real wall time), and each native
    timer fire (to the timer's *scheduled* time only — item 8 — so a
    `setTimeout(0)` probe after a CPU burn reads back nothing). Sandbox
    code can never observe its own elapsed execution time (§1.2 explains
    why). Consequences:
    `SharedArrayBuffer` is removed from the global (a shared counter is the
    canonical replacement timer; browsers hide it the same way outside
    cross-origin isolation), `Atomics.wait` throws (blocking sleep;
    `Atomics` itself stays, matching browsers and Node), and `performance`
    remains absent. Formatting an *explicit* date and all other
    `Date`/`Temporal` computation is untouched.

12. **No dynamic `import()`.** Every module a run uses is declared up
    front in `imports` and linked before any code runs. Calling `import()`
    ends the whole run with `ERR_IMPORT` (`dynamic import() is not
    supported: '<specifier>'`) through the same termination path as the
    CPU/wall/memory guards: the reason is recorded, then execution is
    terminated inside the call, so no `try`/`catch` or `.catch()` sees it.
    It applies wherever sandbox code runs, prefix included (`prepare()`
    rejects), and like any mid-turn kill it taints a warm instance;
    co-resident runs fail with `ERR_INSTANCE_RESET`, cause `unsupported`.
    An `import()` whose arguments fail V8's own checks (`import('x', 5)`,
    a throwing `toString`) rejects catchably first and loads nothing.

---

## 8. Project layout

Monorepo with pnpm workspaces:

```
iso4/
  DESIGN.md                         ← this file (the design contract)
  docs/protocol.md                  ← the canonical wire reference
  pnpm-workspace.yaml
  packages/
    iso4-sandbox/                   ← @iso4/sandbox — createSandbox, prepare, run
      src/types.ts                  ← canonical API shapes for @iso4/sandbox
      src/utils.ts                  ← @iso4/sandbox/utils — name rules, no client code
    iso4-fetch/                     ← @iso4/fetch — hardened fetch helpers
    iso4-v8-darwin-arm64/           ← @iso4/v8-darwin-arm64 — native Rust binary
    iso4-v8-linux-arm64-gnu/        ← (one package per supported platform;
    iso4-v8-linux-x64-gnu/             binaries are built in CI, not committed)
    iso4-fs/, iso4-crypto/          ← (future) node:* stub factories
  crates/
    Cargo.toml                      ← workspace root; [patch.crates-io] v8 lives here
    rust-toolchain.toml
    vendor/v8/                      ← gitignored, unpacked by scripts/prepare-v8.ts
    patches/                        ← patches applied to the vendored v8 crate
    types/                          ← iso4-types (lib): plain shared types, no V8, no sockets
    core/                           ← iso4-core (lib): the engine
      build.rs                      ← snapshot + clock_platform.cc + oom_handler.cc, core modules only
      src/
        v8/                         ← the engine core: run loop, instance loop, isolates, run table, exceptions, bridge, console, timers, guard
    wire/                           ← iso4-wire (lib, no V8, no sockets): the child's frame codec
    server/                         ← iso4-server (bin iso4-v8): socket frontend for Node
      src/
    pool/                           ← iso4-pool (lib and bin iso4-supervisor, no V8): the pool supervisor (§17)
  scripts/
    prepare-v8.ts                   ← unpacks + patches the v8 crate into crates/vendor
    build-native.ts                 ← cargo build + copy both programs into the platform package
```

Dependency direction: `server` depends on `core`, `wire` and `types`; `core`
depends on `types`; `wire` depends on `types`; `types` depends on nothing in
the repository; `pool` depends on `wire` and `types`, never on `core`. What each crate owns:

- `iso4-core` owns isolates, limits, the turn loop, the warm registry, the
  prefix store, web globals, console, the value codec, the memory meter, the
  policy functions and the startup snapshot. It encodes no frame and owns
  no socket.
- `iso4-types` owns the plain shared types: limits, prefix spec, bridge
  targets, error payloads. No V8, no sockets.
- `iso4-wire` owns the child's frame bytes: the envelope, the message types,
  the handshake and every payload that needs no V8. No V8, no sockets, so a
  process without V8 can speak the child wire.
- `iso4-server` owns the Unix socket, the handshake, the per-connection
  demux and writer, and the encoders that take engine types.
- `iso4-pool` owns the pool supervisor: its children, their records on disk
  and the program that tells the sandboxes of an app about their child (§17). It never links V8.
- The bridge is the `HostLink` trait (`core/src/link.rs`); frontends decide
  who answers a call.

---

## 9. Phased build plan

Reordered so the prefix mechanism lands early — it's the feature most users
will rely on and shapes the IPC protocol. (It shipped as V8 startup
snapshots and was later replaced by per-run prefix evaluation, §11.6, then by
warm instances, §13.2.1; the phase order is unchanged.)

| Phase  | Scope                                                                                                                                     | Deliverable                                                                |
| ------ | ----------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------- |
| 0 ✅   | This doc + `packages/iso4-sandbox/src/types.ts` + `packages/iso4-sandbox/src/types.ts` + workspace scaffolding                            | API committed before code                                                  |
| 1 ✅   | Rust binary: spawn, UDS, single run, heap limit, CPU timeout (wall-clock), ESM compile + evaluate, captured console, export serialization | `runtime.run({ code, limits })` works end-to-end with no imports, no fetch |
| 2 ✅   | Precompile + `PrecompiledPrefix.run()` (originally via V8 startup snapshots; mechanism replaced by per-run prefix evaluation — §11.6)                                                                           | The canonical AI-agent prefix/postfix loop works                           |
| 3 ✅   | CPU budget enter/leave bracketing (async time exclusion)                                                                                  | Tight loops killed quickly; `await fetch` doesn't burn budget              |
| 4 ✅   | Generic host-bridge dispatch for globals (string / function / shimmed); `fetch` is just one allowed name on this path                     | Hosts can expose any allowlisted global; `fetch` works as a regular global |
| 5 ✅   | `@iso4/fetch` package: `createSafeFetch` with allowlist, DNS pin, private-IP blocking, no-auto-redirect                                   | Hardened default users can opt into in two lines                           |
| 6 ✅   | Imports: source modules (Flavor B); host-supplied ESM strings compiled per fresh context; only the prefix module has a code cache (§11.2).   | `import { add } from "lib:math"` works when the host declares the source     |
| 7 ✅   | Imports: host modules — host provides a JS object; the shape crosses the wire as plain data and the Rust runtime builds the module natively (data leaves via the value codec, function leaves as trampolines dispatching `BridgeCall { targetKind: 1 }` with runtime-resolved names). Nested mixed objects supported via recursive walker. See §4.3. | `import { search } from "host:tools"` works for nested mixed data/function shapes (up to 64 levels); bridge records report `host:tools.search` with no client-side name resolution |
| 8 ✅   | Custom `ArrayBuffer` allocator, near-heap-limit graceful kill, hard wall-clock guard separate from CPU budget                             | Memory and time limits are tight under adversarial input                   |
| 9 ✅   | Resident warm instances per prefix — registry, taint-and-evict, memory budget, eviction scoring (shipped as always-on, not behind an option — §13.2.1) | Sub-ms warm calls for high-throughput workloads                            |
| 10    | Polish: error types, integration tests, READMEs, examples                                                                                 | Shippable v1                                                               |
| 11    | **Sync bridge calls.** Per-leaf sync tag on the wire shape; the runtime builds a sync trampoline (`__iso4_call_sync`, blocks the isolate on UDS read) instead of the async one. Leaf classification + the opt-in-vs-auto policy question are covered in the §4.3 "sync function leaves" note. CPU budget bracketed; wall guard preempts via `terminate_execution`. | `import { readFileSync } from "host:fs"` works without `await`. Foundational for a future node-compat layer. |
| 12    | ~~Native host-module binding.~~ Superseded: host modules already cross as data and are built natively by the runtime, which owns the handle table and emits `BridgeCall { targetKind: 1 }` with resolved names. Full synthetic modules remain deliberately unused (native evaluation-steps pointers would need external-reference bookkeeping to survive prefix snapshots). | — |
| 13    | **Callable handles for return values.** Functions crossing back from a bridge call get a per-run integer ID; sandbox invokes via `BridgeCall { targetKind: 2 }`. Host-side handle registry, GC on run end. | `await fetch().then(r => r.json())`, `cursor.next()`, any host-returned method callable from sandbox. |

Each phase is independently shippable. Phases 11–13 are post-v1; nothing
in Phases 1–10 needs to know about them.

### 9.1 One execution model, one backend

`@iso4/sandbox` has one execution model and one backend:

- **One execution model.** Independent runs against a prepared prefix
  (`prefix.call()`) plus one-off `sandbox.run()`. Warm instances are a
  transparent cache (§13.2.1), not a second model: there is no session
  handle and no host-visible isolate lifetime.
- **Two processes only.** There is no `SandboxOptions.backend` flag. The
  child process is what isolates a crash: a V8 bug, an out-of-memory abort
  or a stack overflow ends the child, not Node (§2.1). An in-process
  backend could not use `rusty_v8`, whose `v8::V8::initialize_platform()`
  is process-global and already done by Node; it would need a separate
  C++ embedding against Node's V8.
- **No per-row session API.** Every call pays at least one socket round trip plus
  value serialization each way. A workload that needs calls far below that
  floor, or buffers shared with the host without a copy, needs an
  in-process design, which this package does not offer.

---

## 10. Open questions

To be resolved as we build, not blocking the start:

- **Single-isolate-per-process or multi-isolate?** Resolved: **multi-isolate
  from the start**. The Runtime admits runs through a slot pool over
  lazily opened UDS connections; in the Rust process one-offs take turns on
  `cores` loop threads, as do warm instances, one turn at a time each. Admission = `maxConcurrentRuns` (default: CPU
  count). This is required for MCP multi-agent parallelism.

- ~~**How aggressive should the export validator be?**~~ **Resolved and
  shipped**: neither answer won. A value that cannot cross — a
  function, a class, a Promise still pending — is **skipped, never fatal**:
  it is absent from `exports` and its name is listed in `skippedExports`, so
  `export default { fetch }` alongside plain declarations reads cleanly.
  What still fails a run: the size cap (`ERR_EXPORT_TOO_LARGE`), and a
  non-clonable value in a slot that has no "skip" option —
  `ERR_EXPORT_NOT_SERIALIZABLE` covers a `prefix.call()` return value or a
  bridge value.

- ~~**How exactly should logs/stdout/stderr be captured?**~~ **Resolved and
  shipped** (Phase 1): the runtime installs a `console` object built from
  native V8 callbacks — `log`/`debug`/`info` to stdout, `warn`/`error` to
  stderr — that appends formatted lines to per-run buffers. No inline JS
  prelude, and no eager `StdioChunk` frames: the buffers are **returned with
  the `Result`** frame, capped per stream by `limits.maxStdoutBytes` /
  `limits.maxStderrBytes`. Caps are per call, also on a warm instance.
  `console.*` written by *prefix* code is covered in §13.2.1.

- **Prefix store LRU cap.** Still open, still unimplemented: prepared
  prefixes (source, declared shape, and optional V8 code cache) live in
  the Rust process's memory. The code cache counts toward child RSS and
  stays with the stored prefix until disposal. A cap (sketched as 100
  prefixes, LRU evicted, configurable via
  `SandboxOptions.maxPrecompiledPrefixes`) would make evicted handles
  throw `ERR_PREFIX_DISPOSED` and force the host to re-prepare. Note that
  the *instances* of a prefix are already bounded by the memory mark
  (§13.2.1) — this question is about bounding the stored entries.

- **Mandate `createSafeFetch` or recommend it?** The core `iso4` package's
  `fetch` field accepts any `FetchHandler`. The library does mechanical
  hygiene (header/URL validation) at the bridge; the host author decides
  policy (allow/deny). `@iso4/fetch` ships hardened defaults but is opt-in.
  Documented strongly.

## 11. Performance and the prefix/call pattern

### 11.1 Why this matters

The canonical AI-agent loop is:

```
host  : prepare context + tools, plus the code that uses them   ← fixed across many runs
host  : call an export per request, get result
```

If every iteration of this loop pays a full V8 cold start (compile bridge
shims, set up globals, parse user code), the human-visible latency is
dominated by ~30–80 ms of V8 boot regardless of how short the call is.
For an interactive agent doing N tool calls per turn, that compounds badly.

### 11.2 What we do about it

`sandbox.prepare()` checks the declared shape host-side (names, import
shape, options) and stores the prefix source in the Rust process. It
evaluates nothing: there is no validation isolate (§16.4). A cold
`prefix.call()` boots a fresh isolate from the build-time startup
snapshot (§11.7), evaluates the prefix, then invokes the export. Authoring
the setup is paid once; runs pay only the evaluation, and a broken prefix
fails its first call.

That per-run evaluation is itself skipped whenever an idle warm
instance of the prefix is available: the flow below is what a **cold start**
costs, and §13.2.1 is what happens on reuse.

Flow:

```
  prepare(prefix)               call(export)          call(export)
       │                            │                      │
       ▼                            ▼                      ▼
  one-time:                    per run:               per run:
  - check names, import        - fresh isolate        - same
    shape, options (host)        (build-time snapshot)
  - store source +             - boot fixups (§11.7)
    declared shape             - evaluate prefix
                               - bind per-run globals
                                 & imports
                               - invoke the export
```

Steady-state cold start target (after the first call): **<5 ms** from
`prefix.call()` to user code executing, for typical (small) prefixes.
Cold-start cost grows with prefix size — a prefix that takes 20 ms to
evaluate costs 20 ms on every cold start. Heavy prefixes are the reason for
the resident-isolate model (§13.2.1), which pays that cost once per
instance instead of once per run.

**Code cache.** An untainted instance can write the cache after a call has
concluded and no run is live on that instance. The stored prefix keeps the
first cache written for its prefix module, which includes the handlers
V8 has compiled so far. Later cold starts of that prefix pass it back to
V8 for compilation. It lives and dies with the stored
entry, is never shared between prefixes, and never leaves the child: V8
checks a cache against its source by length only, so a cache is only ever
fed back with the exact bytes it was made from. A rejected cache falls back
to a normal compile. Source imports are not cached yet.

### 11.3 The prefix contract

A cold start evaluates the prefix into a fresh context, so what a call
sees is exactly what the prefix produces deterministically:

- **Provided by prefix evaluation (identical across runs, assuming the
  prefix is deterministic):**
  - All `globalThis` state the prefix sets up.
  - Declared value globals (string/data kinds) and shim wrappers, replayed
    from the stored defs before the prefix evaluates.
  - Source-module and host-module imports, rebuilt from the declared shape.
- **Bound per run:**
  - Bridge function stubs. While the prefix evaluates they are throwing
    placeholders; before each call the runtime overwrites the same
    names with live stubs bound to the run's link and handlers.
- **Constraints (identical to the snapshot era, by design):**
  - The prefix's evaluation promise must settle without host I/O. Top-level
    `await` is fine as long as nothing external is awaited: the runtime
    drains the microtask queue after evaluation (`await 1`,
    `await Promise.resolve(x)`, `await new Response(body).text()`, chained
    awaits all settle). A prefix that can never settle (e.g.
    `await new Promise(() => {})`) fails with `ERR_PREFIX_DID_NOT_SETTLE`;
    the checkpoint loop is bounded, so nothing hangs.
  - Prefix code cannot *call* the bridge. The bridge does not exist while a
    prefix evaluates; every declared bridge callable — bridge globals, shim
    globals, host-import functions — is a throwing placeholder at that
    stage: it exists (`typeof fetch` matches what run() code sees) and may
    be referenced, stashed, or closed over, but calling it fails with
    `ERR_PREFIX_BRIDGE_CALL`. Whether prefix-stage bridge calls ever become
    supported is a deliberate future decision; the error code is the gate.
  - `console.*` in prefix code works and is captured. The output of the
    evaluation that warms an instance is delivered once, on the result of
    the call that paid for the cold start (§13.2.1). The console *surface*
    is the same for prefix and run code (`docs/conformance.md`).
  - A nondeterministic prefix (`Math.random()`, `Date.now()`) produces
    per-run state that differs between runs — stored once, evaluated many
    times. This was impossible in the snapshot era and is permitted but not
    encouraged; determinism keeps runs reproducible.
  - Prefix evaluation runs under the fixed warm-up budget (§13.2.1), never
    the caller's limits. A prefix that loops fails the cold-starting run
    with `ERR_WARMUP_LIMIT`; `prepare()` never waits on it.
  - `prepare()` evaluates nothing, so every failure above — and a syntax
    error, a throwing top level, an unresolved import — is reported on the
    first run that cold-starts an instance, as that run's `{ ok: false }`
    result with the prefix's own code and `stage: 'prefix'` (§16.4). The
    runtime then remembers the prefix as broken: every later run on it is
    refused with the setup error `ERR_PREFIX_BROKEN`, whose `cause` is the
    stored failure, and no isolate boots for it.

**Code hash.** `prepare()` hashes the bundle: SHA-256, first 16 bytes, over
the code and filename, then the globals (data blobs included) and imports,
as encoded on the `Precompile` frame. Request id and limits are not in it.
The runtime recomputes it over the bytes it received (a mismatch is a
malformed frame, closing the connection) and stores it with the prefix.
Every `PrefixRun` carries it; a run whose id its sandbox does not hold, or
holds with another hash, fails with `ERR_PREFIX_UNKNOWN` (docs/protocol.md
§5.2). The runtime drops a sandbox's prefixes with its last connection, which can
happen just as a call opens a new one. So the host prepares the prefix again and
sends the call once more, if every connection may have ended since it was
prepared. Nothing ran, so nothing runs twice. A call with a streamed body is not
sent again, since its start may be read already.

**Prefix ids.** The host chooses the id: `prepare({ id, code })`, `id`
required, any well-formed string of 1 to 200 UTF-8 bytes (a `TypeError`
otherwise). The runtime generates none and never changes one; its log
lines print ids escaped, and the crash line names a prefix by a numeric
alias. Preparing an id the sandbox still holds, with the same hash and
the same heap lines, returns another handle to the same prefix and
compiles nothing. The client counts handles per id; each handle's
`dispose()` gives up one, and the last one sends `DisposePrefix` and
resolves when the runtime answers that the prefix is dropped. Before that,
`dispose({ mode })` ends the handle's own calls: those not sent yet
reject with `ERR_PREFIX_DISPOSED` (queued for a slot or a connection at
once, still serializing once the arguments have been read); those running
finish (`'graceful'`, the default) or get a hard `Terminate` like a fired
`hardAbortSignal` (`'abort'`), which also cuts the `waitUntil` work of
calls that already returned. A
later `dispose({ mode: 'abort' })` on a gracefully disposed handle still
aborts what runs. Node only; the wire is unchanged. A `prepare()`
of an id whose dispose is still unanswered waits for that answer first.
When the connection ends before the answer, the dispose is sent once more, if
the same process still runs; with the process the prefix is gone too. A
process that never got the prefix gets no dispose. A `Precompile` that still meets the old prefix is
answered by the held-id rules.
Warm instances are kept by the version's alias, not by id, so a run of a
reused id never joins an instance that evaluated the old code. Other
code or other heap lines under a held id throw the setup error
`ERR_PREFIX_ID_TAKEN`, whose message names which; the held prefix stays.
A held broken prefix prepared again with the same code and heap lines is
rebuilt instead: the runtime stores it afresh under a new alias, so a
failure that does not repeat clears (workerd likewise drops an aborted
worker and loads it afresh). A handle that saw the failure keeps its own
`'broken'` status.

**Versions and members.** One sandbox object is one **member** of the runtime:
it draws a random member number, and every connection sends it at the
handshake (docs/protocol.md §5.1). The runtime's store keeps versions, a
version being an id, a code hash and the resolved heap lines. Each member
holds at most one version per id, so the rules above are those inside one
sandbox. Members with the same version share it, its warm instances and its
code cache; members with other code or heap lines under one id each have
their own next to it. A run finds its version through its member. A broken
version is broken for all its holders, and a rebuild is for all of them. A
version goes with its last hold, and a member's holds go with its last
connection. The heap lines are not part of the hash: an unset `memoryMb` and
an explicit default give the same version.

When every connection to a process that still runs may have ended at some
moment, the client sends the code again before the next call. It does not while
the connection that it sent the code on is still open, whatever became of the
others. Sending it once too often changes nothing, unless another member saw the
prefix break: then it is evaluated once more. A prefix a handle saw break is not
sent again.

### 11.4 Rebinding rules

When `prefix.call()` provides `globals` or `imports`, the replacement
handlers stay on the TS side — bridge dispatch is name-addressed, so a
rebind just re-points the per-run dispatch entry (global name, or
host-import `specifier` + leaf path segments, §4.3). The client and then the Rust runtime
validate every rebound name/location against the shape declared at
`prepare()` (§5.2). Only function globals (plain, bridge or shim) and
host-module function leaves can be rebound, and only with a function; a
host module or object node takes only a plain object (`ERR_INVALID_REBIND`
otherwise). Each location is looked up in the declared shape before its
value is looked at, so an undeclared location is `ERR_UNDECLARED_BINDING`
and a frozen one `ERR_FROZEN_BINDING` whatever the value. Source modules, data leaves and data or
string globals are frozen at declaration (`ERR_FROZEN_BINDING`). A
`PrefixRun` that carries a value global (data, string or shim wrapper) is
refused by the runtime: `ERR_FROZEN_BINDING` for a declared data or string
name, `ERR_UNDECLARED_BINDING` otherwise.

If `prefix.call()` passes a name that wasn't declared at `prepare()`
time, `prefix.call()` rejects before anything runs with
`ERR_UNDECLARED_BINDING`. This is intentional:
we could silently install new globals into the run's context, but that
breaks the invariant that the declared prefix shape represents the full
sandbox surface the prefix was validated against. Better to be strict and
force the user to declare their surface up front.

If the prefix declared a global the run doesn't supply, the precompile-time
implementation is reused. This makes it easy to provide a default at
precompile time and override only when needed per run. A global that *is*
supplied but is not a function (the runtime shape TypeScript cannot catch —
e.g. a per-tenant handler that resolves to `undefined`) throws rather than
falling back to the default, so a rebind meant to narrow privilege cannot
silently reinstate the broader default. This matches the imports side, which
also rejects a non-function rebind.

### 11.5 Pool of pre-warmed isolates (phase 9 — shipped as warm instances)

Isolate boot + prefix evaluation costs low single-digit ms for typical
prefixes, which is plenty for interactive agents but not for sub-millisecond
or heavy-prefix workloads. The answer that shipped: a registry of
resident **warm instances** per prepared prefix — idle isolates with the
prefix already evaluated, taken by the next `PrefixRun` and skipping boot and
evaluation entirely.

It differs from the pool sketched here in two ways, both deliberate:
**no warm instance is pre-warmed** (an instance is created by the first call
that needs one, so no prefix isolate is paid for before it is used; the bare
keeper isolate in §11.6 is not a warm instance), and **there are no
pool knobs** — no size, no maximum, no eviction timeout, no
warmup-on-prepare. The only capacity knob is the memory budget, and
residency follows memory pressure rather than a configured count. The full
contract, threading, taint rules, and pressure model are §13.2.1.

### 11.6 Why there is no runtime snapshotting

Until 2026-08 the prefix mechanism was a **V8 startup snapshot** created at
`prepare()` time (`SnapshotCreator` + `create_blob`) and restored per run.
It was removed deliberately; do not reintroduce it without
reading this.

**What broke.** V8 14.x made two changes that are fatal to runtime snapshot
creation in a live multi-isolate process:

1. `create_blob` runs *read-only promotion*: it mutates and re-seals the
   read-only heap that is **shared process-wide across all isolates**. Two
   concurrent `prepare()` calls race on it and segfault the child
   (SIGSEGV/SIGBUS inside `ReadOnlyPromotion`/`ReadOnlySpace`).
2. `IsolateGroup::RemoveIsolate` **frees the shared read-only artifacts when
   the last live isolate dies** and rebuilds them on the next boot.
   Snapshots created before such a reset reference read-only pages that no
   longer exist afterwards (`Deserializer::ReadReadOnlyHeapRef` indexes out
   of bounds). Back then iso4 constantly crossed the zero-live-isolates
   boundary between runs, and **no locking could fix this one**: it is
   state loss, not a race. Verified empirically: fully serializing every
   isolate boot and `create_blob` still crashed 9/10 test runs.

**The old keeper.** A working mitigation existed: a global mutex for (1)
plus an immortal "keeper" isolate pinning the artifacts for (2), 10/10
green under stress. It papered over an unsupported usage rather than
fixing a bug on a supported path.

**The keeper today.** The keeper is back, for CPU only, not to make
snapshots safe. `Engine::start` creates one bare isolate (no context) on
its own parked thread `iso4-keeper`, before the handshake probe, and holds
it for the process's life. It keeps the shared read-only heap alive, so
one-off runs at concurrency 1 no longer rebuild it each time (V8 frees it
when the last isolate dies, `isolate-group.cc` `IsolateGroup::RemoveIsolate`).
It runs no JS, is not a warm instance and does not appear in `stats()`; its
pages (about 1.8 MB, macOS footprint) count in measured memory like any
other. On by default; `EngineOptions::keep_read_only_heap: false` turns it
off. Runtime snapshots stay removed.

**Upstream position.** V8's snapshot maintainers describe the supported workflow
as mksnapshot's: "a single snapshot of a well-known, simple heap state,
then throw the Isolate away" — anything beyond it will "soon run into
trouble", and multiple custom snapshots "have divergent read-only heaps,
violating an invariant" (v8-dev, threads on custom-snapshot checksum
failures and SnapshotCreator teardown). The field agrees: workerd and Deno
snapshot only at build time; Node's `--build-snapshot` is a one-shot
single-isolate process; isolated-vm shipped runtime snapshots and now warns
"you should not use this feature … increasingly unstable due to changes in
v8".

**Re-entry path.** V8 14.x introduced `IsolateGroup` internally — separate
groups own separate read-only heaps, which would legitimize per-snapshot
groups. If that (or an equivalent) becomes public embedder API and rusty_v8
exposes it, snapshots can return behind the unchanged `prepare()` API as a
pure optimization. Until then: prefix = stored source, re-evaluated per
run; heavy prefixes and sub-ms calls belong to the warm-isolate model
(the resident-instances work).

### 11.7 The build-time startup snapshot

The runtime surface (console, web types, `AsyncLocalStorage`, `waitUntil`,
timers) is installed once, by `build.rs`, into a snapshot embedded in the
binary (`crates/core/src/snapshot.rs`). Every isolate boots from it, so
no runtime JS is compiled or evaluated per isolate. This is the mksnapshot
workflow §11.6 calls supported: one snapshot, made in a separate process,
never at runtime.

Rules that follow from it:

- **Every isolate in the process boots from this snapshot**, tests included.
  Mixing it with V8's stock snapshot in one process corrupts the shared
  read-only heap.
- **Natives carry no per-instance state.** Each native callback is listed in
  the snapshot's external-references table; per-instance data (the run
  table) lives in an isolate slot set at boot.
- **Boot fixups** run on every context: the isolate gets its frozen clock
  (started at the wall clock), and `SharedArrayBuffer`/`WebAssembly` are
  deleted again (§7.5) because V8 adds them only after restore.
- **Late globals sort last.** The globals V8 adds only after restore
  (`Temporal`, `Float16Array`, `DisposableStack`, `AsyncDisposableStack`,
  `SuppressedError`) come after the runtime's own in
  `Object.getOwnPropertyNames(globalThis)`. All are non-enumerable.
- **Each platform's snapshot is built natively.** `build.rs` runs on the
  build machine, so release binaries are built on their own architecture.
- **V8 flags are set in `init_platform` only**, which both `build.rs` and
  the runtime call: a snapshot must be restored under the flags it was made
  with.
- **The platform is ours.** `src/clock_platform.cc` subclasses V8's
  `DefaultPlatform` and overrides only `CurrentClockTimeMillis` (§7.11).
  `build.rs` compiles it against the vendored V8 headers and Chromium's
  libc++ so it matches the prebuilt `librusty_v8.a`; Linux therefore builds
  with `clang++`. The subclass adds no members, and `new` sizes the object
  from those headers: they must describe the same build as the archive
  (release; a debug V8 — `V8_FORCE_DEBUG`, or `V8_FROM_SOURCE` under a
  debug cargo profile — changes `base::Mutex`'s layout and is unsupported). `build.rs` itself runs on the stock platform.

## 12. Security model — fetch hardening

This section codifies the responsibility split between the library and the
host author. The short version: the **library** must do mechanical hygiene
that no one would get right at the application layer; the **host author**
must decide policy. The library cannot decide policy. The host author
should not have to worry about CRLF injection.

### 12.1 What actually happens when sandbox JS calls a host-provided global

Host-provided globals (`fetch`, `myTool`, or any other non-reserved name)
are installed as bridge stubs in the V8 context. When sandbox code calls
one, the call is serialized as plain data via V8 `ValueSerializer`, Rust
sends a `BridgeCall` frame with the function name and arguments, the
TypeScript host runs the configured handler for that name, and the result
is passed back via `BridgeResponse`.

**The bridge is fully generic.** It has no knowledge of fetch semantics,
URL parsing, or HTTP. `fetch` is just a string key the host chose to
register. If the host registers `{ fetch: myFn }`, then `myFn` is called
with whatever V8-deserialized arguments the sandbox passed.

**The bridge does NOT auto-route to `globalThis.fetch` on the host.** If the
host author writes a handler that calls `globalThis.fetch`, then yes, the
host's real network stack runs with sandbox-controlled inputs. If they write
something restrictive, that runs. The bridge is just a function-call protocol.

This means `FetchHandler`, `HostFetchRequest`, and `HostFetchResponse` are
**not core types**. They are convenience types defined in `@iso4/fetch` that
describe the expected call shape for a `fetch`-compatible handler. Core only
knows `HostExportFunction` — a function that takes `HostExportData` arguments
and returns `HostExportData`.

**When the handler throws or rejects**, the sandbox call rejects with a real
`Error` rebuilt from the thrown value: same `name` (built-in names use the
matching intrinsic constructor, so `instanceof TypeError` works), same
`message`, and every other own-enumerable property re-attached as a direct own
property (`e.status`, `e.reason`, …). The **host stack never crosses** into
the sandbox — it can expose host file paths and infrastructure details — and
`name`/`message`/`stack` cannot be injected through the carried fields.
Sandbox code can catch the error and continue running; if it stays uncaught it
fails the run as `ERR_HOST_BRIDGE` with the same identity preserved on
`RunError` (extra props under `error.fields`). Bridge *limit* violations
(`maxBridgeCalls`, `maxBridgeCallBytes`, function arguments) are different:
they terminate V8 execution immediately via `terminate_execution()` — the
violation is uncatchable, no sandbox code runs after it, and the run fails
with the corresponding error code.

**Arrays with holes are refused as bridge arguments**, at any nesting depth
(`[1, , 3]`, `delete a[i]`, `a.length = 2 ** 32 - 1`). V8 serializes a holey
array as its length plus the present elements, the one case where the wire
bytes that `maxBridgeCallBytes` caps do not bound the host's work: a 15-byte
payload would rebuild as a four-billion-slot array on the host and stall the
Node event loop in any handler that iterates it. The check runs host-side, in the
argument decoder, and the sandbox sees it like a handler failure — a
catchable `TypeError` (`host could not decode bridge call arguments: …`),
`ERR_HOST_BRIDGE` if left uncaught. Exports and host → sandbox values still
carry holes (§5.1).

### 12.2 Attack categories and where each is mitigated

Fetch/network policy and hygiene live in the configured host handler or in a
helper package such as `@iso4/fetch`, not in V8 execution itself. The runtime
should not grow fetch-specific error codes; handler failures surface through
the generic host-bridge error path.

| Attack                                                           | Where It Lives                                                                                                  | Who Mitigates                                                                                                               |
| ---------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------- |
| CRLF/NUL injection in header values                              | Sandbox sends bad bytes that, if forwarded raw, let a naive HTTP client smuggle headers or open second requests | The configured fetch handler / `@iso4/fetch`.                                                                               |
| Non-http URL schemes (`file:`, `data:`, `javascript:`)           | Sandbox sends a URL string a permissive client might try to fetch                                               | The configured fetch handler / `@iso4/fetch`.                                                                               |
| URL parse-vs-request mismatch                                    | Permission check parses URL one way, host's HTTP client parses another (`http://a@b/`)                          | The configured fetch handler / `@iso4/fetch`.                                                                               |
| Body size DoS                                                    | Sandbox sends a 1 GB body                                                                                       | The configured fetch handler / `@iso4/fetch`.                                                                               |
| Response size amplification                                      | Server returns compressed response that decompresses huge                                                       | The configured fetch handler / `@iso4/fetch`.                                                                               |
| SSRF to internal services (`169.254.169.254`, RFC1918, loopback) | Sandbox URL points at host-local services                                                                       | `@iso4/fetch` (opt-in) pre-resolves DNS, refuses private/link-local IPs unless allowlisted.                                 |
| DNS rebinding                                                    | Hostname allowlisted, attacker rebinds DNS between permission check and actual fetch                            | `@iso4/fetch` pre-resolves once at bridge layer, makes the actual request to the resolved IP with explicit `Host:` header.  |
| Redirect-based bypass                                            | Allowed host responds with 3xx to internal URL; client follows blindly                                          | The configured fetch handler / `@iso4/fetch`.                                                                               |
| Auth-header leakage via shared HTTP client                       | Host wires `fetch` to their app's authenticated axios instance; sandbox now uses host's auth tokens             | Host author — use a clean HTTP client for sandboxed traffic. `@iso4/fetch` uses an isolated `undici` Dispatcher by default. |
| Permission policy (which URLs/methods/etc. are allowed)          | Application-specific                                                                                            | Host author, expressed in the configured handler. `@iso4/fetch` provides allowlist helpers.                                 |
| Timing oracle on permission denial                               | Sandbox times responses to detect reachability of internal hosts                                                | Mostly host author. `@iso4/fetch` can normalize denial latency.                                                             |

### 12.3 Package boundaries for fetch

- **`iso4`** ships:
  - Generic host-bridge plumbing for globals and imports. The bridge
    serializes call arguments and return values as `HostExportData` in both
    directions. No fetch-specific logic anywhere in the core.
  - `HostGlobals` is `Record<string, HostExportFunction>` — any non-reserved
    name, any bridge function.

- **`@iso4/fetch`** ships:
  - `FetchHandler`, `HostFetchRequest`, `HostFetchResponse` — typed
    convenience wrapper for the fetch call shape.
  - `createSafeFetch({ allowedHosts, blockPrivateIPs, maxRedirects, timeout, ... })`
    returning a `HostExportFunction`-compatible handler that does all the
    mechanical hygiene before calling the real network.
  - DNS pre-resolution with IP pinning.
  - Isolated `undici` Dispatcher (no shared connection pool with the host).
  - Per-host rate limiting hooks.

- **Host author** writes:
  ```ts
  import { createSandbox } from "@iso4/sandbox";
  import { createSafeFetch } from "@iso4/fetch";

  const runtime = await createSandbox();
  const prefix = await runtime.prepare({
    id: "agent",
    code: agentCode,
    globals: { fetch: createSafeFetch({ allowedHosts: [...] }) },
  });
  const result = await prefix.call({ export: 'default' });
  ```

A host author who knows what they're doing can pass any `FetchHandler` they
want. A host author who isn't an HTTP-security expert should reach for
`@iso4/fetch` and not write their own. The docs lean hard on this.

---

## 13. Execution model

`@iso4/sandbox` ships one call shape — **independent runs**:

```
prefix.call({ export, args }) → CallResult
sandbox.run({ code })         → RunResult
```

Each run executes against the prefix and returns its result in one IPC round
trip (PrefixRun → … → Result). One-off `sandbox.run()` creates a fresh
isolate per run and tears it down; inside the engine a one-off and a prefix
are the same path (evaluate a module in a fresh isolate, read its exports)
with two lifetimes (keep warm, or throw away). Prefix runs are served by
**warm instances** (§13.2.1): resident isolates that skip boot and prefix
re-evaluation on reuse — a transparent cache, not a semantic change; state
carryover between runs is permitted but never guaranteed. This is the
prefix/call pattern described in §11 and the request-handler pattern from
§5.3. There is no second kind of prefix run: a prefix is full code and every
run on it calls one of its exports. The former `prefix.execute({ code })`,
which compiled a per-run module against the prefix, was removed in 0.9.

### 13.1 No persistent sessions

There is no session API: no `openSession()`, no `session.call()`, and no
wire frames for one. Warm instances (§13.2.1) skip isolate startup and
prefix evaluation on reuse without a host-visible lifetime; §9.1 says why
the package keeps one model.

### 13.2.1 Warm instances (shipped)

Every prepared prefix is served by **warm instances**: resident isolates
with the prefix already evaluated. The first `call()` on a
prefix cold-starts an instance; later runs reuse it, skipping isolate boot
(~190 µs), context creation (~115 µs), the runtime installs, prefix
evaluation (scales with prefix size), and teardown (~180 µs). This is
automatic — no flag, no separate API, no wire change. The host decides
nothing; the runtime reuses or cold-starts transparently per `PrefixRun`.

**Contract: warmth is a cache, never a guarantee.** State carryover between
calls on one instance is permitted but may vanish at any moment (taint,
scored eviction, dispose) — the workerd stance. Relying on carryover is an
antipattern; relying on per-run isolation within one prefix is simply wrong.
Durable state belongs in the DB; instance memory is only an optimization.
The supported pattern for expensive setup is **lazy init inside the
handler** (`conn ??= await setup()` on first call): it runs under that
call's budget, through that call's bridge, and re-runs correctly after any
eviction.

**Threading.** rusty_v8's `OwnedIsolate` is `!Send`, so once set up each
isolate is turned into a lockable `SharedIsolate` (`unsafe
try_into_shared()`). An instance has no thread of its own: the shared core
loops (§6.4) serve it one turn at a time, a loop thread locking its isolate
(V8's `Locker`) for the turn, and the next turn may run on another thread.
Its turn loop takes jobs, demux-routed per-run
frames, and the registry's retire signal all arrive on the instance's ONE
ordered channel — a run's job always precedes its frames, so an event for
a run the loop does not know is late, never early (#170) — and any number
of runs can be suspended on the instance while it executes one turn at a
time. The
connection's demux thread is its only socket reader and decodes each
run-tagged frame into an engine message before routing it. The engine
never sees a frame or a socket: everything it sends (bridge calls, stream
traffic, the run's result) goes through the `HostLink` trait, whose
server-side impl is one serialized writer per connection, so concurrent
runs interleave between frames (a large message is several, §6.4), never
inside one; console lines are also copied to an
`Observer` as they happen (a no-op in the server today). Session dispatch
never parks — when a run finishes, its release hook gives the instance
back to the registry and then its completion goes out on the link. An
instance holds no thread: per-turn CPU/wall deadlines are enforced by one
process-global watchdog thread (lazy-started, a deadline min-heap; turn
entry registers, turn exit deregisters, and `terminate_execution` is
thread-safe so the watchdog fires from outside the loop thread —
isolated-vm's model). Idle instances hold memory, not threads; they
have no watchdog deadline registered and no clocks are armed.

**Warm-up budget.** Prefix evaluation (plus the per-instance runtime
installs) runs under a fixed 1 s wall / 1 s CPU budget — isolate boot itself
(~0.2 ms, not sandbox-controllable) precedes it — never the triggering request's limits
(Cloudflare's separate script-startup limit is the model; theirs is 1 s
since 2025-10 and likewise not configurable). Blowing it reports
`ERR_WARMUP_LIMIT`, reported on the call that paid for the cold start;
`prepare()` evaluates nothing (§16.4), so an un-warmable prefix fails every
cold start the same way. Prefix evaluation stays bridge-less:
`ERR_PREFIX_BRIDGE_CALL` / `ERR_PREFIX_DID_NOT_SETTLE` fire at warm-up.
Runs that joined an instance while it was still cold-starting get the same
warm-up failure as the run that triggered it; none of them hangs.

**Per-call semantics on a warm instance** are identical to a one-off run:
fresh wall/CPU guards and a fresh CPU meter from dispatch to settle, bridge
stubs re-installed per call (throwing placeholders re-armed first so a stub
the next call does not re-bind can never dangle), per-call console caps.
The heap cap is the exception — see below.

**Warm-up console output.** The console shim is installed before the prefix
evaluates, so `console.*` written by prefix code is captured. It is delivered
on the result of the **cold-start call** — the call that paid for the warm-up
— and the buffers are cleared afterwards, so later calls on that instance see
only their own output. If the host of that call is gone by then, the output is
thrown away and the instance stays. Runs that joined a cold start that fails get
the failure without the output. Previously the prefix re-evaluated per run and its output
appeared on every result; the one-off delivery is the closest equivalent.
`prepare()` evaluates nothing, so no prefix output exists before the first
cold start. Whether prefix logs should instead be dropped, tagged, or
repeated is an open question — the text here records what ships today.

The shim wraps five methods on V8's own `console` object rather than replacing
it, so the rest of V8's console surface survives as callable no-ops — a
dependency calling `console.table` on a debug path should not fail the run.
`docs/conformance.md` carries the per-method table.

**Taint-and-evict — narrowed to mid-execution interruption (epic #124).**
An instance is discarded exactly when a turn was interrupted **while JS was
executing**: a fired guard (CPU, heap, or a wall deadline hitting mid-turn)
or a forced terminate — `terminate_execution` rips arbitrary mid-execution
state, so prefix coherence is unprovable afterwards. Everything that ends a
run **between** turns is a clean per-run failure and does NOT taint: a
suspended run's wall expiry, its connection dying, or an abort — soft aborts
land at turn boundaries by construction (§14.7) and simply abandon the run,
its continuations never execute again; only a HARD abort's mid-turn kill is
a forced terminate and taints. Ordinary uncaught exceptions are clean
completions. When a reset does happen, the interrupted
run fails with its own classified error and every co-resident run in flight
fails with `ERR_INSTANCE_RESET` (cause class + culprit run id, 0 for a run
of another member, whose ids mean nothing here; the class
describes the culprit: `cpu`, `memory`, `wall`, `abort`, `internal`, or
`unsupported` for a dynamic `import()`). The next
call pays a cold start; never reuse a tainted instance; never evict a
running one.

**Heap caps: per prefix, per one-off, sandbox default (#77).**
`createSandbox({ memoryMb })` (default 128 MB, workerd's number) is the
default; `prepare({ memoryMb })` overrides it per prefix (256 MB edge
functions beside 32 MB codemode functions in one sandbox — `Precompile`
carries the cap and the runtime stores it with the prefix, `PrefixRun`
carries none, instances of a prefix are created with its cap, and attach
refuses a mismatch), and one-off `run()`
takes `limits.memoryMb` since its isolate is fresh anyway — a plain number
only there, because the soft line retires a warm instance and a one-off's
isolate is never reused. What stays
structurally impossible is a per-run value on a WARM instance: the cap is
baked into `Isolate::new` and instances are shared across a prefix's runs,
so `prefix.call()` limits reject it. Heap and ArrayBuffer usage
accumulate across calls on an instance — hitting the cap taints it. The
old uniform-cap rationale ("capacity math `slots × cap`") is gone: capacity
is measured, not multiplied (see below).

**Capacity (v4): child-RSS marks, scored eviction — celld's model,
adapted.** Two independent resources. `maxConcurrentRuns` (the slot pool's
admission number) caps **concurrent runs** — its default is the core
count, bounded by memory (`min(cores, budget / hard-line)`) so the default
never promises more concurrent heaps than the budget holds — with
`maxQueuedRuns` (default 100 × slots) bounding the waiter queue behind it:
past the bound, runs fail with `ERR_QUEUE_FULL` instead of growing an
unbounded queue (each waiter holds memory — overload must shed, not
accumulate). The **memory budget** (`memoryBudgetMb` on `createSandbox`,
must be > 0; passed as `--warm-budget-bytes`) is the shedding mark,
enforced against **the runtime child's own RSS**. The Node host is not
measured: the lines are drawn from the container limit minus
`hostReserveMb`, the share Node is assumed to use, so metering container
usage would count Node twice. Summed heap numbers are not used — they
undercount (external ArrayBuffers, V8 overhead, allocator fragmentation,
later SQLite). Sampled per registry event (a ~0.4 µs `task_info` /
`statm` read — no polling timers), folded through pure
decision functions (`policy.rs`, the same replaceable-rule style the
prefix-aware acquire policy uses):

- **Usage at/above the budget latches shedding**: evict idle instances by
  `memoryBytes × idleTime^1.2` score — highest first, ties to the longest-idle —
  a tenth of the idle population per pass, AND stop pooling NEW instances:
  a `PrefixRun` without an idle instance runs on a cold one-off isolate
  (fresh per call, never pooled, one-off accounting); reuse of
  already-warm instances stays allowed since it adds no memory (celld: a
  pressured node "may keep serving on the isolates it already has, but
  must not build another"). Correctness never depends on warmth; no
  error, no new error code. **No grace period** after last use: the
  idleTime factor already sends a just-used instance to the back of every
  pass (celld sheds in plain LRU order for the same reason; recorded
  during the capacity design).
- **The latch releases at 4/5 of the budget** — the hysteresis gap that
  stops evict/admit flapping (celld's ratio).
- **Futility check**: freed heap returns to the OS lazily, so a pass that
  left usage flat (within 5 %) stops the walk instead of evicting the
  world; the latch holds, and a sample that moves either way re-arms it.
- **The hard admission line (#77)**: above the budget, at 90 % of
  (container limit − the host reserve: `hostReserveMb` on `createSandbox`,
  passed as `--host-reserve-bytes`, 128 MB by default), sits the one refusal
  rule — a NEW isolate is never created when the child's RSS plus the run's
  own hard line (band included) would cross it. As long as the host stays
  within `hostReserveMb`, the newest admission is never what tips the
  container into an OOM kill. Refused runs fail with `ERR_CAPACITY_MEMORY`,
  deliberately unqueued: a queue is more memory exactly when there is
  none. Uncapped runs (`memoryMb: 0`) are refused already from the budget
  mark — their worst case has no arithmetic. Reuse of an idle warm
  instance is never refused for memory; it adds none. A join of an instance
  that already serves runs is refused with `ERR_CAPACITY_MEMORY` while the
  child's RSS is at or above the budget; an idle instance is taken first.

**Prefix-aware acquire (#77): join or spawn.** A run goes to the most
recently used instance of its prefix that is not running JS: idle, or with
runs that all wait on I/O. Running JS means in a turn or waiting in the
line for one. When every instance runs JS and a core is free (more loop
threads wait than one-offs and instances stand in line), another instance opens, up to
one per core. Otherwise the run joins the instance with the fewest runs,
ties to the most recently used. Spawns are gated by the shedding latch and
the admission line; joins add no isolate, and a join of a busy instance
needs memory below the budget. Attach refuses only
two things: dead (tainted/retiring) instances and a heap-cap mismatch — the
`(soft, hard)` pair, so instances retiring at different points are not
interchangeable. Every prefix call first takes a first-turn place on the core
loops (§6.4), before memory is checked, so full cores refuse it with
`ERR_CAPACITY_CPU`. The choice does not look at the member: a call that joins
an instance another member keeps busy is served there in turn (§6.4).
Admission for a further instance of a recurring prefix uses its *measured*
mean heap instead of the theoretical cap (seeded with the cap until data
exists), so small-footprint prefixes scale further under the same line.
Neither reference runtime scales out on one node (celld: one instance per
cell, 64 stacked requests; workerd OSS: one isolate per script, unlimited
stacking) — this policy is iso4's own, prior-art-informed shape.

There is deliberately **no instance-count cap** (the earlier
`--max-live-isolates` is gone): celld defaults its resident ceiling to
unlimited after a default count cap caused eviction churn, and a count
answers a question ("how many?") that memory pressure — the thing that
actually kills the process — cannot be read from. Concurrency is bounded
by the host pool, memory by the marks; running instances are never
evicted. The budget default is 80 % of
(container limit − the `hostReserveMb` host reserve, 128 MB by default),
floored at 64 MB. The TS host takes the container limit as the smaller of
`process.constrainedMemory()` (when set) and `os.totalmem()`; core does the
same clamp on its own limit read, which its admission line and, when an
embedder leaves `EngineOptions::warm_budget_bytes` unset (the server: no
`--warm-budget-bytes`), its budget both use; a shared table test pins the
formula. The inputs can differ: core reads the cgroup mount root, Node the
process's own cgroup, so a nested cgroup can give two numbers. The TS host
still sends its own. Independent of `memoryMb`: usage is measured, not derived
from per-isolate caps. One-off runs never touch the warm pools but share
the same ledger and pressure checks; shedding never refuses them —
transient work gives its memory back on its own — but the admission line
gates them like any other isolate creation.

**A runtime that cannot measure its RSS is refused at startup.** The mark is
enforced by reading the child's RSS, so an environment where that read
fails (a container without a readable `/proc` is the realistic case) would
leave the budget declared but never applied: nothing evicted, warm
instances accumulating for the life of the process, and `stats()`
reporting `rssBytes: 0, underPressure: false` throughout, which reads
exactly like a healthy idle runtime. The runtime therefore samples once at startup and
exits with a diagnostic if there is no reading, so the deployment fails on
the first `createSandbox()` rather than silently running without the
ceiling. There is no opt-out: `memoryBudgetMb` must be > 0 (to never evict,
pass a large number; a budget above the container limit works).
`Engine::preload` makes this check for every embedder, whatever the budget,
and refuses a budget of 0 (`StartError::NoWarmBudget`; the server refuses
`--warm-budget-bytes 0`). The wire field stays; 0 is never sent.

**Saturation and stats.** Saturated run slots always queue FIFO —
deliberately no per-call policy knobs (fail-fast / max-wait were built and
removed: every run has wall/CPU limits, so the wait is bounded by the
running calls themselves, and the knobs only complicated the API). Smarter
admission is the future prefix-aware cost model. `sandbox.stats()` returns a point-in-time
snapshot (active runs, queue depth, warm/idle instance counts, summed idle
memory, the mark and the signal it acts on (`budgetBytes`/`rssBytes`) and
the shedding latch (`underPressure`), per-prefix counts) over a
**dedicated control connection** outside the run pool, so it answers
precisely when everything is saturated. `used_heap_size + external_memory`
(objects plus buffers) is reported on every `Run` and `PrefixRun` Result
frame (`memoryBytes`) and feeds the `memoryBytes × idleTime^1.2` victim
scoring — age superlinear because a fat
instance may be an infrequently called one that is genuinely in use, while
an old one is simply unused (a plain factor would scale every score alike
and change no ranking). With `--idle-settle-secs` (off by default), an
instance idle that long fires one low-memory notification and re-measures:
nothing pumps the platform loop, so V8's own memory reducer never runs and
an idle isolate would otherwise hold its garbage until eviction. Off is the
default because a dropped instance's pages go back to the OS on their own
within seconds — the settle only earns its cost where warmth must stay
resident in a container tight enough to feel the garbage. That settled
reading feeds `stats()` (`idleMemoryBytes`, "what is still reclaimable") and **deliberately not the
victim score** — scoring must compare candidates on one basis, and only
instances past the threshold have a collected one, so mixing them would
shield the long-parked and evict the recently used. The threshold is long
because the settle shrinks the heap: the first allocating call afterwards
has to grow it back, so only a genuinely parked instance should pay it. A
settle frees nothing the prefix still reaches — module state, caches and
compiled code survive it, and the instance stays warm. The exception: a settle
collection that fires the near-heap callback retires the instance (its one
raise is spent). The registry drops it at the next acquire of its prefix;
until then it still counts as idle in `stats()` and can be picked as an
eviction victim, which frees nothing. A call that races the retire gets
`ERR_INSTANCE_RESET` (cause memory, no culprit run) or `ERR_INTERNAL`, never
a hang.
Per-prefix fairness caps and the wait-vs-cold-start acquire policy
are deliberately not here: they are the prefix-aware cost model, built on
the per-prefix busy/idle state the registry now tracks.

**Instance pools, not singletons.** The registry maps prefix → pool of
instances, because the same trigger fires concurrently: a call takes an
idle instance or cold-starts another. Instances of one prefix share **no
state** with each other (same contract as workerd instances across
machines). **Concurrency: a per-instance turn loop** (#125), served turn by
turn on the shared core loops — it receives new jobs and the frames routed to its in-flight runs from
one ordered channel (#170), bounded by the nearest per-run deadline; any
number of runs can be suspended on one instance, each with its own budgets,
console, streams, and bridge bindings (per-run state table + CPED-rider
attribution). Wire multiplexing and
attach-to-busy admission activate at #127; until then the host still
dispatches one run per connection, so observable concurrency for one prefix
= more instances.

**One-off runs are untouched**: `sandbox.run()` always gets a fresh isolate
with unchanged semantics.

### 13.4.1 Who owns which memory (measured 2026-09-17)

The watermarks read one number — the child's RSS — and that number lags
what is actually available. Understanding why is the difference between
leaving V8 alone and fighting it, and the wrong reading of it cost one
feature that had to be removed again (§13.4.2).

**Three kinds of memory, three owners.**

*Garbage inside a BUSY instance — V8's, handled.* Collection is triggered by
allocation. A busy instance allocates constantly, so V8 collects it on its
own schedule and the heap settles at a working size. Nothing to do.

*Garbage inside an IDLE instance — ours, and the only real gap.* A parked
instance runs no code, so it never allocates, so nothing ever triggers a
collection: it holds the last call's garbage for as long as it stays warm.
V8's memory reducer would handle this, but it runs from a posted task and
iso4 never pumps the platform loop. This is the one case an embedder has to
act on, and the only thing `--idle-settle-secs` exists for. Off by default —
see below for why it is usually not worth it.

*Pages of a DEAD instance — V8's, handled, and not visible to us.* Disposing
an isolate does not hand its pages back to the kernel. They go to a
process-wide pool (`memory_pool`, on by default in V8), the next isolate
draws from that pool instead of asking the kernel, and V8 returns what is
left over after `memory_pool_timeout` — 8 seconds in V8's defaults. Measured
in a 1 GB cgroup container: a burst of one-off isolates took the container to
232 MB, and 20 s after the last one died it sat at 37 MB and stayed there for
five minutes. Across 43,191 isolate creations under two minutes of continuous
load the resident set oscillated between 83 and 168 MB with no trend — the
pool is a high-water mark, not a leak.

**What this means for the two marks.** After a burst the meter reads the peak
for 10–20 seconds while the memory is already dead. The marks therefore act on
a number that over-reports, which makes the runtime briefly conservative and
never unsafe: it refuses and evicts more than strictly necessary, and it can
never admit past a real limit on a stale-low reading. The futility check
(`policy.rs`) was written for exactly this — a shed pass that leaves usage
flat within 5 % stops the walk instead of evicting the world, because the
freed pages went to the pool and the meter cannot see them yet.

**Why eviction still works when the meter does not move.** Dropping an idle
instance converts memory committed to *that instance* into pages any new
isolate can take from the pool. The capacity genuinely transfers to the next
run; only the reading is blind to it. So the 80 % mark does its job even
while the meter sits flat, and the shape a bursty workload traces is:
evict a tenth of the idle population, meter stays flat, futility check stops
the walk, ~20 s later V8 returns the pages and the reading drops, re-evaluate.
Gradual, and it waits for reality to catch up.

**Why there are two marks and not one.** The budget mark gives up something
cheap — idle warmth, whose only cost is a cold start next time. The admission
line gives up something expensive — the run itself, with `ERR_CAPACITY_MEMORY`.
Shrink before you refuse. Collapsing them would make a failed run, rather
than a slower one, the first symptom of memory pressure.

**Worked example** (1 GB container, 128 MB default heap, 160 MB warm ceiling,
128 MB host reserve): budget = 80 % of (1024 − 128) = 716 MB; admission line =
90 % of the same base = 806 MB, both compared with the child's RSS alone. Five
warm instances serving 250 calls/s measured 72 MB resident. Traffic drops to 42
calls/s across three of the five; the two abandoned instances stop allocating,
and with the settle switched on their heaps are collected ~30 s later — resident
falls 72 → 30 MB while the other three keep serving, and neither mark is ever
reached. With the settle off, those two hold their garbage until the budget mark
evicts them.

**What NOT to do**, all of it tried or costed and rejected on 2026-09-17:

- Do not force a collection before disposing an instance. The pages come back
  on their own; the collection buys a pause for memory that was already free.
- Do not pump V8's platform loop to make its housekeeping run. Same reason,
  and it changes V8's scheduling wholesale.
- Do not ship V8 memory flags. `--no-memory-pool` measured no throughput
  difference on one-off load (within 3 %, less than the spread inside one arm)
  and released more reliably, but it overrides a maintained V8 default on the
  strength of two runs. Recorded as an escape hatch, not a default.
- Do not try to compute "how much of the meter is really free" and admit
  against it. Some of the residue is reusable pool, some is fragmentation and
  code that never comes back, and the mix varies per workload. Betting on it
  is the one change here that would genuinely raise OOM risk.
- Do not swap the allocator for this. `malloc_trim` returns 6–8 MB of a
  440 MB residue, so the C allocator holds almost none of it — and jemalloc
  or mimalloc with lazy purge (`MADV_FREE`) would stop freed memory dropping
  out of the RSS meter at all, breaking the futility check.

For reference: celld calls `low_memory_notification` in exactly two places
(an isolate that just filled up, and before re-reading a condemned heap) and
never before disposal; workerd never calls it at all, sets
`MemoryPressureNotification(kModerate)` at isolate creation like iso4 does,
and has no memory admission in its open-source tree — a full machine there
routes to another machine, which is not an option for a single container.

### 13.4.2 Capacity refusals are honest

A run needing a new isolate whose ceiling crosses the admission line fails
with `ERR_CAPACITY_MEMORY`. Shedding idle warmth first so the run gets in
shipped briefly and was removed.

It cannot work as it reads. The eviction's freed bytes do not appear in the
meter — they are in the pool — so the refusal path cannot verify that what it
just freed made room. It can only credit its own bookkeeping and admit on
trust. And the state it was built to escape is not permanent: the reading
corrects itself within ~20 s once V8 returns the pages, so the whole feature
bought about twenty seconds in exchange for an unverifiable estimate and a
destroyed warm instance.

So the refusal stays. Nothing ran, telemetry is zero, a retry shortly after
usually succeeds, and the budget mark sheds idle warmth gradually while the
line holds. Routine rather than occasional refusals mean the container is
genuinely too small for `maxConcurrentRuns × memoryMb`, which `createSandbox`
warns about at startup.

---

## 14. Bridge call constraints and limitations

This section documents the observable behaviour and known constraints of the
host bridge. These are design decisions, not accidents.

### 14.1 Sequential bridge calls (v1)

Bridge calls are **sequential within a single run**: Rust sends one `BridgeCall`
and blocks until the matching `BridgeResponse` arrives before JS resumes. At
most one handler is active at a time per run. Concurrency across runs is fully
parallel (each run owns its own connection slot); it is only within one run
that bridge calls are serialised.

This is sufficient because the sandbox is itself single-threaded, so there can
only be one pending `await someGlobal()` at a time. A future phase (13+) may
add intra-run multiplexing if needed for very deep async call trees.

### 14.2 No callable return values (current)

Bridge return values are plain data (a value blob). Functions on returned
objects are **silently dropped** — the sandbox receives the plain data fields
but no methods. This means the handler cannot return a `Response`-like object
with `.json()` on it today.

**Workaround**: design globals as high-level tools that return already-processed
data:

```ts
// Good: tool returns processed data
globals: {
  searchWeb: async (q: string) => { const r = await fetch(`/search?q=${q}`); return r.json() },
}

// Bad: trying to mirror web-standard fetch API
globals: {
  fetch: async (url: string) => ({ status: 200, body: '...' }),
  // sandbox must JSON.parse(res.body) — no .json() method
}
```

Callable return values are planned in Phase 13 (callable handles). See §15.

### 14.3 `prefix.call()` globals are rebind-only

`prefix.call({ globals })` may only **rebind** globals declared at
`prepare({ globals })` time. Adding a new name at call time, of any kind
and runtime-owned names included, rejects with `ERR_UNDECLARED_BINDING` and
is a TypeScript compile-time error (when the `Prefix<G>` type parameter is
specific). Rebinding a declared data or string global rejects with
`ERR_FROZEN_BINDING`.

Rationale: the declared shape is what the prefix was validated against.
Silently installing an undeclared global into a run's context would widen
that surface in a way the prefix never saw.

Omitting a declared global at run time is allowed — the precompile-time
default implementation is reused.

### 14.4 Handler lifecycle when wall timeout fires

When the run’s wall-clock budget expires while the sandbox is blocked inside a
bridge call:

1. **Rust side**: the bridge callback never blocks; the run parks until its
   BridgeResponse arrives or its wall deadline passes. The deadline is a turn
   boundary, so the run ends with `ERR_WALL_TIMEOUT` and nothing is interrupted
   mid-JS.
2. **TypeScript side**: the `drainUntilResult` loop races each dispatcher
   invocation against a timer equal to the remaining wall budget + 200 ms.
   When the timer wins, the loop skips writing a `BridgeResponse` (which would
   corrupt the next run’s session) and reads the `Result { ERR_WALL_TIMEOUT }`
   frame that Rust sent.
3. **Handler promise**: the host handler’s `Promise` is **orphaned** — it has
   no listener and will be garbage-collected when it eventually settles. Any
   in-flight I/O or timers inside the handler continue until they complete
   naturally. Node.js cannot forcefully kill a live `Promise`.

**Consequence**: if the handler starts a network request and the wall timeout
fires, the network request continues in the background after the sandbox run
has already returned. This is generally acceptable for short-lived handlers.
For long-lived handlers (e.g. ones that open DB connections), the host author
should design them to be safe to orphan.

### 14.5 AbortSignal for handler self-cancellation (planned)

In a future phase the bridge dispatcher will receive an `AbortSignal` that is
aborted when the run terminates (wall timeout, explicit `.dispose()`, etc.).
Handlers that accept the signal can cancel in-flight I/O cleanly:

```ts
// Future API (not implemented yet)
globals: {
  fetchData: async (url, { signal }) => {
    const res = await globalThis.fetch(url, { signal })
    return res.text()
  },
},
```

Until that lands, handlers should be written to be safe to orphan.

### 14.6 Function arguments rejected

Passing a function as an argument to a bridge global is rejected with
`ERR_FUNCTION_ARGUMENT_NOT_SUPPORTED`. Only serialisable data values may
cross the boundary in either direction in v1.

This is a deliberate limitation — callbacks across the boundary would require
a callback-handle protocol symmetric to callable return values. The same Phase
11 work that adds callable return values will enable function arguments too.

### 14.7 In-flight run abort: soft (`signal`) and hard (`hardAbortSignal`)

Every run entry point honors two abort signals that fire **at any point
during a run**, not just at entry. A signal already aborted at entry
short-circuits to `ERR_ABORTED` before any frame is sent; while queued,
either signal dequeues the caller.

**Soft abort (`signal` — the default).** On abort the client writes a
`Terminate` frame (runId + mode `0`) and keeps the connection routing. The
runtime delivers it to the run like any other event, so it lands at a turn
boundary: a **suspended** run (awaiting a bridge response — the
durable-isolates case) is abandoned on the spot; a run whose turn is
**executing** finishes that turn first and is abandoned when it yields.
Abandonment means the run simply stops existing — its continuations never
execute again, no guest code runs (no `catch`/`finally`), nothing is ever
interrupted mid-JS — so the warm instance is NOT tainted, keeps its state,
and co-resident runs are untouched. The `Result` is a real `ERR_ABORTED`
carrying `durationMs`, `cpuTimeMs`, and the bridge records collected so
far. The one thing a soft abort cannot reach is a synchronous stretch that
never yields: such a turn runs until its CPU or wall limit ends it, or a
hard abort or dispose (documented on the option's JSDoc). No fallback timer is armed — an unanswered soft abort is a
legitimate state, not a wedged runtime.

**Hard abort (`hardAbortSignal` — the opt-in escalation).** Mode `1`. The
session demux additionally checks whether the target's own turn is
executing right now; if so it records the kill in the instance's reason
cell (deterministic — V8's transient terminate flag alone is not: a
microtask checkpoint consumes it silently, which used to leave the run
parked forever) and terminates the executing JS. That IS a mid-JS
interruption: the culprit's `Result` is `ERR_ABORTED` and the instance is
reset — co-residents fail with `ERR_INSTANCE_RESET` (cause `abort`, the
culprit's run id inside its member). A hard abort of a queued or suspended run degrades to
the same clean abandon as soft, so firing it is never worse than a soft
abort. Escalation policy belongs to the caller: fire `signal`, wait as long
as you like, then fire `hardAbortSignal`.

**Abort while a large message is on its way** (§6.4). If the run's own `Run` or
`PrefixRun` is not all sent, the client drops it with an empty piece instead
of a `Terminate`: the runtime forgets it and answers nothing, and the caller
gets `aborted` with `started: false` at once. If a large answer for the run is
under way, the `Terminate` goes out first and the empty piece after it.

**Remap and reuse**: the `ERR_ABORTED` result flows back through the
router; `index.ts` sees a fired signal + the code and remaps it to
`status: 'aborted'` with the abort `reason`, keeping the telemetry. The
connection stays healthy and keeps serving — no reconnect. An orphaned
bridge handler that resolves *after* the abort writes its `BridgeResponse`
onto the (reused) connection, where it is discarded — the demux finds no
route for the finished run, and the monotonic per-connection call-ID
counter guarantees a stale callId never matches a later run's resolver.
`BridgeCall` frames the run had already sent but the client has not yet
dispatched when a signal fires are dropped without invoking the host handler —
even when the run still concludes `ok` because it never awaited them. So
`controller.abort()` from inside a bridge handler is a spoof-proof way to stop
a run: handlers already running finish, nothing new starts.

**Fallback (wedged-runtime caveat, hard aborts only)**: a hard abort always
answers promptly, so if no result arrives within `TERMINATE_GRACE_MS`
(~100 ms) the runtime cannot answer at all (wedged process, dead demux): TS
closes the frame reader and destroys the socket. The `run()` promise
resolves as aborted immediately with synthesized zeros, and the connection
is marked unusable and dropped by the connection registry — capacity lives
in the slot pool, so the next caller opens a fresh one. Other runs on that
connection fail with `ERR_CHILD_UNREACHABLE` (§5.2).

The `run()` promise resolves with `status: 'aborted'` (see §5.2) in all cases —
carrying the value passed to `abort(reason)`, and retaining `error.code:
'ERR_ABORTED'` for backward compatibility.

---

## 15. Callable handles (Phase 13)

### 15.1 The problem

Bridge return values are plain data (a value blob). This means a host handler
that wants to return a rich object with methods — the classic example is a
fetch `Response` with `.json()` and `.text()` — cannot do so: functions are
not serialisable. Currently the handler must return a flat data object and
the sandbox must do its own parsing (e.g. `JSON.parse(res.body)`).

The practical workaround is to design globals as high-level tools that return
already-processed data, rather than trying to mirror web-standard APIs:

```ts
// Preferred: tool returns processed data directly
globals: {
  searchWeb: async (query: string) => (await fetch(`...${query}`)).json(),
  readSecret: async (key: string) => vault.get(key),
}

// Avoid: trying to mirror raw Response API in sandbox
globals: {
  fetch: async (url: string) => ({ status: 200, body: '...' }),
  // sandbox must then JSON.parse(res.body) manually
}
```

For the web-standard `fetch` use case specifically, the host is expected to
wrap `fetch` in a global that either returns processed data directly or
returns a shape the agent can work with naturally. Phase 13 lifts this
restriction for cases where the host genuinely needs to return objects with
methods.

### 15.2 Mechanism: per-run callable handle table

The host handler returns a value that contains functions. The TypeScript
serialiser detects functions in the return value and replaces each one with
a plain-data marker `{ __iso4_fn__: <id> }` before serializing the blob.
The original function is stored in a per-run `callableHandles` map keyed by
the ID. The map is released when the run completes — no explicit disposal
needed, no GC complexity.

```
TS handler returns:
  { status: 200, body: '{...}', json: [Function], text: [Function] }

Serializer produces:
  { status: 200, body: '{...}',
    json: { __iso4_fn__: 42 },
    text: { __iso4_fn__: 43 } }

callableHandles = { 42: originalJsonFn, 43: originalTextFn }
```

### 15.3 V8 side: callable stubs

The Rust side detects `{ __iso4_fn__: <id> }` objects after deserializing and
installs a real V8 `Function` in their place. The function's External data
is the same `GlobalCallbackData` as all other bridge stubs (same
`link`, `cpu_budget`, `call_id`, `bridge_error`), plus the callable ID.

When the sandbox calls the function (e.g. `await res.json()`), a new
`BridgeCall` is sent with `targetKind = 2` (callable) instead of
`targetKind = 0` (global) or `1` (import). The payload carries the callable
ID instead of an export name:

```text
BridgeCallPayload (targetKind = 2):
  u32  callId       — monotonic, same counter as global bridge calls
  u8   targetKind   — 2 = callable
  u32  callableId   — handle from the per-run table
  ValueBlob        args   (one blob holding the argument array)
```

CPU budget bracketing (`leave()` / `enter()`) applies exactly as for global
calls: host-side execution time does not count against the sandbox budget.

### 15.4 TypeScript side: dispatch and cleanup

The `drainUntilResult` loop in `client.ts` gains a `targetKind === 2` branch:

```ts
case 2: {  // callable ref
  const fn = callableHandles.get(call.callableId)
  if (fn === undefined) {
    // unknown handle — send ERR_HOST_BRIDGE response
  } else {
    const result = await fn(...call.args)
    // encode and send BridgeResponse
  }
  break
}
```

The `callableHandles` map is created at the start of each run alongside the
dispatcher, and discarded when the run's `Result` frame arrives.

### 15.5 Nested callables

The result of a callable method call is itself serialized as a value blob.
This means a callable can return another callable, and the sandbox can chain
method calls:

```js
// sandbox code
const conn = await db.connect()
const rows = await conn.query('SELECT * FROM users')
await conn.close()
export default rows
```

Each step is one additional bridge round-trip. Deep chains add latency but
work correctly — callables returned from callables get fresh IDs in the same
per-run table.

### 15.6 What callable handles are not

- **Not a general object-capability system.** Handles are one-shot
  per-run and cannot be passed to other runs or serialised into exports.
  `export default someHandleObject` will export the plain marker
  `{ __iso4_fn__: 42 }`, not a live stub — the export validator rejects
  it (or strips it silently, TBD).
- **Not a replacement for well-designed globals.** For most AI-agent use
  cases, a flat API that returns processed data (`searchWeb`, `readFile`,
  `queryDB`) is cleaner than returning method-bearing objects. Callable
  handles exist for cases where the returned shape is out of the host
  author's control (e.g. wrapping an existing library that returns a cursor
  or a stream handle).
- **Not persistent across runs.** Two `prefix.call()` runs cannot share
  callable handles. Each run has its own isolated handle table.

---

## 16. Async context (`AsyncLocalStorage`)

Sandboxed code can carry an ambient value across `await` points — a request
or trace id, a durable-workflow step key, "what context am I running in" —
without threading it through every function signature, and without concurrent
async chains mis-attributing each other's context.

### 16.1 Surface

A minimal, Node-compatible subset of `AsyncLocalStorage`, imported the same way
as in Node:

```js
import { AsyncLocalStorage } from 'node:async_hooks'

const als = new AsyncLocalStorage()
als.run(store, callback, ...args) // run callback with `store` as the current
                                  // value; auto-restores on scope exit
als.getStore()                    // read the current value (or undefined)
```

Only `run` and `getStore` are implemented — the concurrency-safe core. `run`
already takes a callback, so it scopes cleanly and composes for nested use.
`enterWith`/`exit`/`disable`/`snapshot` are intentionally omitted (`enterWith`
in particular is unsafe under concurrent branches and unnecessary when a
callback boundary exists). They can be added later if a concrete need appears.

The canonical use case is a durable-workflow `step.do(name, fn)` shim: each
nested step appends a segment to a key held in an `AsyncLocalStorage`, so a
step nested inside another produces `parent/child` and the same step name used
elsewhere never collides.

### 16.2 Mechanism

Built on V8's **continuation-preserved embedder data** (CPED) — the same
primitive modern Node's `AsyncContextFrame` uses, exposed by the `v8` crate as
`Context::{Get,Set}ContinuationPreservedEmbedderData`. V8 automatically saves
the CPED slot with each promise continuation and restores it when that
continuation runs, so the ambient value follows `async`/`await` chains and
concurrent chains stay isolated.

The runtime installs two native functions (get/set the CPED slot) and hands
them to a small JS factory that returns the `AsyncLocalStorage` class closing
over them. The class is stashed on `globalThis` under `Symbol.for(...)`; the
built-in `node:async_hooks` module re-exports it. The native get/set are never
exposed to user code — they live only in the factory closure. Contexts are
singly-linked frames (`{ parent, instance, value }`) carried in the CPED slot,
built from object literals and read by own-property access, so user code
tampering with builtin prototypes cannot subvert propagation.

**No promise hooks are registered.** A run that never constructs an
`AsyncLocalStorage` pays nothing beyond V8's own (cheap) CPED bookkeeping. The
per-`await` cost of using it is small in-sandbox JS time, billed to
`cpuTimeMs`/`wallTimeMs` like any other work — never to the bridge-call budget.

### 16.3 Interaction with the rest of the model

- **Always available at run time, no opt-in flag.** Because it registers no
  hooks, it can be always-on like `console`; matches Node's "importable
  always, cheap unless used" behavior.
- **Per-run isolation.** State lives in the per-run isolate's CPED slot and
  resets between runs with everything else.
- **Only `await`-based async is covered.** CPED propagates across promise
  continuations, not timers/callbacks — and the sandbox has neither
  (limitations §7.2, §7.8), so this covers the entire async surface.
- **Available in prefix code too.** `node:async_hooks` resolves while a
  prefix evaluates, so the workerd shape works: create the instance at
  module scope, call `run()` inside the exported handler. The class lives
  in the build-time startup snapshot; a frame set during cold start, outside
  any run, carries token 0, so a continuation created there and resumed
  later attributes to whichever run's turn executes it. Only prefix-authored
  state is visible that way, which module scope shares anyway. (The old
  prefix-stage refusal was a leftover of the runtime-snapshot era.)

### 16.4 `prepare()` does not validate the prefix

`prepare()` boots no isolate. It checks what the host can check without
running anything — global names (`names.ts`), the import shape, option
ranges — and stores the source. The prefix is first compiled, instantiated
and evaluated when a run cold-starts an instance, and a broken prefix
(syntax error, unresolved import such as `node:fs`, throwing
top-level code, a bridge call, a never-settling await, a blown warm-up
budget) fails that run with the matching code: `ERR_USER_CODE`,
`ERR_MODULE_NOT_FOUND`, `ERR_IMPORT`, `ERR_PREFIX_BRIDGE_CALL`,
`ERR_PREFIX_DID_NOT_SETTLE`, `ERR_WARMUP_LIMIT`. Runs that joined the
instance while it was cold-starting get the same failure. Every failure in
that list except `ERR_WARMUP_LIMIT` (and `ERR_MEMORY_LIMIT` during warm-up)
carries `stage: 'prefix'`, which is how a caller tells a broken prefix from
broken run code without parsing the stack.

**A broken prefix is remembered.** When the cold start fails with one of
the prefix's own, repeatable errors — `ERR_USER_CODE`, `ERR_MODULE_NOT_FOUND`,
`ERR_IMPORT`, `ERR_PREFIX_BRIDGE_CALL`, `ERR_PREFIX_DID_NOT_SETTLE` — the
runtime's prefix store swaps the entry for the failure itself (source and
global blobs are dropped, the stored message and stack are clamped like the
wire's, any resident instances of the prefix are dropped) and refuses every
later `PrefixRun` with the setup error `ERR_PREFIX_BROKEN`, `cause` = the
stored failure, without booting an isolate. The mark lives in the runtime because only it knows the
stage; the client caches it (`prefix.status === 'broken'`, `prefix.error`)
from the first result or refusal it sees and throws locally after that. The
prefix stays `alive` and host-owned: `dispose()` still works and wins over
the mark, and the only retry is a new `prepare()`. Load-dependent failures —
`ERR_WARMUP_LIMIT` (the 1 s wall half depends on load) and
`ERR_MEMORY_LIMIT` — never mark; the next run cold-starts again. A prefix
that fails on `Math.random()` is the one accepted false positive; §11.3
already discourages nondeterministic prefixes. workerd keeps the same
`permanentException` on a Worker whose startup failed; Node's
`vm.SourceTextModule` keeps `status: 'errored'` plus `module.error`.

Before 2026-10-16, `prepare()` evaluated the prefix
once in a throwaway isolate and rejected a bad one up front. That bought a
clean error at deploy time for the price of a full isolate boot per
`prepare()` whose result nothing reused — the first run booted again and
evaluated the prefix again. Checking that code is valid is an application
concern (a save pipeline parses with `oxc`; a deploy step does one trial
run), not the engine's: the trial run's instance stays warm, so it is the
cheaper check as well. The same codes surface either way; only where they
surface moved.

```ts
const prefix = await sandbox.prepare({ id: 'checkout', code })
// Call a side-effect-free export; a prefix failure carries `stage: 'prefix'`.
const check = await prefix.call({ export: 'ready' })
if (!check.ok && check.error.stage === 'prefix') throw new Error(`broken prefix: ${check.error.message}`)
```
## 17. Pool supervisor (`iso4-pool`)

`iso4-pool` is a library without V8, and the program `iso4-supervisor` over it,
which keeps one `iso4-v8` child for one app: every `createSandbox()` of the app
joins it, or gets one of its own where the app is not certain. The library holds the
pool directory helpers, the `Pool` that runs one child per key on demand (across
a restart of the supervisor) and shares out the container's memory, and the hang
detector. **The memory of all children together has a limit** where the container
has one, in three steps: from 90% of it no new isolates and no new children, and
idle memory is asked back; from 95% the child with the most memory is ended. The
last step takes some milliseconds, so a small container that fills very fast can
still run out (below). Each child pushes a `StatsPush` to its supervisor peers
every tick (`--tick-ms`, `docs/protocol.md` §5.11): its RSS, the bytes its idle
instances hold, the largest memory cap of the isolates it holds, their count, its
run count, how long no run has been in flight (background work after a result is
not idle, a refused run does not count), the age and wall cap of every turn
running now, and a short status text. The first two are the decider's input; the
idle time ends a child; the turns let a supervisor tell a stuck child from a
busy one; the text is for people only. The push has its own thread and waits
on no turn.

- **The program.** `iso4-supervisor` runs a pool of one child without a key and
  tells the sandbox objects of one app about it over `ctl.sock` in the pool
  directory (`docs/protocol.md` §9). They tell it only who they are, in one
  message. A host starts it with the environment of a child. It checks that the
  host is its parent, starts itself anew in a session of its own and lets the
  first process end, so the host has no child left to collect. A host that is
  process 1 is where orphans go; there it stays the host's child. If only the main
  process is process 1 and a worker starts it, it leaves the worker all the same,
  so that the end of that worker with all its children does not take it along. The
  price is one dead process under process 1 once the app's sandboxes end. It
  closes every descriptor it inherited but the first three. Its stdout carries
  the lines of the start and is closed after them; stderr is the host's.
- **One program per directory.** It holds the lock of the file `owner.lock` as
  long as it lives, taken without waiting; a second one says that one runs and
  ends. A lock on a file that is no longer the one in the directory counts for
  nothing, since the directory was removed meanwhile. The child has no copy of
  the lock, so a supervisor that dies leaves it free. The lock comes on top of
  the incarnations below and replaces nothing of them.
- **Which app a host belongs to** (`app.rs`) is worked out only when the host asks
  to share (`--shared-in`), as every `createSandbox()` does. The program reads the
  command line, the start environment, the start time and the working directory of
  its parent and the parent's parent itself, and takes from the host only what no
  other process can see. The rule: sharing too little is allowed, sharing between
  two apps never.
  - A process without a main script (`node -e`, stdin) shares nothing.
  - A process that Node's `cluster` did not start (no `NODE_UNIQUE_ID` in its
    start environment) is a main process of its own, with all its threads. A
    thread finds the main script on the command line. If the process
    has other options than the thread, each must have the form `--name=value`: the
    value of any other could be taken for the script.
  - A cluster worker belongs to the process that started it if both have the same
    main script, or two that lie in one package: the same nearest `package.json`
    and no `node_modules` in either real path. A process manager is installed in
    `node_modules`, so its wrapper file does not make its apps one. For a script
    without its extension, which Node adds, the real path is that of its directory
    with the name. A program that starts several apps from one file of its own
    counts as one app. So does a manager started with a relative path and without
    `PWD` in its environment that then goes into the directory of an app with a file
    of the same name: start such a manager with its full path. If there is a `PWD`
    and it leads to another file of that name, nothing is shared. Both processes must also run the same program file, or the
    parent is a shell or a tool whose command line only looks alike, and the parent
    must have no `NODE_UNIQUE_ID` in its own start environment, or it is a worker
    that passed the variable on.
  - PM2 runs all apps under one process and one script. There `unique_id`, `name`,
    `namespace` and `pm_exec_path` count too. They are read from `pm2_env` in the
    worker's start environment, not taken from the host, and all must be there.
  - Anything else shares nothing: a script that cannot be told from the command
    line, which a changed `process.title` overwrites, or a main process that is
    gone.
- **An app's directory** is `iso4-` and 16 characters of a SHA-256 over the boot
  id, the pid namespace, the user, the main process's pid and start time and its
  main script's real path or, under PM2, those four values. The script keeps apart
  what a manager starts that goes from one app's directory to the next, since a
  relative one is taken from where the main process is now. An app that changes
  its own directory after a start with a relative script therefore shares nothing
  with its workers and threads. If a link to the current release moves while
  workers are replaced, the new ones get a second backend, and the old one ends
  with the old workers. It lies in the system's temporary directory, where
  others may write. So an existing one is used only if it is a directory, not a
  link, belongs to the user and gives nobody else any right; else nothing is
  shared, and it is not touched. For the same reason the temporary directory and
  all above it must belong to root or the user, and be sticky where others may
  write: then nobody can put another directory in its place later.
- **Nobody goes by the path twice.** Another user who can move the directory
  could put one of their own at its path, and a member must never hand its code to
  a program of another user. So each side opens the directory once, refuses a
  link, looks at the owner and the rights of what it has opened, and reaches
  everything through that. The supervisor makes it its working directory and uses
  relative paths, and so does the child, which gets no descriptor of it. The host
  uses `/proc/self/fd/<n>/…` and starts every supervisor in it, also one that
  replaces another. It closes it once nothing can connect any more. To remove it,
  both take the path it has now, and only if the same directory is there. With a
  host that goes by a descriptor (`--by-descriptor`) the temporary directory may
  then be one where others can replace entries; its owner and that of all above it
  still count. Without `/proc`, on macOS for one, the host goes by the path, and
  the rule above stays. To be disturbed is accepted: the next member finds another
  directory at the path and shares nothing, or starts a second backend.
- **A directory says whose it is.** Another user could also put the directory of
  another app of the same user there, whose owner and rights are right. So the
  file `app` holds the app's name, for a directory of `--shared-in` its own name
  and for a private one a random one. A supervisor takes no directory of another
  app, and none without a name that already holds something. A member names its app
  when it joins and is refused by a supervisor of another.
- **One secret per directory,** the descriptor token (`docs/protocol.md` §5.1),
  so that every member reads what another one wrote. It lies in the file `token`,
  owner-only, before the first member is told it, and a later supervisor reads it
  there. If there is none, that of the first member that knows one is taken, else
  16 random bytes. It is in no argument, environment or log line. On Linux a
  locked child cannot open the file (§1.2); it can see that it exists and its
  size, which is always the same.
  If a supervisor finds a child but no whole secret, it ends that child before it
  lets anybody join, and starts a new one: the warm copies in the old one know a
  secret that new members do not. Its runs are lost, as in a crash. It does so too if
  the one before died before its first member joined. The secret may then be another
  one. A member drops its connections in that case, and what it kept to prepare
  again gets the new brand key, and with it a new code hash.
- **What a member brings and takes over.** It names only the settings that its
  caller set (`memoryBudgetMb`, `hostReserveMb`, `binaryPath`). The first member's
  values count, with the defaults for what it left out. Everybody else takes them
  from `Welcome`, also for its own warnings and the next supervisor. Another value
  rejects `createSandbox()` with a `TypeError` that names the option and both
  values; another package version with `ERR_VERSION_MISMATCH`. Neither starts
  anything or touches the others. The values lie in the file `settings`, and a
  later supervisor goes by them as long as a child's directory is left, whoever
  starts it. If they cannot be read then, it ends the child, since nobody knows
  how it was started, and starts a new one with the OS sandbox on. `binaryPath` is resolved once, at the first start, so a link that
  moves changes nothing for a running backend.
- **One lock for all.** `ISO4_NO_OS_SANDBOX` (§1.2) is such a setting too, but
  every member names it, set or not: nobody may get a process that is not locked
  without having asked for that, nor the other way round. What the variable was at
  `createSandbox()` counts for a sandbox as long as it lives, also for the
  supervisors it starts later, and the supervisor hands each child the recorded
  value.
- **A process of another version is left alone.** The first line of `settings` is
  the package version, in every version. A supervisor that finds that of another one
  while a child lives could neither go on with it nor know how. It ends and touches
  nothing, `createSandbox()` fails with `ERR_VERSION_MISMATCH`, and the members of
  the other version start one that takes the child over. If the child is dead, any
  version may start.
- **When nothing is shared.** If the program says `unclear`, the host cannot
  verify the directory, or its supervisor belongs to another app, the sandbox
  gets a directory and a process of its own, without a word: wrongly apart costs
  memory, wrongly together would hand code to a stranger. The host never connects
  to a directory that failed its check.
- **It ends with the last member.** When the last host closes its side, ends or
  is killed, the program removes `ctl.sock`, kills the child, reaps it, removes
  the pool directory with `owner.lock` as the last file and only then closes its
  own side. Whoever waits for an answer meanwhile gets none and starts over. It
  ends the same way if the main process, known by pid and start time, is gone, or
  if nobody joins for 10 s after its start. The connection of any other member
  that leaves is closed at once. A shared one that finds a child's directory from an
  earlier supervisor does not end for want of members in its first 500 ms, unless it
  had to start a new child: the others may not be back yet, and their runs go on in
  that child. While the child reports runs in flight it goes on waiting, up to 10 s
  after its start, for a member that is held up by its own code. So only then the
  `dispose()` of the last member that is there takes longer. Killed itself, it leaves the child running for
  the next one on the same directory; so does one that finds a newer one there. It
  removes the directory only under `incarnation.lock` and while the number in it
  is its own. If a child could not be ended, all but `ctl.sock` stays, for the
  next one to find it.
- **A host that meets it at its beginning or end** finds a directory whose
  `ctl.sock` is not there yet or no more. It starts over, after 10 ms, doubling to
  250 ms, for up to 15 s, longer than a supervisor waits for its first member.
- **`dispose()` leaves.** For the last member it returns once the process, the
  supervisor and the directory are gone; for any other at once, and its prepared
  code goes with its last connection (§11.3). If the supervisor dies meanwhile, the
  member starts one and leaves again, since only a supervisor knows who else is
  there. A supervisor counts as alive only if it answers: one that is just dying
  still takes connections. If `ctl.sock` is missing, one is ending or beginning, or
  died as it ended: the member waits up to 1 s for the directory to go or the
  socket to come, then takes it for dead. If the socket comes, a new supervisor
  answers, which may have no member yet: the leaving one joins it once and
  leaves again, so that it ends if nobody else is there.
- **The hosts replace it when it dies** (`supervisor.ts`), every member by itself:
  one of them gets the directory, the others are told that one runs, and join it.
  They pass on the app's name, its main process and its settings. It happens
  at once, and after a
  start that failed in 250 ms, doubling to 30 s. Calls go on meanwhile and the
  next supervisor takes the child over; a new child has to wait for it, and
  after 10 s without one so do runs that need a new isolate (the lease below).
  If the pool directory is gone, because nobody connected in time, the next one
  gets a new directory and starts a new child.
  If none can be started when the host of a private backend is done, the host
  kills the child itself, and only if the process with its pid still has the start
  time that the child's `process` file names. It does not touch the child or the
  directory of a shared one: others may use them. A host that exits without a
  supervisor removes the pool directory if the backend is private or it is the
  main thread of the app's main process, and the child ends by its own look at
  that process.
- **When the main process is gone** its end was the end of the backend. A member in
  another process looks for it by pid and start time before it starts a
  supervisor. It then tries no more, and its calls fail with
  `ERR_CHILD_UNREACHABLE` until `dispose()`, which removes what is left of the
  directory.
- **It keeps the child wanted.** It wakes it at the start and after every end,
  and the pool waits as below. While an old process blocks the start it
  looks again every 5 s; without a thread for the child it tries again after
  250 ms, doubling to 30 s. While the container has no free memory for a child
  it tries again every 250 ms: that is no failure. It says so to the host, and
  apart whether memory is the reason.
- **A call waits at most 10 s for a process held up by repeated crashes**
  (`process-keeper.ts`), also in the run queue. The 10 s begin when `run()` or
  `prefix.call()` first waits while the next process is held up, and are never
  given anew. If they are over while repeated crashes hold up the next process,
  the call fails with `ERR_CHILD_UNREACHABLE` and `started: false` and is never
  sent; if by then the start fails for another reason, such as no memory, with
  that one. While there is a process, a call in the queue waits for its turn as
  ever. After a process that ended on purpose, or a first crash, the 10 s end no
  wait: the next process starts at once. They count again if crashes repeat
  after that. `prepare()` waits for the next process without this limit.
- **Directory layout.** `incarnation` (taken under `incarnation.lock`) at
  the top, and of the program `owner.lock`, `app`, `token`, `settings` and `ctl.sock`; one
  directory per child, named by its id, holding the child's `key`, `lock` and `process` files, its `sock` and its `crash` file (the
  fatal line, `crates/server/src/crash.rs`). The pool directory must be on a
  local file system of the machine, since the pool relies on `flock`. A child
  directory is created owner-only; creating one that already exists fails.
- **Child ids never repeat within a pool directory.** An id is
  `<incarnation>.<n>`: `Layout::next_incarnation` takes the next number
  recorded in the directory, and `Incarnation::next_child` counts `n` up
  from 1 within it. On `--id` and in `Hello` it is one `u64`: the
  incarnation in the upper 32 bits, `n` in the lower.
- **No torn files.** The `incarnation` file is written to a temporary
  file, synced, renamed into place, and the directory synced, so a crash
  leaves the old contents or the new. If only that last sync fails, it is
  logged and the new number stands.
- **The key file says whose child it is.** It holds the key's length (`u32`,
  big-endian), the key and zeros, always 204 bytes in all, so that its size
  does not tell keys apart (§1.2). The pool writes it, read-only, before it
  starts the process. A key is 1 to 200 bytes, the limit of `--key`
  (`docs/protocol.md` §5.2), without a zero byte; the pool refuses any other
  and never cuts one. A file that is not exactly of this form counts as
  unreadable. What a locked child can do to the file is in §1.2.
- **The lock file says whether the child lives.** Before the spawn the pool
  creates it, empty and read-only, takes its `flock` and hands the open file to
  the child as stdin, keeping no copy. The child never closes it, so the kernel
  holds the lock until the process is gone, whatever becomes of the supervisor.
- **The process file says which process it is.** The pool writes it right
  after the spawn, read-only and 56 bytes long: pid, start time, pid
  namespace and boot id. A pid and a start time only name a process within one
  boot and one container, and the directory may outlive both, so a file from
  another boot or namespace names no process here, and nothing is signalled.
  The same goes for a pid with another start time. On macOS the start time is
  the wall clock and tells boots apart itself. If the file cannot be written
  the child is killed and the start has failed. What a locked child can do to
  these files is in §1.2.
- **An earlier child is gone only if nothing shows life:** its lock is free, its
  socket is missing or refuses, and the `process` file names no living process.
  Any one sign wins, since code that escaped the sandbox can close the lock's
  descriptor. Without a `lock` file no child was started. A lock that cannot be
  tried or a socket that fails in another way shows nothing, so the child may
  live.
- **One child may have no key.** `Pool::wake_without_key` starts it, for code
  that names none. It runs nothing that carries a key, counts in
  `max_children`, is adopted after a restart like the others and has no idle
  end. Its key file has length 0; `PoolEvent::key` is empty for it.
- **One child per key, started on demand.** `Pool::wake(key)` makes sure the
  key has a child or gets one; nothing else starts one. Each key with a
  child has a thread of its own, so a slow or crashing key delays no other.
  The thread starts the child with the key, the environment of §1.2 and the
  host's stderr, connects as its supervisor with the pool's incarnation, and
  reports it ready after the child's `Hello`. A child whose `Hello` names
  another key or none is killed. A child without a valid `Hello` 10 s after
  its start, or one that closes the connection and is still there 2 s later,
  is killed; the pool never signals a process it has not just seen running.
  Dropping the pool kills all children at once and returns once they are
  reaped.
- **A wake is used up by the start it caused.** If that child dies before it
  is ready, the event says so and the host wakes again. A wake while a child
  starts does nothing. One while the old child ends is noted, and the next
  child starts, under a new id, only once the old process is reaped.
- **A key never gets a second process.** An old process that may still run
  blocks its key: one that outlives SIGKILL for 5 s, one that cannot be ended
  because the owner of the directory is not readable, an earlier child that
  is not gone, does not answer and is not named by its `process` file, or one
  that an error on the supervisor's side kept the pool from asking. If another
  earlier child of the key could be adopted, it is not served beside such a one:
  it is left too, neither ended nor adopted, and its runs go on. Only what is
  still there at the end of a look counts. The key
  keeps its place in `max_children` and other keys are not touched. A wake is
  refused with an error of its own for 5 s after the last look; a later one
  looks once more, and either the next child starts or an event says that the
  key is still blocked. Only a wake makes the pool look again, also when the
  process has long ended, and only the first look is logged. Dropping the pool
  tries once more to end such a process, also one found during the drop, then
  leaves it.
- **A repeated failure makes the next start wait.** Starts that failed and
  crashes count apart; a crash is any end after the child was ready but a stop
  and an idle end, so also one that hung or was ended for the container's
  memory. The first crash has no wait, the second 250 ms, doubling to 30 s; 10
  minutes without a crash, with a child or without, start that over. Starts
  that failed wait from the first one on: 250 ms, doubling to 30 s, until a
  start works or the key has had no child and no failure for 10 minutes. A wake
  before the wait is over starts the child when it is. A new supervisor
  begins without these counts. Failures of at most 1,024 keys without a child
  are remembered; above that the oldest is forgotten.
- **`max_children` bounds the keys with a child.** It has no default. Above
  it a new key is refused, and no child is ended to make room. A key that
  waits after a failure without a wake takes no room.
- **Without free memory no child starts.** `wake` then refuses a key without a
  child, with an error of its own; a key with a child, or with one being
  started, is answered as ever. A start that comes later than its wake (after
  the wait of a failure, or after an idle end) is checked again at that moment.
  Without room it does not happen: the event says so, it is no failure and has
  no wait after it, and the host wakes again.
- **An idle child is drained, never just killed.** After 120 s without a run
  (`idleMs` of the push; background work is a run) and without a wake, the
  pool sends `Drain` (`docs/protocol.md` §5.12). A busy child stays, and a
  wake noted meanwhile counts as use. A drained one is reported so that the
  host closes its connections to it, and the child exits. If it is still there
  2 s later it is killed: it has confirmed that nothing runs and takes no new
  run. Without an answer for 10 s the key counts as ready again and as just
  used, and nothing is signalled. A `drained` that comes later still counts, and
  until some answer comes no other `Drain` goes out: a child that never answers
  is not ended for being idle.
  An idle end has no wait after it; a crash before the exit stays a crash.
  Grants and the hang detector go on throughout.
- **The children get the host's own numbers.** `ChildProgram` names the
  binary, the memory budget and the host reserve, and the process whose end
  ends the children. That one is known by its pid and its start time
  (`--node-pid`, `--node-start`), so a later process with its pid never keeps
  a child alive. A child with that watch also ends once nobody, no supervisor
  either, has been connected for 30 s. The directory, now without a process, stays until
  the next member joins or the main process starts again.
- **`--cores` is the CPU threads the container may use minus one,** at least
  1, so that one stays for the host. A pool with one child can leave it all of
  them (`all_cores`). On Linux that counts the CPU quota and
  the affinity mask, not the machine. With a single thread a child still
  gets one core, so one key can take the only slot. The children share the
  CPU without any other rule between them.
- **A restart adopts the live children.** A supervisor that is itself killed
  leaves its children running, for the next supervisor on the same directory or
  until nobody has been connected to them for 30 s. `Pool::start` reads the key files there and
  gives each key found a thread, without waiting for any. A key file that
  cannot be read for a reason that may pass fails the start. No child is
  touched then, and the new incarnation is recorded only after every step that
  can fail, so a supervisor that still runs keeps the directory. More keys than
  `max_children` are all adopted; new ones are refused until there is room. The
  thread connects to the children of its key, newest first, and chooses the
  first one that completes the handshake under its own version and answers
  `ListPrefixes`. Then it kills the others as surplus, and adopts the chosen
  one only once none of them is left; it reports the prefixes with the
  adoption. If it can adopt none, it kills them (another version, no answer in
  10 s), and a new child starts only if a wake came. One that lives and takes
  no connection may still be starting: it is waited for as long as for an
  answer, then killed if its `process` file names it, else it blocks its key.
  An error in connecting that is not the child's doing (no free descriptor,
  say) is waited out as long, and if one occurred the child is not killed for
  taking no connection: it is adopted or blocks its key. After such an error
  in the handshake itself (no memory to send, say) the connection is given up
  and the child is left: it blocks its key, or is surplus if another child of
  the key was chosen and still lives. The directory of a child that is gone is
  removed at once, whatever is in it. None of these ends counts toward the wait.
- **What has no key file is cleaned up** on one more thread: a process that
  answers on the `sock` or that the `process` file names is ended like a
  surplus child, then the directory goes. One that may live and cannot be
  ended is logged and left.
- **An adopted child is known by its pid and start time.** The pid comes
  from the socket (`SO_PEERCRED`, on macOS `LOCAL_PEERPID`), the start time
  from the process record, and both are compared again just before every
  kill. It is over once that process is gone and its lock is free. A process
  that cannot be confirmed this way (another pid namespace, say) is neither
  adopted nor killed: it is logged, its directory stays and its key is blocked.
  The exit status of an adopted child is unknown.
- **One supervisor owns the directory: the one with the highest
  incarnation.** A pool takes one incarnation, which all its children share.
  It checks the recorded number, under its lock, before it starts a child
  and before it kills one and removes its directory. If the number is higher
  than its own it does neither: it reports each key as taken over and
  refuses further wakes. If the number is lower or unreadable it does
  neither as well, and logs it. So an old supervisor that wakes up late
  cannot harm the adopted children. The keys take the lock shared, since a
  kill under it can last 5 s; only taking the next incarnation excludes
  them. Nobody waits long for it: while another supervisor holds it, a start is
  put off for up to 2 s and then fails, and a child to be ended is left after
  2 s. While the pool is the newest, a frame that cannot be read ends the child,
  and so does a lost connection, except after a standstill (below).
- **A stuck child is ended.** There is no ping: the child's
  `StatsPush`es are its sign of life, from the moment it is ready or
  adopted. It is stuck after 5 s without one, or once a push shows a turn
  more than 2 s over its wall cap. It gets SIGABRT, so its crash file names
  the signal, and SIGKILL if it is still there 2 s later; the next start
  waits as after any other failure. An idle child has no turn and keeps
  pushing, and so does a draining one.
- **A standstill of the supervisor is not the child's fault.** The thread of a
  key looks at the clock at least every 50 ms while it waits; more than 1 s
  between two looks means that the supervisor did not run. If the time for the
  handshake runs out or the child closes the connection, and there was such a
  step between the opening and that moment, the handshake starts over with a new
  connection and a new wait, in three tries at most per look at the key. After
  that it counts as a child that does not answer. Without such a step the child
  is ended when its time runs out, whatever bytes came in.
- **A ready child is connected again after a standstill.** A child hangs up on
  a supervisor that reads nothing: once the socket is full (after more than a
  minute of pushes) and takes nothing for 5 s. If the connection is lost after a
  standstill, and nothing showed since that it had survived it, the pool takes
  the child over anew like one from before a restart: only the same process with
  the same key, with a new grant, and in three tries at most per lost
  connection. Its runs go on and no event is sent. If that fails the child is
  ended; if an error on the supervisor's side is the cause it blocks its key; if
  a newer supervisor has the directory it is left alone.
- **A pause is not a hang.** Silence counts only while the supervisor itself
  runs. After more than 1 s between two pushes, and after a start or an adoption, an
  old turn counts only once pushes came for 2 s more, since its age includes
  the pause; further gaps do not start those 2 s over while the turn stays
  old.
- **Two healthy turns can still count as stuck,** and their child is ended:
  one long native call (a search in a huge string, say), which no limit
  interrupts, once it is 2 s over the wall cap; and background work, which
  has a CPU limit but no wall deadline, on a machine so busy that the turn
  passes its reported cap before it has used that CPU time.
- **An end is reported once the process is reaped and its directory
  removed:** the cause, the wait before the next start, whether a run is to
  blame (no for a child that never was ready, was idle or was stopped before it
  crashed, otherwise unknown), and the first 1,024 bytes of its `crash` file, or that
  it is empty or missing. Those bytes are untrusted: code that escaped the
  sandbox can write to the file. Nothing is decided from them. A process
  that could not be ended is reported as blocking its key, and its directory
  stays. A directory that cannot be removed is logged and left. Its
  key is removed first, so a later supervisor cleans it up without reporting the
  end again, unless the key could not be removed either.
- **A child notes what it runs in a table that outlives it**
  (`crates/types/src/activity.rs`), 64,536 bytes in all: per prefix how
  many runs it has, each run of one-off code, and for each core thread whose turn it
  is. The child writes it with plain memory writes, without a lock or a system
  call, and the pool reads it once the process is gone. On Linux it is a
  memory file (`memfd`) of a sealed size that both lock in memory, so no turn
  waits for a disk; the child maps it before its own lock-down and closes the
  descriptor. Elsewhere it is an owner-only file `activity` in the child's
  directory, whose writes can wait for a disk. A child without a table (no
  memory may be locked, say) runs like any other, and that is logged. An
  adopted child's is out of reach: it ends without one. The system's limit on
  locked memory (`RLIMIT_MEMLOCK`) bounds how many children of one pool have a
  table: 128 at 8 MiB.
- **What the table covers.** A run counts from its admission to its end, so
  also while it waits, and with its `waitUntil` work; an instance's turns also
  count while it starts, does idle work or is torn down. Work of V8's
  helper threads, of the socket threads and of the start is nobody's. There is
  room for 256 prefixes, 128 one-off runs and 256 core threads; what finds
  none is counted, and an entry that was half written, that makes no sense or
  that names nobody any more counts as unavailable. So do all entries and turns
  of one prefix or one-off run whose entries contradict each other.
- **A death nobody wanted leaves one crash record** (`crates/pool/src/record.rs`):
  one line on the supervisor's stderr, `[iso4-pool] crash-record ` and a JSON
  object of at most 3 KiB with always the same fields:
  - `time`: when the end was seen, in ms since 1970; `child`: its id;
  - `reason`: `signal`, `exit`, `unknown` (an adopted child's status),
    `hang-silent` or `hang-turn` (stuck, above), `container-full`; `exitCode`
    and `signal`: numbers or null;
  - `claimedCause`: the cause its crash line names, if it is a known one,
    else null;
  - `culprit`: `false` before the child was ready, else `"unknown"`. Never
    `true`: nothing the host sees proves it;
  - `activity`: null if there is no table to read, else `programs`, each with
    `program` (the prefix id, null for one-off code), `version` (the prefix
    hash, or the first 16 bytes of the SHA-256 of the one-off's source),
    `running` and `onCpu` (runs and core threads), those on a core first; `more` (what did
    not fit into the line or the table) and `unavailable`.

  A child that crashes on its way to an idle end still has one, and counts as a
  crash. So does one that had crashed when the stop came, but its end is still
  reported as a stop. A child that ends idle, on a stop, as surplus, for its
  version or after the supervisor gave it up over its connection leaves none, and
  neither does an old directory in which nothing shows that a child ran: no whole
  `process` file, no socket and nothing in its crash file. So a child whose
  supervisor failed while starting it can end without one. The table and the
  crash line are untrusted like the crash file: they are shown, and nothing is
  decided from them. Ids are escaped to printable ASCII, so none can start a
  line. The key is never in a record. A child shares the supervisor's stderr,
  so code that escaped the sandbox can write a line there that looks like one.
- **Logging holds nothing up.** One thread writes the log lines. If stderr is
  not read, up to 1,024 lines wait; further ones are dropped, and the next that
  gets through says how many, and how many of them were crash records. Lines
  still waiting when the process ends are lost.
- **A child holds a memory ceiling on a lease.** The pool sends each child a
  `Grant` (`docs/protocol.md` §5.15) every tick, but none while the container's
  memory cannot be read (below): a ceiling in bytes, and a lease of 10 s. A run
  that needs a new isolate is refused with `ERR_CAPACITY_MEMORY` if the child's
  RSS plus the caps still starting plus its own cap would cross the ceiling, or
  once the lease ran out. Warm instances serve either way, so a silent
  supervisor costs the runs that need a new isolate and no others; the next grant
  ends that, also after a pause of the machine. A ceiling of 0 refuses new isolates also where the
  child cannot read its RSS; any other one is off then. The child's own lines
  (§13.2.1) stay on beside it. RSS
  counts memory outside V8 too, but only once it is used, and only a new isolate
  is checked.
- **The first grant comes before ready.** After the handshake the pool sends
  the grant, then a `ListPrefixes`, and reports the child ready or adopted
  only after the answer, which has to come within half a lease. The child
  handles frames in order, so every run sent after that report meets the
  ceiling. At an adoption both are sent once more after the other old children
  were looked at, which can outlast a lease; until then the child may refuse
  new isolates.
- **A child may hold what it holds now plus all free room.** Free room is the
  line minus the container's use (both below); at or above the line there is
  none, and then every ceiling is 0: a child may hold less by now than it last
  reported, and that memory may be taken. No ceiling is over the line, for the
  same reason. No part is set aside per key, and nothing is held back for the
  cap of a run, since the child adds that itself before it compares. A child
  whose memory is not known yet, because it was just started or adopted, gets
  the free room alone until its first push with an RSS. If a child cannot read
  its RSS, its last known one stays. Several children may be let into
  the same room at once, so together they can pass the line.
- **One thread reads the container's memory every tick**, looks in between
  whether the container is nearly full (below), and works out the
  ceilings from it and the newest push of each child; no child can hold it up.
  Each key's thread sends its child the newest ceiling. The first reading is
  taken before the pool takes its incarnation, so one that hangs keeps no other
  supervisor from the directory, and the pool does not start without this
  thread. Dropping the pool ends it, waiting at most 2 s for a reading that
  hangs; after that the thread stays until its read returns.
- **Without a reading nobody gets room.** While readings fail no ceiling is
  sent, nor one from a reading more than 1 s old, so each lease runs out by
  itself: warm instances keep serving and no child starts an isolate. No child
  starts once the last good reading is over 10 s old. A child that is at its
  handshake meanwhile gets a lease that is already over, since one without
  any grant would start isolates freely. The next good reading ends all that.
  The log says once that it began and once that it is over.
- **The container's memory is read from its cgroup,** limit and use anew at
  each reading, since a container can be resized while it runs. On v2 that is
  the process's own group (`/proc/self/cgroup`), or the root of
  `/sys/fs/cgroup` if the own group has no limit; then v1. On v1 only the root
  of the memory mount is read. If the own group cannot be found out, there is
  no reading, rather than one without its limit. A limit set only on a group
  between those two is not seen, nor is a tighter one above an own group that
  has a limit. The limit is capped by the machine's total, and the line is 90%
  of it, without a host reserve: the use already counts the host. The use is
  what the kernel counts, minus the inactive file cache, which the kernel drops
  when it needs room. It is an estimate: the kernel's cache numbers can lag by
  about 0.5 MiB per CPU of the machine. It is read before and after the cache
  numbers, and the larger value counts, so that cache that comes in between
  does not hide other use. If more could be dropped than is used, the numbers
  do not fit together, and the whole use counts. Data not yet written to disk
  still counts, and so does shared memory (tmpfs), which the kernel does not
  list as file cache there. File cache that is read repeatedly (the active
  list) counts too: room must not be given out for what the kernel would have
  to take from someone who uses it. If the limit is there and any part of the
  use cannot be read, the reading fails; no other number takes its place.
  Without a container limit the use is the sum of the RSS the children report,
  against the machine's total. That counts shared pages once per child and leaves out the
  host and everything else on the machine. A child that blocks its key
  stays in this sum with its last report, also after its end, until a wake of
  that key makes the pool look again.
- **Memory decider, without I/O.** Input: each child's stats (RSS, idle
  bytes it could evict) and one reading of the container's working set against
  the line. It has two parts:
  - the free room and a grant ceiling per child, as above. The full target of
    every pending shed is taken off the room, since the use may already show
    a drop that the child's last push does not. It is taken off whether or not
    the use shows the drop, until a push shows the whole drop, and for four
    pushes at most: the child may have given back less, or grown meanwhile;
  - shed requests, only while the working set is over the line: a child
    without one in flight is asked to free excess × its RSS ÷ the working
    set, capped at its idle bytes. After those four pushes it can be asked
    again, for a share worked out anew from its newest numbers; nothing of the
    old request is carried over. Who is asked for how much is one function, so
    that another rule can replace it alone.
- **Over the line, children give idle memory back.** Each key's thread sends
  its child the request the newest reading led to, as a `Shed`
  (`docs/protocol.md` §5.16), after the grant in the same turn of the thread's
  loop. The two are looked up separately, so they can come from two readings.
  After a standstill of its own the thread first reads what was waiting, so that
  no push from before the request counts toward its end. The child drops
  idle warm instances until those dropped held that much or none is idle, in
  the order it uses at its own budget (§13.2.1). Runs and the instances serving
  them stay, and so do the prefixes, so what is lost is warmth: the next call
  starts a new instance, once there is room. A child is asked only while it is
  ready, not being drained and has pushed its memory; a failed reading asks
  nobody. A request that finds the child's buffer full counts as not sent, and
  the next reading decides anew. One is for a child, not for its key: the next
  child of the key never gets it. If a child gave memory back between the
  reading and the request, it is asked for that much less, and never for more
  than its newest push calls idle. A reading during which a child was asked, or
  a request was taken back as not sent, is not used, since it does not know of
  that; it only ends the requests of the reading before it that are not sent yet.
- **In a nearly full container the biggest child is ended.** Refusing and asking
  back cannot stop isolates that already run and grow, and at its limit the
  kernel kills something in the container, or all of it. So every 10 ms the
  thread that reads the container looks whether the use is at 95% of the limit or
  over. A look reads one number, `memory.current` (or its v1 twin), and compares
  it with the limit of the last reading. That number counts all file cache, so it
  ends nobody: over the mark, limit and use are read in full, and only that decides.
  - *What counts here* is less than for handing out room. Too high a number there
    only refuses an isolate; here it would end a child that works. So all file cache
    that is on disk is taken off, the active list as well as the inactive one: the
    kernel drops both before it kills. Locked files count, since they are on neither
    list, and so does all that is not on disk yet, also if it was written through a
    mapping. Of the two values read around the cache numbers the smaller one counts,
    and nothing if more could be dropped than that: cache that comes or goes
    meanwhile must end no child. If the result is too low, the next look finds it.
    A failed reading ends nobody. One in which only the active list cannot be read
    still gives out room, but ends nobody.
  - *Read twice:* after the biggest child is found the container is read in full
    again, and only if it is still over the mark is that child ended, if it is
    still ready.
  - *Who:* the child with the most resident memory at that moment, read from
    `/proc/<pid>/statm`, and the start time after it shows that it is the same
    process. A push is not enough: it can be a tick old, and a child can take over
    a GB in that time. Only where that cannot be read does the last push count.
    There is no order between keys and no warning. If the biggest cannot be
    ended now, because it is on its way out for another reason or an earlier
    supervisor's child not adopted yet, it is waited for; no smaller one is ended
    in its place for 3 s. An earlier supervisor's child cannot be ended this way
    before it is adopted, so if that takes longer, another may be ended in its
    place. One whose `process` file cannot be read is known only once the look at
    it is over.
  - *One at a time:* the next is chosen only once the first is reaped and a new
    reading is still over the mark, or after 3 s if it is still there.
  - *How:* the thread of its key is woken and kills it with SIGKILL, without a
    drain or an abort, after the same checks as any other end: the same process,
    and no newer supervisor. That holds also if it is found stuck or its connection
    is lost at the same moment. While a child is being connected again after a
    standstill, the kill can take up to 50 ms longer.
  - *What follows:* its runs end like those of any lost child. The event has a
    cause of its own, with the container's use and limit and the child's memory,
    and `iso4-supervisor` passes it on, so the host can name it.
    It is a failure, so the next start waits, and it needs room like any other
    start. That holds also for a child that had already drained.
  - *What it cannot do.* The use goes on growing for about 10 ms until the look,
    then until the signal, and while the kernel takes the memory back. If the
    children fill the last 5% of the limit in less time, the kernel kills first:
    the smaller the container and the more threads that fill it, the sooner. A
    child that blocks its key is never chosen, since the pool could not end it.
    If something other than the children fills the container, ending them frees
    little, and one after the other is ended.
  - *Without a container limit it is off:* the use is then only what the children
    report, not what the machine has left.
- **Idle children are not ended to make room** for others. Below that mark one
  ends after its idle time only; until then it gives back idle instances like any
  other child.
- **On the wire,** separately, the child already accepts a `supervisor`
  handshake role with an `incarnation` fence and answers `ListPrefixes`
  (`docs/protocol.md` §5.1 and §5.10). A supervisor can drain a child (it
  takes no new runs and exits once no Node connection is left; while runs
  are in flight it answers busy and changes nothing), revoke a prefix by id
  and hash, and learn on a dispose which instances are still finishing runs
  (§5.3, §5.12).
