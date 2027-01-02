# @iso4/sandbox

## 0.10.0

### Minor Changes

- 724e257: fix(sandbox)!: capacity lines measure the iso4 process only, so `hostReserveMb` is what your Node process uses
  
  Breaking: `stats().usageBytes` is removed: use `rssBytes`, and read container memory on the host side. Set `hostReserveMb` to what your Node process uses; idle instances are kept longer, and an explicit `memoryBudgetMb` no longer includes Node.
- 3c196f3: feat: the V8 child sandboxes itself on Linux with Landlock and a seccomp syscall filter
  
  The child now refuses to start on kernels without Landlock (Linux 5.13+) or seccomp unless `ISO4_NO_OS_SANDBOX=1` is set; that variable is an emergency switch that turns the whole OS sandbox off. A missing socket directory is now reported by the sandbox setup instead of the socket bind on Linux.
- b57e63f: feat(sandbox): one-off runs and warm prefix instances take turns on one thread per core
  
  A one-off or prefix run, including one that joins or reuses a warm instance, is refused with `ERR_CAPACITY_CPU` once the oldest waiting turn has waited over 20 ms or too many runs wait for their first turn on a core; nothing ran, so a retry later is safe. An aborted run that still waits for a core is answered with `ERR_ABORTED` without taking a turn.
- af44e16: feat(native): the runtime writes one fatal line to a `crash` file next to its socket and to stderr when it dies
  
  The line is `key=value` (`[iso4-v8] fatal cause=oom-heap phase=oneoff run=1 msg="..."`), replaces the old out of memory sentence, and also covers V8 fatal errors and SIGSEGV, SIGTRAP, SIGABRT, SIGBUS and SIGILL, after which the runtime dies by the same signal.
- 539d706: feat!: drop Intel Mac (darwin-x64) support
  
  `@iso4/v8-darwin-x64` is no longer published, so `@iso4/sandbox` now throws "Unsupported platform" on Intel Macs.
- ce3c301: feat(sandbox): a prefix run that would join a busy warm instance fails with `ERR_CAPACITY_MEMORY` while memory is at or above `memoryBudgetMb`
  
  Reusing an idle warm instance is still never refused for memory.
- dfa9c97: feat(sandbox): report `memoryBytes` (objects plus buffers) instead of `heapUsedBytes`
  
  Breaking rename: `heapUsedBytes` on call and run results becomes `memoryBytes`, and `idleHeapBytes` in `sandbox.stats()` becomes `idleMemoryBytes`. The number now counts the JavaScript objects plus the buffers (ArrayBuffer, typed arrays, stream data) the isolate holds after the run, read without collecting garbage first. One-off `sandbox.run()` results report it too. It also feeds warm eviction scoring. Memory limits are unchanged.
- b3e0c53: feat(sandbox)!: `memoryMb` is one limit, objects plus buffers together
  
  Breaking: the memory limit now counts JavaScript objects and buffers (ArrayBuffer, typed arrays) together, the same number as `memoryBytes`. Before, an isolate could hold the limit in objects and the limit again in buffers. Code that held more than the limit in objects and buffers together, but less than the limit in each, now fails with `ERR_MEMORY_LIMIT` (over the hard line when a step ends) or has its warm instance retired (over the soft line at two finishes in a row). Within one step a run can still go past the limit; it is caught at the latest when the step ends. Fixed along the way: warm prefixes that drop a buffer on each call no longer fail every few calls.
- b1a8ed1: feat(sandbox): allow `node:async_hooks` (`AsyncLocalStorage`) in prefix code
  
  Create the instance at module scope and use it inside an exported handler, as in workerd; importing it from a prefix no longer fails with `ERR_MODULE_NOT_FOUND`.
- ee6cf4c: feat(sandbox): calling a prefix the runtime no longer holds returns a failed result with `ERR_PREFIX_UNKNOWN`
  
  Before, it threw `ERR_PREFIX_DISPOSED`. Calling a handle you disposed yourself still throws `ERR_PREFIX_DISPOSED`.
- bc5086b: feat(sandbox): `prefix.dispose({ mode: 'graceful' | 'abort' })` ends that handle's own calls
  
  In both modes the handle's calls not sent to the runtime yet reject with `ERR_PREFIX_DISPOSED`: one queued for a slot or a connection at once, one still serializing its arguments once they have been read. `'graceful'` (the default, also for `await using`) lets the handle's running calls finish; `'abort'` hard-aborts them like a fired `hardAbortSignal`, so they resolve with `status: 'aborted'` and the `ERR_PREFIX_DISPOSED` error as `reason`, and it cuts the `waitUntil` work of calls that already returned. Other handles of the same id are untouched, `dispose()` does not wait for running calls, and a later `dispose({ mode: 'abort' })` on a gracefully disposed handle still aborts what runs. New type: `PrefixDisposeOptions`.
- d73d77a: feat(sandbox): `prepare({ id, code })` takes a host-chosen prefix id, and `id` is now required
  
  Calls to `prepare({ code })` without an `id` now throw a `TypeError`. Preparing an id still held with the same code and memory limits returns another handle to the same prefix (the last `dispose()` drops it); other code or other memory limits throw `ERR_PREFIX_ID_TAKEN`.
  The runtime answers `DisposePrefix` with a new `DisposePrefixResult` frame, and the last handle's `dispose()` resolves once the runtime confirmed it, or once the connection or the runtime ended first.
- 8b89616: fix(sandbox)!: reject memoryBudgetMb 0 and require a readable RSS
  
  Breaking:
  
  - `memoryBudgetMb: 0`, negative values and values under one byte now throw a `TypeError`; to never evict, pass a large number.
  - The runtime refuses `--warm-budget-bytes 0` at startup; without the flag it derives the budget with the same formula as `createSandbox` (80 % of the container limit minus the host reserve, at least 64 MB).
  - Rust core: `EngineOptions::warm_budget_bytes` is now `Option<u64>`. `None` (the default) derives the budget instead of turning the watermarks off; `Some(0)` fails with the new `StartError::NoWarmBudget`.
  - The engine refuses to start whenever it cannot read its own resident memory (on Linux, a mounted `/proc`), whatever the budget.
- 116e74e: fix(sandbox)!: reject cpuTimeMs 0 and wallTimeMs 0
  
  Breaking: `limits.cpuTimeMs: 0` and `limits.wallTimeMs: 0` no longer turn the limit off and now throw a `TypeError`; leave the field out for the default, or pass a large number. The runtime also refuses a run that carries 0 for either.
- b1a8ed1: feat(sandbox)!: remove `prefix.execute()` and the deprecated `prefix.run()`
  
  A prefix is full code: runs call one of its exports with `prefix.call({ export, args })`. Move per-run code into an exported function on the prefix, or run it once with `sandbox.run({ code })`.

### Patch Changes

- 16fdeb7: fix(sandbox): a limit hit while `waitUntil` work is open can no longer break the connection
  
  Work still open then ends as `truncated`, for that run and, when its instance is reset, for the others on it; results already out stay. Before, the connection could close, and results still outstanding on it then failed.
- 90afc0f: fix(sandbox): bridge call records count the serialized values only
  
  `argBytes` and `responseBytes`, and the `maxBridgeCallBytes` check, now measure the args and response blobs alone, no longer the frame header around them (a few dozen bytes per call).
- 819912b: fix(sandbox): close memory holes around buffers
  
  Below, "the hard line" is the memory line that fails a run: `memoryMb` on `sandbox.run()`, `memoryMb` plus its band on a prefix (or `{ hard }`).
  
  - One buffer is capped at the hard line, at most 32 GiB − 1 (also the cap with `memoryMb: 0`). A length, `maxByteLength` or `transfer()` length above it is a catchable `RangeError`, thrown before any memory is reserved; the run goes on. Before, `new ArrayBuffer(40 * 1024 ** 3)` killed the runtime child and every run in it.
  - A buffer request that fits the cap but not the hard line, together with the buffers already held and the objects at the last full collection, is refused before memory is handed out. V8 collects and retries first; if it still does not fit, the run fails with `ERR_MEMORY_LIMIT`, also when the code catches the `RangeError`.
  - The runtime asks V8 for a collection when buffer memory grows a step past the last full collection: half the hard line, at most 64 MB and at least 4 MB (64 MB with `memoryMb: 0`). So dropped buffers no longer pile up. Warm calls that drop a buffer bigger than the band no longer fail every few calls.
  - `ArrayBuffer.prototype.resize` checks the hard line right after it grows a buffer: growing past it fails the run with `ERR_MEMORY_LIMIT`, which cannot be caught, before the code can write into the new memory. Memory is also checked about every 10 ms while a step runs, also with `memoryMb: 0`; that check applies the same collection step to growth by `resize()`.
  - That check counts live memory in the middle of a step. Before, only the end of the step counted: a step could hold more than the hard line and pass if it dropped the memory before it ended. Now the run fails with `ERR_MEMORY_LIMIT` when a check lands while live memory is over the line. A short overshoot passes or fails depending on timing; one longer than about 10 ms fails. Dropped memory alone does not fail a run: the check collects first.
  - Over the hard line, and at the end of a call over the soft line only by buffers, the runtime collects with V8's memory-pressure call: one full collection, sometimes two. V8 runs without incremental marking.
  - Still possible: a new resizable buffer or a `transfer()` of one just under the cap is written before any check runs; at `memoryMb: 128` a run was stopped after about two hard lines of such buffers.
  - Still possible: a resizable buffer sent by the host with a `maxByteLength` of 32 GiB or more, grown by 32 GiB or more in one step, ends the runtime child and every run in it (V8's own check). Guest buffers stay under the size cap and are not affected.
- b0d2394: fix: `Request.body` and `Response.body` are now a readable stream whenever there is a body
  
  Before, a buffered body reported `body === null`, so code that checks `request.body` before reading treated it as empty.
- f8175e8: fix(sandbox): the V8 child no longer inherits the host environment
  
  Only `TZ`, `LANG`, `LC_*`, `ISO4_*` and `RUST_BACKTRACE` are passed on, so settings such as `MALLOC_*` or `GLIBC_TUNABLES` meant for Node no longer reach the child.
- 15f6bef: feat(native): the runtime takes an optional `--key` and checks it on every `Run` and `Precompile`
  
  Both frames now carry an optional key after the run id or prefix id; Node sends none, so nothing changes for callers. A runtime started with `--key` refuses a frame whose key differs with `ERR_INTERNAL`, and prints the key on its crash line.
- 047bf40: fix(sandbox): retry the handshake once if busy Node misses the two-second deadline
  
  The retry happens before any guest code is sent, so a run still executes only once.
- 40705e8: fix(sandbox): retry a refused connect at startup
  
  `createSandbox` could fail with `ECONNREFUSED` when it connected just before the runtime started listening. It now retries until the runtime accepts, exits, or the 5 s startup wait runs out.
- edf3e8b: fix: `console.log` of an object holding a huge string no longer kills the runtime process. An object's JSON now stops after 64 KiB and is marked `… [truncated by iso4]`.
- c54593e: fix: a prefix call refused while both the cores and memory are full now fails with `ERR_CAPACITY_CPU`, as a one-off run already did
- 09ca313: feat(native): the runtime takes a required `--id` and an optional `--kind`, and reports its id, kind and key on every `Hello`
  
  `Authenticate` now carries a role byte after the protocol version (Node sends `node`; a `supervisor` skips the V8 probe comparison), and Node starts each runtime with its own `--id`. Nothing changes for callers.
- 94c3bff: feat(native): the handshake checks the package version, and the runtime fences older supervisors
  
  `Authenticate` and `Hello` now start with the npm package version instead of a protocol number. A runtime of another version is refused, and `createSandbox()` throws an `Error` with `code` `ERR_VERSION_MISMATCH` naming both versions. `@iso4/sandbox` pins its `@iso4/v8-*` packages to the exact same version. A supervisor-role connection may send an incarnation: the runtime refuses a lower one than it has accepted and closes older supervisor connections when a higher one arrives. Node sends none.
- 1074b67: fix(native): fail more heap-limit blow-ups with `ERR_MEMORY_LIMIT` instead of killing the runtime
  
  A run that reaches its heap limit now fails with `ERR_MEMORY_LIMIT` in more cases instead of ending the runtime child, and a run that ends a turn with its heap over its hard memory line fails the same way. Some single allocations far past the limit still end the runtime child.
- d89f4af: perf: one-off runs at concurrency 1 no longer rebuild V8's read-only heap each time
  
  The child now keeps one idle isolate alive for its whole life, at about 2 MB more idle memory per child.
- f339522: fix(core): cap the container limit at the machine's RAM
  
  The runtime's admission line and the container limit it reports now use the smaller of the cgroup limit and the machine's RAM, the same base as the derived budget and `createSandbox`. This only changes anything when a cgroup limit is above the machine's RAM.
- 1529533: feat(native): the runtime answers `ListPrefixes` from a supervisor-role connection with the prefixes it holds
  
  Each row carries the prefix id, code hash, live or broken state and heap limits; a node-role connection is refused with `ERR_INTERNAL` and stays open. Node never sends the frame, so nothing changes for callers.
- 6cec038: fix: replace each incomplete UTF-8 sequence with a single replacement character
  
  This applies to `TextDecoder.decode()` and to UTF-8 response body decoding.
- d44ed15: chore(native): update Rust dependencies
- 89eadef: fix(native): on Linux the runtime watches `--node-pid` through one open `/proc` record instead of `kill`
  
  It opens `/proc/<pid>/stat` once at start and re-reads it each second, and exits at once if that pid is already gone. Node passes no `--node-pid`, so nothing changes for callers.
- aab1bca: fix(native): name the run in the fatal OOM line when V8 runs out of memory on a GC worker thread
  
  The line now names the run of the isolate that ran out of memory, also when V8 reports it from a worker thread, where it used to name no run.
- 9e028c2: refactor(native): a prefix's heap cap is sent once at `prepare()` and stored by the runtime
  
  `Precompile` carries the heap cap and `PrefixRun` no longer does, so every run on a prefix uses the cap set at prepare. The limits travel as two wire blocks, heap and run limits. No API change.
- 36e8a45: perf(sandbox): reuse compiled prefix code across cold starts
  
  Once a prefix has a code cache, a fresh instance can start without recompiling the prefix module.
- 4ff3db6: fix(native): warm calls that drop resized buffers no longer pile up memory, also with `memoryMb: 0`
  
  Before, short calls without a memory limit kept every dropped resized buffer, 16 MB per call for a 16 MB buffer.
- 7eebea2: fix: run ids are numbered per sandbox instead of per connection
  
  A run id now names one run in the runtime, so `run=N` on the crash line and `culpritRunId` on errors point at a single run.
- 9bd1338: fix: a fresh runtime reaches its slot limit within a few runs instead of waiting for 32 completions
  
  The slot limit is now recomputed after completions 1, 2, 4, 8 and 16, then every 32 as before.
- 7548095: feat(native): the runtime pushes a `StatsPush` to a supervisor-role connection at a fixed interval
  
  It carries memory, isolate and run counts and the age of every running turn, plus a short status text for people. Node connections never get it.
- 2f28154: feat(native): a supervisor can drain an idle child and see counts of warm instances and runs finishing after disposal
  
  Node sends no Drain and keeps its existing disposal reply.
- d7eaa7d: feat(native): a supervisor can revoke a prefix by id and hash
  
  Calls already admitted finish. Node never sends this frame.
- 5bbfba5: fix: a loop of `setTimeout` and `clearTimeout` calls no longer grows the runtime's memory
  
  Before, every cleared timer left a small record behind until the run ended, so memory grew with each call.
- 5bbfba5: fix: `setTimeout` calls with the same delay now always fire in the order they were made
  
  Before, a wall-clock millisecond tick between two such calls could rarely let the second one fire first.
- 5d63a59: fix(deps): update V8 from 15.2 to 15.8 (rusty_v8 158.1.0)
  
  The native runtime now ships V8 15.8.62.23, which brings the V8 security fixes released since 15.2.124.1. Sandbox behavior and the API are unchanged.
- abf50e5: fix(core): seed V8's random numbers from getentropy
  
  On Linux, V8 opened `/dev/urandom` for the seed of each isolate's random numbers. It now asks libc's `getentropy` and opens no file.
- 4d19c9b: perf(sandbox): a prefix run goes to the most recently used warm instance that is not running JS
  
  Another instance of the prefix starts only when every instance runs JS and a core is free, up to one per core.
- 1eec2a4: fix(sandbox): hide backing properties of host-supplied Request, Response and Headers from Object.keys and JSON.stringify

## 0.9.0

### Minor Changes

- 40d5af6: feat(sandbox): prepare() no longer evaluates the prefix, and `ERR_COMPILE` is gone

  `prepare()` stores the prefix without booting an isolate; a broken prefix now fails its first `execute()`/`call()` as an `{ ok: false }` result with the same codes it used to reject with. A syntax error anywhere reports as `ERR_USER_CODE` with `name: 'SyntaxError'` instead of `ERR_COMPILE`, with the file and line in `stack`. Runs that joined an instance whose cold start failed now get that failure instead of hanging.

- da58eef: feat(native): name the run and prefix on stderr before a fatal V8 OOM abort

  The runtime child now prints `[iso4-v8] fatal: V8 out of memory … in run <id> of prefix <id> …` before V8 aborts the process. V8's own `Fatal JavaScript out of memory` block no longer appears; the line above carries its message.

- 3a17960: feat(sandbox): remember a prefix whose cold start failed and refuse later runs with `ERR_PREFIX_BROKEN`

  The failing run's error now carries `stage: 'prefix'`, `Prefix` gains `status` and `error`, and later runs reject with `ERR_PREFIX_BROKEN` (`cause` = the stored failure) instead of booting an isolate that fails again. Only the prefix's own repeatable errors mark it; `ERR_WARMUP_LIMIT` and `ERR_MEMORY_LIMIT` do not.

- f22f390: feat(sandbox): `prepare({ limits })` is the default limits for every run on that prefix

  A run's own `limits` overrides them field by field. The option used to be ignored.

### Patch Changes

- f5e0561: fix(sandbox): refuse arrays with holes in bridge call arguments (#219)

  A bridge global or import called with a holey array anywhere in its arguments now rejects with a catchable `TypeError` before the host handler runs.

- ad5edf7: fix(native): cap error text copied out of V8 at 64 Ki UTF-16 units (#250)

  A huge thrown message, stack or console line no longer crashes the runtime; the copied text ends with `… [truncated by iso4: N UTF-16 units total]`.

- 77a45d5: fix(sandbox): name the missing module in `ERR_MODULE_NOT_FOUND` and report other import failures as the new `ERR_IMPORT`

  Dynamic `import()` now ends the run with `ERR_IMPORT` instead of throwing a catchable error, and co-resident runs on the same instance get `ERR_INSTANCE_RESET` with the new cause `'unsupported'`.

- a31c818: fix(sandbox): settle sync-call microtasks within the call, fix kill precedence and a multibyte grace crash

  Microtasks a synchronous `prefix.call` queues now settle inside that call instead of the next one, a CPU/wall/memory kill wins over a bridge error raised in the same turn, and a multibyte `waitUntil` error no longer crashes the runtime. An uncloneable bridge argument is now `ERR_EXPORT_NOT_SERIALIZABLE` (was `ERR_INTERNAL`).

- 8f76953: perf(native): freeze V8's own clock instead of shimming Date, Intl and Temporal

  `Date`, `Intl.DateTimeFormat` and `Temporal.Now` are now the unmodified V8 builtins (`[native code]`); the frozen-clock behavior is unchanged.

- 802e246: perf(native): boot every sandbox from a build-time V8 snapshot (#83)

  The runtime's built-in JavaScript is no longer compiled and run for each new sandbox, so one-off runs and cold starts are faster. Nothing changes for guest code.

## 0.8.1

### Patch Changes

- a1953a1: fix(sandbox): accept any string as a host global name again and drop `ERR_INVALID_GLOBAL_NAME`.
  A name that is not an identifier, such as `my-tool`, is reachable as `globalThis['my-tool']`; a global name or import specifier that is not a well-formed string throws a `TypeError`.
- 8b4ce57: fix(sandbox): host-module keys may contain dots; import paths travel as segments
- 8efafc5: fix(sandbox)!: `sandbox.run()`, `prefix.run()` and `prefix.call()` now throw setup errors (`SetupErrorCode`) like `prepare()` instead of returning `{ ok: false }`, checked on the client before anything is sent.
  Undeclared or frozen data globals on prefix runs now throw instead of being ignored, and a limit that is not an integer from 0 to 2³²−1 throws a `TypeError`.
- d1a4346: feat(sandbox): add `@iso4/sandbox/utils` with `isValidExportName` and `isValidGlobalName`; the name constants now live there, and `NaN`, `undefined`, `Infinity` and `__proto__` are refused as global names.

## 0.8.0

### Minor Changes

- b51b8be: feat(sandbox): export `RESERVED_WORDS`, the names that cannot be a binding in module source
- f27fc5d: feat(sandbox): refuse host global names sandbox code cannot reference by bare name with the new `ERR_INVALID_GLOBAL_NAME`.
  Names like `my-tool` or `class` used to install unreachably; host-module export names now also accept Unicode identifiers such as `café`.

### Patch Changes

- 194ebea: fix(sandbox): stop logging a connection error on every `sandbox.dispose()`

  The host now sends a close frame on orderly shutdown, so only connections that end without one (or mid-frame) are logged.

- b51b8be: fix(sandbox): refuse `eval` and `arguments` as host-module export names up front instead of failing the run with `ERR_COMPILE`.

## 0.7.0

### Minor Changes

- 9c7cdbc: feat(sandbox): export `SANDBOX_GLOBALS`

  Hosts can check generated global names against every name the sandbox already defines instead of keeping their own list.

## 0.6.3

### Patch Changes

- 7fae88e: fix(sandbox): refuse host-module shapes nested deeper than 64 levels

  An `imports` host-module shape may nest at most 64 levels. A deeper shape now fails `prepare()`/`run()` on the host with the offending path instead of crashing the shared runtime process.

- f2f66fa: fix(sandbox): lift the 32-level nesting cap on host → sandbox values

  Host values may now nest to any depth V8 can serialize, and cycles, shared references and `Map`/`Set` entries holding a `Response`, `Request` or `Headers` rehydrate correctly. A host value too deep for the runtime to read fails the run with `ERR_TYPE_NOT_SERIALIZABLE` instead of `ERR_INTERNAL`.

## 0.6.2

### Patch Changes

- f89eed5: feat(sandbox): say why a bridge call failed in `bridgeCalls`

  `BridgeCallEntry` loses `blocked` and gains `reason` (`blocked` | `error` | `unanswered` | `dropped`) whenever `ok` is false. Replace `entry.blocked` checks with `entry.reason === 'blocked'`.

- 8a585c6: fix(sandbox): stop dispatching queued bridge calls once a run is aborted

  Host globals are no longer invoked for bridge calls the sandbox sent before the abort but the client had not yet dispatched. Handlers already running still finish.

## 0.6.1

### Patch Changes

- 9eb95a2: fix: stop leaking ~150 bytes of native memory for every isolate the runtime creates

## 0.6.0

### Minor Changes

- e56c4dd: feat: `hostReserveMb` — the host's share of the container limit is now a knob

  Both capacity lines are drawn from the container limit minus a reserve for the host process: the default memory budget is 80 % of what it leaves, the runtime's admission line 90 %. That reserve was a constant mirrored in two places (128 MB); it is now the `hostReserveMb` option, passed to the runtime instead of mirrored, so the two lines can no longer be derived from different bases. The default is unchanged at 128 MB — it is headroom for the host's GROWTH, not its current usage, which the global container meter already counts, so a host that caches heavily wants more and a thin one can hand the sandbox the whole limit with `0`. The refusal message keeps quoting the reserve actually in force.

  `createSandbox` also warns on stderr when an explicit `maxConcurrentRuns` promises more concurrent heap than the container can hold — slots × the run's terminating ceiling over the memory budget, or over the admission line, where the consequence is routine `ERR_CAPACITY`. It never throws: the ceiling is a worst case, and `memoryMb: 0` or `memoryBudgetMb: 0` opts out.

### Patch Changes

- bc9ac10: fix: stop a cold burst from opening a connection per run

  Runs arriving together on an empty pool each found no connection with room and opened their own, so a burst of 64 opened 61 connections where the steady-state packing needs 16 — two runtime threads each, given back only by the idle reaper 30 s later. A caller turned away now claims a place on a connection already being opened when one still has room, and opens its own only when they are all spoken for: a connection seats `RUNS_PER_CONNECTION` runs, one of them its opener. Measured on the real child: 64 concurrent runs open 16 connections instead of 61, 16 runs open 4 instead of 13.

- a360c64: fix: `cpuTimeMs` measures CPU rather than elapsed time

  A run was charged for time its thread sat waiting for a core, so the same guest code read 2.1 ms with 6 runs in flight and 86.1 ms with 256 — and the `cpuTimeMs` cap fired on that inflated figure, failing runs with `ERR_CPU_TIMEOUT` for CPU they never used.

  Expect reported `cpuTimeMs` to drop sharply on a busy host and to stop moving with how many runs share it. A starved run now gets its full allowance and takes longer in elapsed terms, still bounded by `wallTimeMs`.

- e007dae: feat: the sandbox derives its own concurrency from the work it is serving

  Left unset, `maxConcurrentRuns` no longer means one run per core: the runtime sizes concurrency from the shape of the runs completing and follows it as the workload changes. Setting it pins the number instead — leave it unset unless you have measured this workload on this hardware.

  Two things to check before upgrading: `maxQueuedRuns` now defaults to a flat `10_000` rather than `100 × maxConcurrentRuns`, and `ERR_CAPACITY` is renamed `ERR_CAPACITY_MEMORY`. `SandboxStats` gains `slotLimit`.

- 698c595: chore: drop the separate ICU data embed

  The runtime carried `deno_core_icudata` because the V8 it was built against shipped without ICU data, and a locale-aware call in a sandbox aborts the whole process when that data is missing. The prebuilt V8 the runtime now pins links the full ICU data itself, so the embed was a second copy: dropping it takes 10.9 MB off the binary (54.1 MB to 43.2 MB) and changes nothing a sandbox can observe — locales, time zones, collation, segmentation and non-Gregorian calendars all still work.

- 60c4b6a: fix: weight age above size when choosing which idle instance to evict

  The victim score was `heapUsed × idleTime`, which treats a megabyte and a second as interchangeable. They are not: a large instance is often just an infrequently called one that is genuinely in use, while a long-idle instance is simply unused. The score is now `heapUsed × idleTime^1.2`, so age wins once the ages differ enough — a 100 MB instance idle 20 s is no longer evicted ahead of a 30 MB instance idle 60 s. The exponent is what carries the change; a plain multiplier would scale every score alike and reorder nothing.

- 2d9f3e0: fix: keep `waitUntil` grace phases from opening connections, and reap idle ones

  Runs in their grace phase counted toward a connection's run cap until their `RunComplete`, so a steady stream of epilogues opened connection after connection — two runtime threads each, never closed. Grace runs are now excluded from the cap (their frames are routed by run id on whichever connection they already hold), and a connection that has carried nothing for 30 s is closed; one is always kept. Measured on a 16-slot sandbox with 100 ms grace work: 385 open connections before, 13 after.

- 60c4b6a: perf: an idle instance can collect its garbage instead of holding it until eviction

  A warm instance keeps the last call's garbage for as long as it stays resident: V8 collects on allocation, and an idle instance never allocates, so nothing triggers it. The runtime can now fire one low-memory notification on an instance that has been parked for a given number of seconds, re-measure, and report the settled heap — module state, caches and compiled code all survive, and the instance stays warm. Disposal additionally trims the runtime's malloc arenas.

  **Off by default**, behind the runtime's `--idle-settle-secs` flag, with no host-side option yet. A dropped instance's pages go back to the operating system on their own within about twenty seconds, so the settle only pays for itself where warmth has to stay resident in a container tight enough to feel the garbage. Measured there it is worth a lot — in a 1 GB container running 400 heavy calls across 4 instances, resident memory held 195–220 MB before and 33 MB after, and the registry's idle heap read 93–116 MB before and 1.4 MB after. The cost is that a settle shrinks the heap, so the first allocating call afterwards has to grow it back: a call allocating ~16 MB measured ~3 ms before a settle and ~12–15 ms directly after.

  Also changes the eviction score from `heapUsed × idleTime` to `heapUsed × idleTime^1.2`, so age outweighs size — a fat instance may be infrequently but genuinely used, while an old one is simply unused.

- 4361331: fix: close the turn when an instance discards a late frame

  A frame that arrives after its run concluded is discarded, and that path skipped the bookkeeping that marks the instance's turn as finished. The instance then reported full thread utilization to the registry until its next event, so the join policy routed new runs elsewhere — spawning or packing onto another instance while one with free capacity sat idle. It corrected itself on the next event; until then it cost warmth and memory.

- 0b4e338: fix: an instance in a long turn no longer reads as idle to the join policy

  Instances publish thread utilization once per closed window, and windows close only between turns. An instance deep in a turn that outlasts a window therefore still advertised whatever its last closed window measured — usually idle — so the router kept sending work to the one thread already busy. A turn that has been open for a whole window now reports as saturated.

- eecae2a: feat: report how long a run waited for a slot

  A run that had to queue for admission now carries `queueWaitMs` on its result; a run admitted straight away carries no such field. The wait sits outside `durationMs`, `wallTimeMs` and `cpuTimeMs`, which the runtime measures from dispatch onwards.

## 0.5.3

### Patch Changes

- e4face8: feat: a 128 MB host reserve, reconstructible capacity refusals, and a startup capacity log

  The Node-host reserve behind the default memory budget and the admission
  line drops from 256 MB to 128 MB, so small containers admit isolates they
  previously refused. `ERR_CAPACITY` messages now state the whole calculation
  (the usage+cap sum, the container limit, the reserve, and the headroom still
  admissible), and the runtime logs its resolved capacity picture once at
  startup.

## 0.5.2

### Patch Changes

- 980f019: Actually statically link libstdc++ into the linux-gnu binaries. 0.5.1's `-static-libstdc++` was a noop: it only suppresses the gcc driver's implicit stdlib, while ada-url's build script emits an explicit `-lstdc++` that still resolved to the shared library. The build now mutes that via `CXXSTDLIB` and links `libstdc++.a` directly, so the binaries no longer import `GLIBCXX_3.4.31` and start again on Debian bookworm-era images like `node:24-bookworm-slim`. The glibc floor is unchanged at 2.34.

## 0.5.1

### Patch Changes

- 3e925a1: Statically link libstdc++ into the linux-gnu binaries. 0.5.0 dynamically linked libstdc++ and imported a `GLIBCXX_3.4.31` symbol (via ada-url's C++ built with GCC 13 on the release runner), so the binary refused to start on Debian bookworm-era images like `node:24-bookworm-slim`. The glibc floor is unchanged at 2.34.

## 0.5.0

### Minor Changes

- 2f90212: feat: runs share connections, and a run's slot frees at its Result (#127)

  Concurrent runs are multiplexed onto shared connections (several per
  socket, routed by run id) instead of opening one connection each, and a run
  with pending `waitUntil` work no longer holds admission capacity during its
  background grace phase. `maxConcurrentRuns` semantics are unchanged;
  `SandboxStats.openConnections` now tracks roughly peak concurrency divided
  by the per-connection share instead of peak concurrency.

- c6c7d13: chore: bump the v8 crate 130 → 147 (V8 13.0 → 14.7)

  The serialization format is unchanged, so `@iso4/sandbox` and `@iso4/v8-*`
  still pair exactly as before. Most native paths are 10–47 % faster.

- 344d259: feat: capacity manager — memory budget and `sandbox.stats()` (#65)

  New `memoryBudgetMb` decides how many isolates stay alive, container-aware by
  default, while `maxIsolates` still caps concurrent runs. `sandbox.stats()`
  returns a capacity snapshot over a control connection outside the run pool.

- 16cce13: feat: memory capacity rails — global-container metering, a hard admission line, and bounded queueing (#77)

  Memory watermarks now measure the whole container (cgroup working set,
  Node host included) instead of the runtime child alone, the budget default
  becomes 80% of the container limit minus a 256 MB host reserve, and a new
  isolate is never created when measured usage plus the run's `memoryMb`
  would cross 90% of that base — such runs fail with the new `ERR_CAPACITY`
  code instead of queueing. `maxConcurrentRuns`' automatic default is now
  memory-bounded, and the new `maxQueuedRuns` (default 100 × slots) sheds
  callers past the queue bound with the new `ERR_QUEUE_FULL` code.

- 2885a61: feat: three run-time numbers — `durationMs`, new `wallTimeMs`, `cpuTimeMs` — and a wall limit that counts only the run's own time (#148)

  Every result (run, call, failure, abort, waitUntil report) now carries `wallTimeMs`: the run's own logic time — execution plus async waits, each wait counted until its answer arrived at the runtime. Engine time (turns for co-resident runs on a shared instance, delivery backlog) is excluded and visible as `durationMs - wallTimeMs`; `durationMs` keeps its meaning as the complete dispatch-to-conclusion elapsed time. `cpuTimeMs ≤ wallTimeMs ≤ durationMs`.

  `limits.wallTimeMs` now caps this counted time instead of real elapsed time, so a run on a busy instance is never timed out for delays the engine caused; `graceMs` follows the same rule for the waitUntil phase. Timers and deadlines due before a newly submitted run's arrival now also fire before its start turn. Wire protocol version bumps to 2.

- a5a6739: fix: connection integrity and result correlation (#73)

  Every `Result` is matched against the run that asked for it, and a connection
  whose frame alignment is in doubt is replaced rather than reused. `maxIsolates`
  is now a capacity rather than a fixed set of connections, and there is a new
  host-detected error code `ERR_PROTOCOL_DESYNC`.

- e074119: feat: RSS watermark + scored eviction — `heapUsed × idleTime` (#66)

  The memory budget is enforced against the runtime's own process RSS: at the
  mark, idle warm instances are evicted by score and new warm admissions stop
  until RSS falls back to 80 % of it. `sandbox.stats()` gains `budgetBytes`,
  `rssBytes` and `underPressure`; the instance-count cap is gone.

- f962a14: Freeze the sandbox clock during execution, workerd-style. `Date.now()`, no-arg `new Date()`/`Date()`, no-arg `Intl.DateTimeFormat` formatting, and `Temporal.Now.*` all read one per-context value that advances — monotone, whole milliseconds — only when the runtime regains control at run entry, a bridge response, or a stream frame. Sandboxed code can no longer observe its own elapsed execution time, closing the timing side-channel between co-resident isolates. Explicit-argument `Date`/`Temporal`/`Intl` computation is untouched. Alongside it, `SharedArrayBuffer` is removed from the sandbox global (as in non-cross-origin-isolated browsers; `Atomics` on plain buffers keeps working) and `Atomics.wait` now throws, matching workerd.
- b45658c: feat: host → sandbox function calls — `prefix.call({ export, args })` and `run({ code, call })` (#58)

  Call a function that already lives in the sandbox, addressed by export path,
  with arguments crossing as one V8 blob. An export that cannot cross no longer
  fails a plain run — it is reported in the new `skippedExports` instead.

- 71b3f26: feat: native `setTimeout`/`clearTimeout` in run code (#79)

  Timers run natively in the runtime's event loop: a sleep costs no CPU budget but counts against the wall budget, `Date.now()` advances by exactly the requested delay, and a run's pending timers die with it. Both names are now reserved global names; `setInterval` is deliberately not provided.

- 2513005: feat: sandbox response bodies stream back to the host (#128)

  A session call may now return a `Response`/`Request` whose body is an async iterable or a passed-through `request.body`; the host receives a real `ReadableStream` whose reads drive sandbox-side production under credit-based flow control. Cancellation follows web-streams semantics (guest `finally` cleanup runs), and an abandoned stream is dropped after 10 s idle.

- ec9e042: feat: per-prefix and per-one-off heap caps (#77)

  `prepare({ memoryMb })` caps every isolate serving that prefix, and one-off
  `run()` accepts `limits.memoryMb` again for its fresh isolate — the
  sandbox-level `memoryMb` becomes the default for both. Prefix
  `execute()`/`call()` still reject a per-run value: warm isolates are shared
  and their cap is fixed at creation.

- f49f2b2: feat: prefix runs join busy instances; instances scale with measured CPU demand (#77)

  A prefix run with no idle instance now joins a busy one (the engine
  interleaves runs) instead of always cold-starting, and another isolate is
  opened only when the prefix's measured CPU demand justifies it — so
  waiting-heavy traffic stops piling up isolates while compute-heavy traffic
  still scales out for response time. `SandboxStats.activeRuns` now counts
  runs (several can share one instance); `warmInstances` counts instances as
  before.

- 911a82d: refactor: remove runtime V8 snapshot creation — prefixes are validated source, re-evaluated per run (#60, #61, #62)

  The public API and the wire protocol are unchanged, but per-run latency now
  includes prefix evaluation, and a nondeterministic prefix produces per-run
  values. Closes the intermittent child-process crash under concurrent
  `prepare()`.

- bbcd205: feat: run-slot admission, lazy connections, and a per-run frame router (#126)

  Breaking: `maxIsolates` is replaced by `maxConcurrentRuns` (same default) — it caps runs executing at once, the rest queue FIFO, and `AbortSignal.timeout()` bounds the wait. Connections to the runtime now open on demand instead of all at `createSandbox()`, and `stats()` gains `openConnections`.

- 139386b: feat: session demux and per-instance turn loop (#125)

  Runs no longer hold a thread while suspended on host calls, and a waiting
  run's abort or timeout now fails that run alone instead of evicting its
  warm instance. New error code
  `ERR_INSTANCE_RESET` (with `resetCause` and `culpritRunId` on the error)
  reports runs that were in flight on a shared instance when a co-resident run
  had to be terminated mid-execution.

- f9e3e3c: feat: soft and hard aborts — `signal` becomes a boundary abandon, new `hardAbortSignal` escalation (#75)

  The default `signal` abort is now soft: it lands at the run's next execution
  boundary as a clean abandon, so nothing is ever interrupted mid-execution,
  the warm instance survives, and co-resident runs are untouched — a
  synchronous loop with no `cpuTimeMs` cap is reachable only by the new
  `hardAbortSignal`, which interrupts immediately and resets the shared
  instance when it lands mid-execution (`ERR_INSTANCE_RESET`, cause `abort`).
  This also fixes aborts that landed inside a resumed continuation being
  silently swallowed — the run hung and the 100 ms fallback tore down the
  whole connection; that fallback now arms for hard aborts only.

- 96ee6f4: feat: dedicated error codes for reserved-name shadowing and invalid rebinds (#162)

  `ERR_UNDECLARED_BINDING` previously covered three unrelated failures. It now
  means only what it says — using a binding that was never declared — and two
  new codes take over the rest:

  - `ERR_RESERVED_NAME`: a host global shadows a runtime-owned name
    (`console`, `setTimeout`, `Response`, …).
  - `ERR_FROZEN_BINDING`: a `prefix.run()` rebind targets a declared location
    that is frozen with the prefix (a source module or a data leaf).
  - `ERR_INVALID_REBIND`: a rebind offered a non-function value for a function
    leaf (host-detected, never sent by the runtime).

  **Breaking for error-code matching:** consumers branching on
  `ERR_UNDECLARED_BINDING` for the reserved-name or frozen-rebind cases must
  match the new codes instead.

- cf851bf: feat: sandbox web runtime — `Headers`, `Request`, `Response`, `URL`, `TextEncoder` and friends

  `Request`, `Response` and `Headers` cross the boundary as real instances rather
  than flattening to plain objects. New error code `ERR_TYPE_NOT_SERIALIZABLE`
  for values that cannot cross; streams are deliberately unsupported.

- 1819c12: feat: retire a grown warm instance instead of killing a run (#169)

  A prefix's `memoryMb` is now the line at which a reused instance is retired —
  no run fails for it — and the terminating cap sits a headroom band above it
  (`128` terminates at 160); pass `{ soft, hard }` to set both lines yourself, or
  `{ hard }` alone for the old single-cap behavior. One-off `run()` is unchanged:
  `limits.memoryMb` terminates exactly, since a fresh isolate is never reused.

- e1b10fc: feat: upgrade to V8 15.2 and span Node 22–27 with one binary (#80)

  The runtime picks up five V8 release lines of security fixes and performance
  work. Serialized values keep the format every shipping Node reads, while the
  handshake now also accepts hosts on newer Node lines that write V8's
  next serialization format — so Node 22 through 27 pair with the same binary.

- 467479f: feat!: replace the WireValue codec with V8 serialization blobs

  Protocol version 1 → 2, so `@iso4/sandbox` and `@iso4/v8-*` must be updated
  together and a mismatch now fails at `createSandbox()`. `Date`, `Map`, `Set`,
  `RegExp`, `Error`, typed arrays and cycles round-trip as real instances, and
  dense payloads are ~5.9× faster.

- b2a19f8: feat: warm isolate registry — prefix runs reuse resident isolates (#64)

  Warmth is a cache and never a guarantee: module-scope state may survive between
  runs on an instance and may be evicted at any time. Breaking — `limits.memoryMb`
  moves to `createSandbox({ memoryMb })` with the default raised to 128 MB; new
  `ERR_WARMUP_LIMIT` and a new `heapUsedBytes` result field.

- ea8937f: feat: widen `HostExportData` to everything V8 serialization carries

  `Date`, `RegExp`, `Error`, `Map`, `Set`, `ArrayBuffer`, typed arrays, `DataView`
  and cycles now cross as real instances. Host-module data leaves are no longer
  inspected at registration, so an unsupported value fails with the serializer's
  own error rather than one naming the exact leaf path.

### Patch Changes

- fd462aa: perf: cheaper per-call attribution for bridge calls and console output (#127)

  Native callbacks resolve the owning run in one table lookup and take a
  reference-counted handle to the stub binding instead of cloning it per
  invocation. Attribution semantics are unchanged.

- f1a2e24: fix: Request/Response clone() no longer shares its body buffer

  A cloned Request or Response now gets its own copy of a buffer body, so
  mutating one side's bytes no longer reaches through to the other.

- 17a87e7: feat: disable eval and new Function in run code

  Code generation from strings is now a prepare()-time capability: setup code can still compile functions from strings, but per-run code calling `eval` or `new Function` gets a catchable `EvalError` and the run continues.

- f6cddb7: fix: a host that stops draining a connection can no longer stall sandbox execution (#127)

  Outbound frames now go through a bounded per-connection queue with a
  dedicated writer thread; a peer that stops reading fails that connection's
  runs cleanly after a bounded wait instead of freezing every instance that
  shares it.

- 4870938: fix: the sandbox console keeps V8's full method set (#86)

  `console.table`, `console.group`, `console.count`, `console.time` and the rest are now present and callable instead of `undefined` — the runtime wraps five logging methods on V8's own console object rather than replacing it, so an unwrapped method is an inert no-op rather than a `TypeError` in library code that calls it. `log`/`debug`/`info`/`warn`/`error` capture to `stdout`/`stderr` exactly as before.

  The `prepare()` validation isolate installs the same console, so a prefix can no longer validate against a method that is missing at run time. `docs/conformance.md` is new and carries the per-method table alongside the rest of the guest-visible surface.

- 4870938: fix: `console.log` renders objects instead of `[object Object]`

  Logging any non-string used to call `String(value)`, so `console.log({ user: 'bob' })` produced `[object Object]` and told you nothing. Arguments are now rendered as JSON when JSON can describe them — plain objects, arrays, class instances, and anything with a `toJSON()` — and fall back to `String(value)` when it cannot, so a `Map` still reads as `[object Map]` rather than `{}`. Errors log their stack, symbols no longer render as `[unprintable]`, and typed arrays keep their element list instead of serializing one entry per byte.

  Rendering reads guest properties, so it is exception-safe: a self-referencing object or a throwing getter degrades to a placeholder and never fails the run.

- 61e420c: Embed ICU data in the runtime binary. Locale-aware calls in sandboxed code (`toLocaleString`, `Intl.*`, `localeCompare`) previously aborted the whole V8 runtime process with "Fatal process out of memory: DateTimePatternGeneratorCache::CreateGenerator", leaving the sandbox unreachable for every subsequent run. They now return correctly localized output.
- 8871645: fix: inbound frames are read against the flat protocol ceiling (#127)

  Per-run frame allowances are still enforced per run, but the connection's
  read ceiling is now a constant — it can no longer shrink under an in-flight
  frame, so a large late frame for a just-completed run is discarded instead
  of costing the connection.

- 5ca5ab9: perf: receive large results without stalling the host

  Incoming chunks are joined once per frame instead of re-concatenated per
  chunk. A 15 MB result now takes ~19 ms rather than ~1.2 s.

- f186aec: perf: the frozen-clock advance no longer allocates V8 state per turn (#127)

  Clock handles are cached per isolate at install time; a turn within the
  same wall millisecond now skips V8 entirely. Clock semantics are unchanged.

- 5a5cfbe: fix: reject a supplied-but-malformed per-run global override

  A per-run `globals` override that is present but not a function (e.g. a tenant
  handler that resolves to `undefined`) now throws instead of silently falling
  back to the precompile-time default, matching the imports side.

- 03b9e46: perf: one shared watchdog thread now enforces all CPU/wall budgets (#145)

  Warm instances hold one OS thread instead of two, so deployments with hard
  per-container thread limits can keep roughly twice as many instances warm.
  Budget and timeout semantics are unchanged.

- dbd1caf: perf: instance turn loops route run events through one channel and a deadline heap (#127)

  Frame routing on a busy instance no longer scales with the number of
  in-flight runs, and boundary deadlines fire in arrival order: co-resident
  frame traffic can neither starve a run's wall timeout nor turn a run whose
  answer arrived in time into one.

- 768d839: fix: install runtime-internal globals non-enumerable

  The `__iso4_*` plumbing no longer appears in `Object.keys(globalThis)` or `for...in`; host-declared globals stay enumerable like browser globals. Sandbox code that enumerates its environment no longer trips over runtime internals.

- bf26660: fix: streamed request bodies arrived truncated when concurrent streaming runs shared a warm instance (#170)

  A run joining a busy instance could silently lose its first body chunks to a delivery race inside the runtime's instance loop; jobs and frames now share one ordered channel, so a run is always registered before its frames arrive.

- 5ca5ab9: fix: stop the runtime when the host exits without `dispose()`

  A last-resort `exit` hook now ends it. `dispose()` is still the only complete
  answer, since a host killed by a signal runs no JavaScript.

- f6b13f8: fix: a bridge handler settling after its run completed releases its streams (#127)

  A streamed body returned by a handler whose run already finished no longer
  leaves its host-side reader locked; the source is released since nothing
  will ever pump it.

- 3637971: fix: WHATWG-compliant URL in the sandbox

  The sandbox `URL` is now backed natively by the ada parser (the one Node.js
  uses) and passes the WPT URL test suite, including IDNA, relative resolution
  and non-special schemes. `URL.parse`, `URL.canParse` and the previously
  missing component setters are now available.

- 926a690: feat: the runtime child marks itself as the preferred OOM victim (#77)

  On Linux the spawned runtime raises its own `oom_score_adj` at startup, so
  a container out-of-memory kill takes the sandbox child (failed runs, a
  respawnable sandbox) instead of the Node host.

- 7aec3d4: perf: outbound frames skip the writer thread when the socket is free (#127)

  Removes the flat per-call overhead the bounded outbound queue introduced
  for short, frequent calls; the writer thread still takes over whenever the
  socket backs up, so stall isolation is unchanged.

- a1f6e4a: feat: per-global opt-out of enumerability

  The object global forms accept `enumerable: false` to keep an injected global out of `for...in` / `Object.keys` while staying callable, and new `{ kind: 'bridge', handler }` / `{ kind: 'string', expr }` object forms carry the option for what the shorthands declare. Shorthand globals stay enumerable.

- 2e6fb0f: fix: an abort that arrives before its run starts still lands gracefully (#127)

  A Terminate (or connection loss) racing ahead of the run's dispatch is now
  remembered and answered when the run arrives, instead of falling back to
  the host-side teardown timeout.

- 1925209: fix: top-level `await` in prefix code no longer fails `prepare()` (#55)

  The runtime now drains the microtask queue until the prefix's evaluation
  promise settles. Two new error codes state the remaining limits:
  `ERR_PREFIX_BRIDGE_CALL` and `ERR_PREFIX_DID_NOT_SETTLE`.

- 1ed87b3: fix: identify runtime web types by an internal construction-time tag

  Serializing a `Headers`, `Request` or `Response` no longer depends on the classes being intact on `globalThis`, and overriding `Symbol.hasInstance` can no longer change how an instance crosses the boundary.

- c0de1ab: fix: preserve an own `__proto__` key crossing into the sandbox

  Rebuilding a host-supplied plain object no longer triggers the prototype setter,
  so an own-enumerable `__proto__` key (e.g. from `JSON.parse`) crosses as data
  instead of being silently dropped.

- cf037f8: perf: cut fixed per-run overhead — ~4 % hot-run latency, ~6 % throughput

  Per-run trace logs are off by default; set `ISO4_V8_TRACE=1` to restore them.
  Prefix snapshots are shared by handle instead of copied twice per run.

- 3b4c07c: feat: remove WebAssembly from the sandbox

  The `WebAssembly` global is deleted from every context, and wasm code generation is denied isolate-wide underneath. Sandbox code should feature-detect with `typeof WebAssembly === 'undefined'`, like in a browser without wasm.

- 9819e84: fix: reject URL credentials and control-char statusText in the sandbox

  `new Request(url)` now throws when the URL includes credentials (fetch spec),
  and `new Response` rejects a `statusText` containing control characters
  (mirroring workerd) — so these fail on the user's line rather than host-side.

- 51e824d: fix: keep resource limits armed through result serialization

  Serializing a run's result executes guest getters, so it now stays under the
  run's CPU, wall and memory budgets; serialization time counts against
  `cpuTimeMs`/`wallTimeMs`.

- 6c8c0da: fix: rehydrate only host-emitted host-type descriptors, stamped per session

  Host-to-sandbox `Headers`/`Request`/`Response` descriptors now carry a random per-sandbox stamp negotiated at connection setup, and the runtime rebuilds only stamped descriptors. Structured data passed into a run can no longer be reinterpreted as a host type, and no property name is reserved anymore.

- 343da7a: fix: replace the argv auth token with a kernel-enforced private socket directory

  The runtime socket now lives in a fresh owner-only (0700) per-sandbox directory, so access is enforced by the kernel at connect time. The token is gone from the spawn args and the wire handshake (`@iso4/sandbox` and `@iso4/v8-*` are released in lockstep).

- 3504569: fix: an instance thread that fails to spawn fails only its own run (#127)

  Under process resource exhaustion the affected run now reports
  ERR_INTERNAL and the connection keeps serving, instead of the runtime
  panicking the connection's demux.

- 5ca5ab9: fix: clean up the runtime process when `createSandbox()` fails

  A failed startup left the runtime running with no `Sandbox` to dispose it. A
  runtime that exits during startup is now reported with its exit code instead
  of a socket timeout.

- 985e9b6: fix: stream frames must carry a real run id (#127)

  An unattributed stream frame (run id 0) now tears the connection down as a
  protocol desync instead of being matched to a run by stream id — with
  several runs on one connection that guess could credit or cancel the wrong
  run's body stream. The production runtime always tags stream frames.

- 6cb167b: feat: stream large Request/Response bodies into the sandbox

  A host body that outgrows a 64 KiB probe now crosses as a stream pumped under flow control instead of being buffered whole: lower memory, and the sandbox starts reading on the first chunk via `.body` or the body helpers. Small bodies keep the buffered path unchanged; returning a streamed body to the host still requires reading it first.

- ba357d0: fix: identify runtime web types independently of one another during serialization

  Serializing a `Headers`, `Request` or `Response` no longer fails just because sandbox code removed or shadowed one of the other classes on `globalThis`.

- 3586fcd: feat: `waitUntil()` lets a run finish background work after its result

  Sandbox code can register background work with the new `waitUntil(promise)` global (also importable from `iso4:runtime`); the caller gets the result immediately and the work keeps running up to a configurable grace budget (`limits.graceMs`, default 30 s). The outcome arrives as `result.waitUntil`, a never-rejecting promise with status and telemetry.

## 0.4.1

### Patch Changes

- b51d9cd: Rename `sandbox.precompile()` → `sandbox.prepare()` and `prefix.run()` → `prefix.execute()`. The new names are the canonical API; the former names remain as **deprecated aliases** with identical behavior (they delegate to the same implementation) and are slated for removal in a future major. No behavior change — existing code keeps working. `Sandbox.prepare` and `Prefix.execute` are first-class members of the public type surface; `precompile`/`run` carry `@deprecated` JSDoc.

## 0.4.0

### Minor Changes

- 4126420: Every `RunResult` now reports what the run did, measured inside the Rust runtime: `cpuTimeMs` (active V8 execution time, bridge waits excluded — `durationMs` remains wall-clock time) and `bridgeCalls`, one metadata record per bridge call attempt in attempt order — resolved name (`fetch`, `tools:search.query`), start offset and round-trip duration on the run's clock, argument/response byte sizes, and outcome. Attempts blocked by `maxBridgeCalls`/`maxBridgeCallBytes` are included with `blocked: true`, so runs that hit a limit show exactly which attempt crossed it. Payloads are never captured, keeping the report cheap enough to stay always-on. Aborted runs report zeros and an empty list for now (the abort teardown precedes the runtime's result frame; see #36).
- 9332cca: Aborting a run now terminates it gracefully whenever possible, so the aborted `RunResult` carries real telemetry instead of synthesized zeros. Previously an abort destroyed the socket and TypeScript fabricated the result (`durationMs: 0`, `cpuTimeMs: 0`, `bridgeCalls: []`) — which meant every durable-isolates suspension (implemented as an abort) lost its per-call bridge records. Now TypeScript sends a `Terminate` frame carrying the run ID; the Rust runtime, parked in its bridge-wait poll loop, stops the run and replies with a real `ERR_ABORTED` result reporting `durationMs`, `cpuTimeMs`, and the bridge-call records collected up to the abort. The connection stays healthy and is reused rather than reconnected. This covers the case that matters most — suspensions always happen while the sandbox is awaiting a bridge call, exactly when the runtime can receive the frame. A run stuck in a tight synchronous loop can't be reached this way, so after a short grace period TypeScript falls back to today's socket teardown and synthesized (zeroed) result; the busy isolate is still reclaimed by its CPU guard.
- 0fee306: Host-import modules are now built natively by the Rust runtime from structured shape data instead of being lowered to generated JavaScript source in the client. Previously the client walked a host-module object and emitted ESM text — data leaves printed as JS literals, function leaves as `__iso4_call(<id>, …)` stubs — an injection-adjacent codegen surface, and the runtime only ever saw opaque source. The module shape now crosses the wire as plain data (function-leaf markers, data leaves as `WireValue`s, nested objects as trees); the runtime materialises data leaves with the value codec, builds function leaves as async trampolines from a fixed factory (the handle ID passed as a number, never printed into source), and hands the values to a fixed-shape module through V8's `import.meta` callback. Host modules remain ordinary source-text modules, so prefix snapshots capture their bindings as plain JS exactly as before.

  The runtime owns the handle → `<specifier>.<path>` table, so `RunResult.bridgeCalls` records now arrive with **fully resolved names** for host-import calls (e.g. `tools:search.query`) straight from the runtime — the client-side name resolver is gone — and `BridgeCall` frames carry the resolved import target (`targetKind: import` + specifier + leaf path) instead of a dispatcher name and a numeric handle argument.

  Undeclared-import rebind validation moved into the runtime: `prefix.run()` sends only the rebind locations, and the runtime checks them against the shape declared at `precompile()`, rejecting undeclared specifiers/paths, data leaves, and source modules with `ERR_UNDECLARED_BINDING` — the same enforcement point that guards undeclared globals, no longer bypassable by a non-TypeScript client. Compile-time enforcement via `RebindImports<M>` is unchanged.

  Wire-protocol change (`ImportBinding` is now tagged source/host with a shape tree; `PrefixRun` carries `ImportRebind` locations; `BridgeCallRecord` carries a resolved `name` and drops `rawName`/`importHandleId`): `@iso4/sandbox` and the `@iso4/v8-*` runtime binaries must be released together.

- 2f0e296: Host globals are now installed natively by the Rust runtime instead of by prepending generated JavaScript to the user's code. Previously `processGlobals` turned string globals and `BridgeWithShim` wrappers into source text and pasted it in front of the run's code, which shifted every line of user code so sandbox stack traces pointed at the wrong lines, and interpolated the global's name into an identifier position in the generated wrapper.

  The client now sends each global as structured data — a `GlobalDef` tagged `bridge`, `string`, `data`, or `shim` — and the runtime installs it directly on the sandbox global object via the V8 API. String expressions and shim wrappers are evaluated as their own scripts with their own filenames, so **user code always starts at line 1 and its stack traces are correct**, and a global's name only ever travels as a string passed to `object.set` (or a `WireValue`) — never interpolated into code.

  Adds a new **data-valued global kind** for passing a plain constant: `globals: { config: { kind: 'data', value: … } }`. The value crosses the wire as a `WireValue` (same supported set as host-module data leaves — primitives, `bigint`, `string`, `Uint8Array`, plain objects/arrays) and is materialised natively, removing the need to hand-roll a `JSON.stringify`-into-a-string-expression global. Data globals, like string globals, are constants and cannot be rebound per `prefix.run()`.

  For precompiled prefixes, string/data globals and shim wrappers are baked into the snapshot at `precompile()` time exactly as before, so only bridge stubs are re-installed per `prefix.run()` — the repeated-run hot path is unchanged.

  Wire-protocol change (the `globals` field of `Run`/`Precompile`/`PrefixRun` is now a `List<GlobalDef>` instead of a name list): `@iso4/sandbox` and the `@iso4/v8-*` runtime binaries must be released together.

- f1ccb9d: The Rust runtime now owns the resource-limit defaults; the client sends only the limits the caller explicitly set. Previously the default numbers (64 MB memory, 5 s CPU, 30 s wall, 10 bridge calls, 16 MiB export/bridge-payload caps, 1 MiB stdio caps) were filled in client-side before every Run/Precompile/PrefixRun and shipped as concrete values on the wire, so the same constants were documented in three places (TS code, `types.ts` jsdoc, Rust doc comments) that could drift, and any non-TS client had to re-implement them to get safe behavior.

  Each `ResourceLimits` field is now `Optional<u32>` on the wire: absent means "apply the runtime default", an explicit `0` still means "no limit" (distinct from absent). Rust resolves any absent field from a single set of `DEFAULT_*` constants in `native/v8-runtime/src/ipc.rs` — the source of truth. The public `ResourceLimits` fields become optional to match (`limits` is `ResourceLimits` rather than `Partial<ResourceLimits>` at the call sites), and their `@default` jsdoc now documents the runtime defaults it mirrors. Effective behavior for existing callers is unchanged; the defaults are identical.

  Wire-protocol change (limits payload shape): `@iso4/sandbox` and the `@iso4/v8-*` runtime binaries must be released together.

### Patch Changes

- 91e6b59: Bridge limit violations (`maxBridgeCalls`, `maxBridgeCallBytes`, function arguments) now terminate V8 execution immediately and uncatchably, as DESIGN.md always specified. Previously they were thrown as catchable JS exceptions: sandbox code could `try/catch` past a violation in the synchronous window before the next microtask checkpoint, keep making (blocked) call attempts, or even complete the run successfully despite the violation. Host handler errors are unchanged and remain catchable in the sandbox.

## 0.3.1

### Patch Changes

- e7e0004: `result.durationMs` now has microsecond resolution (e.g. `0.347`) instead of being truncated to whole milliseconds. Sub-millisecond runs previously reported `0`.
- 7ee7e57: Exported `Uint8Array` values now arrive on the host as a real `Uint8Array` instead of an index-keyed object. Unsupported types (`Date`, `Map`, `Set`, `RegExp`, `ArrayBuffer`, typed arrays other than `Uint8Array`, class instances) now fail with a clear error in both directions instead of silently turning into `{}`. `Date` was also removed from host-module data leaves so what goes in matches what can come back out.

## 0.3.0

### Minor Changes

- f25cbd8: Add async context propagation inside the sandbox via a minimal, Node-compatible `AsyncLocalStorage`, imported the standard way:

  ```js
  import { AsyncLocalStorage } from "node:async_hooks";
  const als = new AsyncLocalStorage();
  await als.run(store, async () => {
    /* ... */ als.getStore();
  });
  ```

  Sandboxed run/postfix code can now carry an ambient value across `await` points — a trace id, a durable-workflow step key — without threading it through every call, and concurrent async chains stay isolated (a module-level variable gets this wrong). The canonical use case is a `step.do(name, fn)` shim whose nested-step key is built from an `AsyncLocalStorage`, so a step nested inside another produces `parent/child` and never collides.

  - Only `run(store, callback, ...args)` and `getStore()` are implemented — the concurrency-safe core.
  - Built on V8's continuation-preserved embedder data (the same primitive modern Node's `AsyncContextFrame` uses). No promise hooks are registered, so runs that never use it pay nothing; when used, the small per-`await` cost bills to `cpuTimeMs`/`wallTimeMs`, never to the bridge-call budget.
  - Always available to run code with no host opt-in, like `console`. **Not** available in `precompile()` (prefix) code — the native bindings can't be captured in a V8 startup snapshot. See DESIGN.md §16.
  - `node:async_hooks` is the sole runtime-provided `node:*` module; a host-declared import of the same specifier takes precedence.

  The `@iso4/v8-*` native binaries and `@iso4/sandbox` are version-fixed and release together.

### Patch Changes

- f25cbd8: Fix a crash where `precompile()` with an unresolvable import (or otherwise un-instantiable prefix module) could segfault the runtime process instead of returning an error. Precompile now validates the prefix in a throwaway isolate before building the snapshot, so a bad prefix — syntax error, unresolved import (including `node:async_hooks`, which is intentionally not available in prefix code), or throwing top-level code — fails cleanly with the appropriate error (e.g. `ERR_MODULE_NOT_FOUND`).

## 0.2.2

### Patch Changes

- 9958d76: Restore thrown-error shape across the bridge: direct props in the sandbox, `error.fields` on the host.

  - **Host → sandbox:** a host handler error's own-enumerable properties (e.g. `status`, `reason`, a custom `reasoning`) are now re-attached as **direct own properties** on the Error the sandbox catches — `e.status` instead of the previous `e.data.status`. Reserved keys (`name`/`message`/`stack`/`__proto__`) can never be injected through the payload. Rethrowing the caught error (or spreading it into a fresh one) round-trips all fields to the host.
  - **Sandbox → host (breaking rename, pre-1.0):** `RunResult.error.data` is now `RunResult.error.fields`, typed `Record<string, unknown>` — a record of _all_ extra own-enumerable props, so a thrown error's own `data` property lands as `fields.data` and nothing can collide with `error.code`. `stack` stays a dedicated top-level `stack?: string`; `name`/`message`/`stack` are reserved and never appear inside `fields`.
  - **Thrown primitives fixed:** `throw "some string"` in the sandbox now produces a clean `{name: 'Error', message: 'some string'}` — previously it carried a literal `"undefined"` stack and the string's character indices as data.

## 0.2.1

### Patch Changes

- 00f072d: Propagate host-handler error `name`, `message`, and `data` across the bridge (#22).

  When a host global/import handler throws, the sandbox now receives a real `Error` whose `name` matches the thrown error (built-in names like `TypeError` use the matching constructor, so `instanceof` works), with own-enumerable properties beyond `name`/`message`/`stack` carried as `e.data`. The host **stack is deliberately never sent** into the sandbox — it can expose host file paths and infrastructure details.

  Behavior changes (breaking, pre-1.0):

  - **Host handler errors are now catchable in the sandbox.** Previously any handler error terminated the run even when sandbox code caught it. Uncaught handler errors still fail the run with `ERR_HOST_BRIDGE`, now with `name`/`message`/`data` preserved on `RunResult.error` instead of the flattened `name: 'Error'`. Bridge limit violations (`maxBridgeCalls`, `maxBridgeCallBytes`, function arguments) remain fatal.
  - The `BridgeResponse` wire format gained an error `data` field (protocol version stays at 1 pre-1.0). `@iso4/sandbox` and the `@iso4/v8-*` binaries must be upgraded together — they are version-fixed and release in lockstep.

## 0.2.0

### Minor Changes

- 0fca967: chore: add `status` discriminant and abort `reason` to `RunResult`

  `RunResult` now carries an explicit `status: 'completed' | 'failed' | 'aborted'`, promoting a deliberate abort to a first-class outcome instead of leaving it indistinguishable from a genuine failure. Aborted runs additionally expose `reason` — the value passed to `AbortController.abort(reason)`.

  This is **additive and backward compatible**:

  - `ok` stays as a convenience alias for `status === 'completed'`, so `if (result.ok)` is unchanged.
  - Aborted results keep `error` with `code: 'ERR_ABORTED'`, so existing `!result.ok && result.error.code === 'ERR_ABORTED'` checks keep working.
  - New code can switch on `result.status` and, for aborts, read `result.reason`.

  ```ts
  const result = await sandbox.run({ code, signal });
  switch (result.status) {
    case "completed":
      use(result.exports);
      break;
    case "failed":
      handle(result.error);
      break;
    case "aborted":
      suspend(result.reason);
      break; // reason = whatever abort(reason) received
  }
  ```

## 0.1.0

### Minor Changes

- 2cdad7a: feat: honor AbortSignal during an in-flight run

  `sandbox.run({ signal })` and `prefix.run({ signal })` now observe an `AbortSignal` that fires **while a run is executing** — previously the signal was only checked once at run entry, so a mid-run `controller.abort()` was a no-op until the run finished naturally or hit `wallTimeMs`.

  Aborting mid-run now:

  - Resolves the run with `{ ok: false, error: { code: 'ERR_ABORTED', name: 'AbortError' } }` promptly, without waiting for `wallTimeMs`.
  - Works while a host bridge call is in flight: the connection is torn down so the Rust isolate is reclaimed, and any late `BridgeResponse` the handler produces is discarded (the sandbox never observes a return value for the call that was in flight when the abort landed). This makes `controller.abort()` from inside a bridge handler a spoof-proof way to stop a run — sandbox code cannot catch or swallow it.
  - Leaves the pool healthy: the torn-down slot is replaced with a fresh connection, so other runs and subsequent runs are unaffected.

  Note: aborting a purely CPU-bound run resolves the `run()` promise immediately, but the abandoned isolate is only reclaimed when its CPU guard fires (bounded by `cpuTimeMs`, not `wallTimeMs`).

- 91fc138: feat: propagate JS error name and structured data across the sandbox bridge

  `RunError.name` now reflects the actual JS error name (`TypeError`, `RangeError`, custom names via `error.name = '…'`) instead of always being `'Error'`. For `ERR_USER_CODE` errors, a new optional `data` field carries the thrown error's own enumerable properties (excluding `name`, `message`, `stack`) serialised via the same WireValue path as exports — functions and other non-serialisable values are silently dropped.

  Non-object throws (`throw 'string'`, `throw 42`) keep `name: 'Error'` and `data: undefined`.

## 0.0.4

### Patch Changes

- fbe4332: feat: import support

## 0.0.3

## 0.0.2

### Patch Changes

- 1d49cd7: chore: adjust binary peer dep version

## 0.0.1

### Patch Changes

- 88554a4: initial release
