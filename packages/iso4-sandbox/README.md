# @iso4/sandbox

Fast, sandboxed V8 isolate runtime for agent-generated JavaScript. Runs user
code in a separate Rust process for full crash isolation — an OOM or panic in
the sandbox kills only the subprocess, not your host application. All sandboxes
of one app share that process (see [One backend per app](#one-backend-per-app)).

Built for the prepare-once, call-many pattern: prepare host setup (globals,
libraries, tool bindings) together with the code that uses them once, then
call its exports many times in parallel. Every run gets its own limits,
guards, and bridge bindings; one-off `sandbox.run()` always gets a fresh
isolate, while prefix runs reuse resident warm instances when one is free
(see below).

> **Status:** core execution works end-to-end. Not yet at 1.0 — every API,
> option, and observability surface (including `stats()`) may still change.

## Install

```sh
npm i @iso4/sandbox
# hardened fetch defaults (recommended):
npm i @iso4/fetch
```

Prebuilt binaries exist for macOS (arm64; Intel Macs are not supported) and glibc Linux (arm64, x64;
glibc ≥ 2.34 — Debian 12 "bookworm" / Ubuntu 22.04 or newer). musl-based
images such as Alpine (`node:*-alpine`) are **not supported** — the binary
won't start there; use a `node:*-slim` image instead ([#186](https://github.com/schplitt/iso4/issues/186)
tracks musl support).

On Linux the V8 child sandboxes itself with Landlock and a seccomp syscall
filter, so it needs Linux 5.13 or newer with `landlock` in the kernel's LSM
list, and, in a container, a seccomp profile that allows the `landlock_*` and
`seccomp` calls. Where Landlock or seccomp is unavailable the child
refuses to start and says why on stderr. `ISO4_NO_OS_SANDBOX=1` in the
environment of the app turns this OS sandbox off; use it only as an emergency
switch. It has to be the same in all processes of the app that call
`createSandbox()`: another value throws a `TypeError`.

## Quick start

```ts
import { createSandbox } from '@iso4/sandbox'
import { createSafeFetch } from '@iso4/fetch'

const sandbox = await createSandbox({ memoryMb: 128 }) // per-isolate heap cap

// Store the code once under your own id; it is evaluated on each cold start
const prefix = await sandbox.prepare({
  id: 'users',
  code: `
    const config = { apiBase: 'https://api.example.com' }
    export default async () => {
      const res = await fetch(config.apiBase + '/users')
      return { count: res.length }
    }
  `,
  globals: {
    fetch: createSafeFetch({ policy: ({ host }) => host === 'api.example.com' }),
  },
})

// Call its exports — as many times as needed
const result = await prefix.call({
  export: 'default',
  limits: { cpuTimeMs: 200, wallTimeMs: 5_000 }, // heap cap: prepare({ memoryMb }) or the sandbox default
})

if (result.ok) {
  console.log(result.value) // { count: 42 }
} else {
  console.error(result.error.code, result.error.message)
}

await sandbox.dispose()
```

`id` is required: any non-empty string of at most 200 UTF-8 bytes. Preparing
an id the sandbox still holds with the same code and `memoryMb` returns
another handle to the same prefix; the sandbox gives it up when its last handle
is disposed. Other code or other memory limits under a held id throw
`ERR_PREFIX_ID_TAKEN`.

`prefix.dispose()` ends the calls of that handle only. Calls not sent to
the runtime yet reject with `ERR_PREFIX_DISPOSED`: one queued for a slot or
a connection at once, one still serializing its arguments once they have
been read. Calls already running finish, or, with `mode: 'abort'`, are
hard-aborted as if their `hardAbortSignal` fired and resolve with
`status: 'aborted'` (`reason` is the `ERR_PREFIX_DISPOSED` error); the
`waitUntil` work of calls that already returned is cut too. `dispose()`
does not wait for running calls; `await using` disposes gracefully.

```ts
await prefix.dispose() // graceful: running calls finish
await prefix.dispose({ mode: 'abort' }) // also stops this handle's running calls
```

> `sandbox.prepare()` is the current name. The former name,
> `sandbox.precompile()`, remains as a deprecated alias with identical
> behavior and will be removed in a future major.

## How globals work

`globals` wires any non-reserved name directly into the sandbox's global
object as a bridge stub. The bridge is fully generic — `fetch` is not
special-cased:

```ts
const options = {
  globals: {
    searchWeb: async (query: string) => {
      const res = await fetch(`https://api.example.com/search?q=${encodeURIComponent(query)}`)
      return res.json()
    },
  }
}
```

Functions in bridge return values are currently dropped — return plain data,
not class instances with methods.

A global name can be any well-formed string the runtime does not reserve.
One that is not a JavaScript identifier
(`my-tool`, `user.lookup`) or is a reserved word (`class`) is reachable only
as `globalThis['my-tool']`, not by bare name.

`@iso4/sandbox/utils` exports the name rules. `SANDBOX_GLOBALS` is a `Set`
of every name a fresh sandbox already defines. Check generated names against
it before installing them. `RESERVED_WORDS` is a `Set` of names that cannot be
a binding in module source, such as `class` or `eval`; iso4 refuses
host-module export names in it, except `default`.

`prepare()` stores the prefix without running it, and checks only what needs
no isolate: global names, the import shape, and option ranges. A prefix that
does not compile, throws, or imports something unknown fails its first run
with the prefix's own code (`ERR_USER_CODE`, `ERR_MODULE_NOT_FOUND`,
`ERR_IMPORT`, `ERR_PREFIX_BRIDGE_CALL`, `ERR_PREFIX_DID_NOT_SETTLE`,
`ERR_WARMUP_LIMIT`). Validate it yourself where it matters — parse the
source with a tool such as `oxc`, or do one trial run (its instance stays
warm, so nothing is wasted):

```ts
const prefix = await sandbox.prepare({ id: 'checkout', code })
// Call a side-effect-free export; a failure of the prefix itself carries `stage: 'prefix'`.
const check = await prefix.call({ export: 'ready' })
if (!check.ok && check.error.stage === 'prefix')
  throw new Error(`broken prefix: ${check.error.message}`)
```

A failure of the prefix itself carries `error.stage === 'prefix'`, so a
host can tell it from a failure of the run code. The runtime remembers it:
`prefix.status` becomes `'broken'`, `prefix.error` holds the failure, and
every later `call()` rejects with `ERR_PREFIX_BROKEN` (its
`cause` is that failure) without booting an isolate. `dispose()` still
works; the only retry is a new `prepare()`. Failures that depend on load
(`ERR_WARMUP_LIMIT`, `ERR_MEMORY_LIMIT`) never break a prefix. A call on a
prefix the runtime no longer holds returns `ERR_PREFIX_UNKNOWN`.

To check generated names before `prepare()` instead of getting a failed
setup back, import the predicates from `@iso4/sandbox/utils`. That entry
never loads the client or the native binary:

```ts
import { isValidExportName, isValidGlobalName } from '@iso4/sandbox/utils'

for (const name of Object.keys(tools)) {
  if (!isValidExportName(name))
    throw new Error(`'${name}' cannot be a host-module export`)
}
if (!isValidGlobalName(globalName))
  throw new Error(`'${globalName}' cannot be a host global`)
```

`isValidExportName` answers whether a string can be a key of a host-module
object in `imports`: an identifier per `IDENTIFIER_NAME` (Unicode included,
so `café` is fine) that is not in `RESERVED_WORDS`, or `default`, which maps
to the module's default export. `default` cannot be written as
`export const default` in generated source. `isValidGlobalName` is the check `prepare()` and
`run()` apply to host global names: any well-formed string except the
runtime-owned names (`console`, `Response`, `NaN`, …), a copy of the
runtime's list that a test checks against the runtime. Names starting with
`__iso4_` are iso4's internal namespace (the dispatcher, shim handlers): a
host global there may be silently overwritten or dropped, and
`isValidGlobalName` does not flag it.

## TypeScript-checked rebinding

`prepare()` infers the globals shape `G` from what you pass, and the
returned `Prefix<G>` only allows rebinding those names at call time:

```ts
const prefix = await sandbox.prepare({
  id: 'agent',
  code,
  globals: { fetch: defaultFetch, myTool: defaultTool },
})

prefix.call({ export: 'default', globals: { fetch: perUserFetch } }) // ✅ rebind one
prefix.call({ export: 'default', globals: { unknown: handler } }) // ❌ TS error
```

## Resource limits

`prepare({ limits })` sets the defaults for every call on that prefix. A call's
own `limits` overrides them field by field; anything set in neither place
takes the runtime default.

```ts
const prefix = await sandbox.prepare({ id: 'agent', code, limits: { cpuTimeMs: 200, maxBridgeCalls: 10 } })

prefix.call({ export: 'default' }) // cpuTimeMs 200, maxBridgeCalls 10
prefix.call({ export: 'default', limits: { cpuTimeMs: 50 } }) // cpuTimeMs 50, maxBridgeCalls 10

prefix.call({
  export: 'default',
  limits: {
    cpuTimeMs: 200, // active JS execution only (await time excluded)
    wallTimeMs: 5_000, // hard cap including async waits
    // memoryMb: per prefix via prepare({ memoryMb }) or the sandbox default —
    // never per prefix-run, the cap is baked into the shared warm isolates.
    // One-off sandbox.run() may set limits.memoryMb (fresh isolate anyway).
    maxBridgeCalls: 10, // max host-bridge calls per run (0 = unlimited)
    maxBridgeCallBytes: 0, // max bytes per bridge call (0 = 64 MiB framing cap)
    maxExportBytes: 0, // max bytes of encoded exports (0 = unlimited)
    maxStdoutBytes: 0, // per-run console capture caps (0 = unlimited)
    maxStderrBytes: 0,
  },
})
```

## Warm instances and the memory budget

Runs against a prepared prefix are served by **warm instances**: resident
isolates with the prefix already evaluated, so boot and prefix evaluation
are paid once instead of per run. Automatic — no flag, no separate API.

Warmth is a cache, never a guarantee. An instance can vanish between any
two calls (memory pressure, `dispose()`), and a run interrupted
**mid-execution** — a CPU or memory limit firing, or an abort landing on
actively running code — costs its instance: the next call cold-starts
clean. Failures that arrive while a run is _waiting_ (a wall timeout during
a host call, an abort of a suspended run, a dropped connection) fail that
run alone and the instance keeps serving, state intact. Don't rely on state
carrying over either way: `globalThis` writes and patched builtins stay
visible to later runs until eviction silently wipes them. Keep durable
state in a database and do expensive setup lazily in the handler
(`conn ??= await connect()`).

Carryover is not an isolation boundary. Because a warm instance is reused
across runs of the same prefix, one run can change what a later run sees —
including reassigning the runtime's own globals (`Response`, `fetch`, …) or
patching prototypes, which then affects that later run. This is intended and
matches a shared-isolate worker: run one prefix only for callers that trust
each other, and give mutually-distrusting workloads separate prefixes.

Instances of one prefix share no state with each other, but one instance can
serve several calls at once: while one waits on I/O, another runs. Those calls
can come from different sandboxes of your app. Top-level names never collide
across runs (each run is its own module). A prefix that can't finish evaluating
under the fixed warm-up budget fails the cold-starting call with
`ERR_WARMUP_LIMIT`. `console.*` from prefix evaluation arrives on the
cold-starting call's result.

Residency is bounded by memory, not by a count:

```ts
const sandbox = await createSandbox({
  memoryMb: 128, // default heap cap per isolate (override per prefix at prepare())
  memoryBudgetMb: 2048, // RSS mark for the one runtime process of your app (> 0)
  hostReserveMb: 128, // container memory held back for all Node processes of your app
})
```

`memoryMb` counts objects and buffers together (the V8 heap plus
`ArrayBuffer` memory, the `memoryBytes` figure). It means two different things
depending on whether the isolate is reused.

**On a prefix**, the number is the retirement line: an instance whose memory sits
above it when two runs in a row finish takes no new runs and drops once the
runs it is already serving complete. Nothing fails. The terminating line sits a
headroom band above it (`round(sqrt(8 × memoryMb))` MB, so 128 → 160); crossing
_that_ at the end of a step kills the run and fails its co-residents. The band is what lets a grown instance be replaced instead of
killing a run at the number — an optimization for reuse.

```ts
await sandbox.prepare({ id: 'big', code, memoryMb: { soft: 96, hard: 256 } }) // exact lines
await sandbox.prepare({ id: 'strict', code, memoryMb: { hard: 128 } }) // terminate at 128, never retire
```

**On a one-off `run()`**, a run that holds more than `memoryMb` when one of its
steps ends fails with `ERR_MEMORY_LIMIT`. Within one step a run can go past
it (objects and buffers are guarded separately mid-step, and an allocation in
flight may finish); it is caught at the latest when the step ends. A fresh isolate is never
reused, so there is nothing to retire and no band. It takes a plain number for
the same reason: a soft line would be inert. A single allocation far past the
limit (a huge array or string built in one step) can still end the runtime
process and every run in it.

The runtime watches its own process RSS. At or above `memoryBudgetMb` it
evicts idle instances (largest heap × longest idle first) and stops adding new
warm ones until RSS falls back to 80 % of the mark. Meanwhile a prefix run with
no warm instance executes on a cold one-off isolate, and one that would join a
warm instance already serving runs fails with `ERR_CAPACITY_MEMORY`. `maxConcurrentRuns` caps concurrent runs; this caps
memory.
The default is derived from the memory available to the process
(container-aware), so most hosts never set it: 80 % of the container limit
minus `hostReserveMb`, the memory your Node processes use (this line does not
meter Node) — set it to their peak, raise it when they cache heavily,
`0` to hand the sandbox the whole limit.

Both numbers count for the whole backend, not per sandbox. With several cluster
workers, `hostReserveMb` must cover all of them and the main process together;
the default of 128 is meant for one small Node process.

In a container with a memory limit, everything in it counts as well, Node
included. A run that needs a new isolate also fails with `ERR_CAPACITY_MEMORY`
if its heap ceiling does not fit under 90 % of the limit, and so does the start
of a new sandbox process while the container is at or above that. Idle instances are
dropped meanwhile. If the container still reaches 95 %, the sandbox process is
ended before the system kills something: its runs fail with
`ERR_CHILD_CRASHED`, the message names the memory, and a new process starts once
there is room. A small container that fills very fast can still run out first.

Above the budget sits the admission line, and a run that needs a new isolate
whose heap ceiling would cross it fails with `ERR_CAPACITY_MEMORY` rather than
risking the container. That refusal is honest, not a bug to route around:
nothing ran, the telemetry is zero, and a retry a moment later usually
succeeds. The runtime does not evict warm instances to squeeze the refused
run in — eviction hands the freed pages to V8's pool, which the _next_
isolate draws from, so the process's measured RSS the line compares against
does not move for seconds either way. Instead the budget mark sheds idle warmth
gradually while the line holds, and V8 returns what it no longer needs to the
operating system on its own. If refusals are routine rather than occasional,
the container is genuinely too small for `maxConcurrentRuns × memoryMb` —
`createSandbox` warns at startup when those two contradict each other.

`sandbox.stats()` reports the live picture — active runs, queue depth, warm and
idle instance counts, summed idle memory, `budgetBytes` / `rssBytes`, whether the
runtime is currently `underPressure`, and per-prefix counts. `activeRuns`,
`queueDepth`, `slotLimit` and `openConnections` are those of this sandbox;
everything about memory and warm instances is that of the whole backend. It
answers on a dedicated connection, so it works even when every run slot is busy.

## Concurrency, and why shedding is yours

How many runs execute at once is the runtime's decision, not a constant. It
derives the number from the shape of the runs it is serving —
`5 × cores × wall^0.7 ÷ cpu^1.2` over the uncontended minimum wall and CPU
time of each prefix, recomputed after completions 1, 2, 4, 8 and 16, then
every 32 — so a prefix that waits 200 ms on an upstream call is granted
thousands of slots while one that burns a core for 3 ms is granted a
handful. Callers beyond the current number queue FIFO, `stats()` reports it
as `slotLimit`, and a run that had to wait carries `queueWaitMs` on its
result.

```ts
const sandbox = await createSandbox({
  maxConcurrentRuns: 64, // pins the number — derivation is off entirely
  maxQueuedRuns: 10_000, // waiters behind it; past this, ERR_QUEUE_FULL
})
```

Both options count per sandbox object. The derived number is for the whole
backend, and its sandboxes split it. A `maxConcurrentRuns` set by hand is used
as it is, even if all together exceed the derived number; sandboxes without one
share what is left, at least one run each.

That number is about the sandbox, not about your process. For wait-heavy
work it grows into the thousands, and every one of those runs is also
promises, frames and host handlers on **your** Node event loop — the same
loop serving your own requests. Measured on an 8-core pod against runs that
wait 250 ms on a host call: ~8k concurrent runs sustain ~28k runs/s at ~43 ms
event-loop delay, while ~12k push that delay to ~286 ms and throughput _down_
to ~22k/s. Zero errors at either level — nothing fails, the process just gets
slow, your own request handling included.

Neither side refuses on that. The runtime grants without enforcing and never
looks at your event loop, so the ceiling is yours to impose: keep your own
in-flight bound upstream of `call()` and reject or defer past it —
`perf_hooks.monitorEventLoopDelay()` is the signal to set it by — or pin
`maxConcurrentRuns` to a number you have measured this host at. A pin is a
fixed number, not a cap on the derived one: it opts out of derivation for
every workload the sandbox serves.

## One backend per app

All `createSandbox()` calls of one running app share one backend: one sandbox
process and the small program that watches it. That includes threads and the
workers that Node's `cluster` starts, for example in Nitro's cluster mode.
There is no option to set:

```ts
// the same line in every thread and every worker
const sandbox = await createSandbox()
```

One app means the same main process, main script and user:

- A cluster worker shares if its main script is the same file as that of the
  process that started it, or belongs to the same package: the same nearest
  `package.json`, and no `node_modules` in either path.
- Under PM2, the cluster workers of one started app share.
- A program that starts several apps from its own single file counts as one
  app. Today only another app is kept apart, not two sandboxes of one app.
  The same can happen to a manager that is started with a relative path and
  without `PWD` in its environment, and then goes into the folder of an app that
  has a file of the same name. Start such a manager with its full path.

Where this is not certain, nothing is shared and each sandbox gets a backend of
its own. The usual cases:

- `node -e` and other code without a main script;
- a main script that cannot be read from the command line. For threads and
  workers that is so once the main process has set `process.title`, so set it
  only after they have created their sandboxes;
- on macOS, or without `/proc`: a temporary directory that other users can write
  to and that has no sticky bit.

What sharing means for you:

- **Crashes.** The code of all sandboxes runs in one process. If it crashes, the
  runs of all of them fail.
- **Module state.** The same prepared code under the same `id` shares warm
  instances, and with them module state, also between workers. When a run is
  stopped in the middle of its code (a limit, a hard abort, or the end of its
  process while it computes), runs of other
  sandboxes on the same instance fail with `ERR_INSTANCE_RESET`. Use different
  ids to keep them apart. Your host functions are not shared: each call uses
  those of the sandbox that made it.
- **Settings.** `memoryBudgetMb`, `hostReserveMb` and `binaryPath` belong to the
  backend, and the first sandbox decides them. Leave them out and a later one
  takes the running values; set another value and `createSandbox()` throws a
  `TypeError` that names both. Another version of `@iso4/sandbox` throws
  `ERR_VERSION_MISMATCH`.
- **The end.** `dispose()` leaves the backend. It ends with its last sandbox, or
  with the main process of the app. Workers that outlive the main process get
  `ERR_CHILD_UNREACHABLE` for every further call, and iso4 does not try again.
- **Logs and environment.** The backend writes its log lines to the stderr of
  the Node process that started it, and takes its environment, such as `TZ`,
  from there.

## Async context (`AsyncLocalStorage`)

Sandbox code can import a minimal, Node-compatible `AsyncLocalStorage` to
carry an ambient value across `await` points — concurrency-safe, unlike a
module variable. Create it at module scope, use it in the handler:

```ts
const prefix = await sandbox.prepare({
  id: 'als',
  code: `
    import { AsyncLocalStorage } from 'node:async_hooks'
    const als = new AsyncLocalStorage()
    export default (traceId) => als.run(traceId, async () => {
      await somethingAsync()
      return als.getStore()   // traceId, even several awaits deep
    })
  `,
})
await prefix.call({ export: 'default', args: ['trace-42'] })
```

Only `run(store, callback, ...args)` and `getStore()` are provided. Built on
V8's continuation-preserved embedder data; no promise hooks, so it's free
unless used. See DESIGN.md §16.

## Calling into the sandbox

Invoke a function the module exports — `export default { fetch }` or any
named export — with real typed arguments. On a prepared prefix nothing is
compiled per request:

```ts
const prefix = await sandbox.prepare({ id: 'worker', code: workerBundle })

const result = await prefix.call({
  export: 'default.fetch',
  args: [new Request('https://example.com/', { method: 'POST', body: 'hi' })],
})
if (result.ok) {
  const response = result.value as Response // a real Response instance
}
```

`sandbox.run({ code, call })` does the same against a freshly evaluated
module. With `call` the success result carries the function's return `value`
instead of `exports` — never both. The receiver is the exported object
(`this` works); prototype methods resolve (`export default new Worker()`),
and a path that does not reach a callable fails with
`ERR_CALL_TARGET_NOT_FOUND`. `prefix.call()` also takes per-call
`globals` / `imports` rebinds of the names declared at `prepare()`.

Non-serializable **exports** no longer fail a plain run: they are absent from
`exports` and reported in `skippedExports`, so a module that exports handlers
still reads cleanly. `sandbox.readExports({ code })` wraps that for the
deploy path — load once, read the declaration exports, and get the skipped
handler names back.

### Batch event streams

Arguments cross as one blob per call, so a handler that takes an array of
events and returns an array of results pays one crossing per batch instead
of one per event. For event-shaped work this is the biggest throughput
lever available:

```ts
export default {
  transform(events) {
    return events.map((event) => ({ id: event.eventId, bucket: event.type }))
  },
}
```

```ts
const result = await prefix.call({
  export: 'default.transform',
  args: [events], // one array, not one call per event
})
```

Measured on a warm prefix over an 8-slot pool with ~750 B analytics events
(`bench/warm.bench.ts`, "batched calls"): ~98k events/sec one at a time,
~319k at 8 per call, ~365k at 32. That is 3.6× at the peak, and most of it
is already there at 8.

Two things bound it. One call runs on one slot, so a single batch of 128
comes out _slower_ than four batches of 32 running in parallel — size
batches so several are in flight across the pool. And a batch shares one
run's limits: `cpuTimeMs`, `wallTimeMs` and `memoryMb` cover the whole
array, so an oversized batch turns a per-event cost into a per-run timeout.

## Result shape

```ts
type RunResult =
  | { ok: true, exports: SandboxExports, skippedExports: string[], stdout: string[], stderr: string[], durationMs: number, cpuTimeMs: number, bridgeCalls: BridgeCallEntry[] }
  | { ok: false, started: boolean, error: RunError, stdout: string[], stderr: string[], durationMs: number, cpuTimeMs: number, bridgeCalls: BridgeCallEntry[] }

// prefix.call() / run({ code, call }) resolve to a CallResult instead:
// the success arm carries `value` (the function's return value) in place of
// `exports` + `skippedExports`; failure/aborted arms are shared.

// durationMs — wall-clock time of the run; cpuTimeMs — active V8 execution
// time (bridge waits excluded). Both measured in the runtime, µs resolution.

type BridgeCallEntry = { // recorded in the Rust runtime; one per attempt, in order
  name: string // 'fetch', 'myTool', or '<specifier>.<path>' for host-module imports
  startMs: number // offset from run start (same clock as durationMs)
  durationMs: number // round-trip the sandbox waited (handler + IPC)
  argBytes: number // serialized call payload size
  responseBytes: number // serialized response value size (0 unless ok)
} & (
  | { ok: true }
  | { ok: false, reason: 'blocked' | 'error' | 'unanswered' | 'dropped' }
)
// blocked: refused runtime-side (limit, function argument, ...), never reached the host
// error: the handler threw / rejected, or the host could not decode or encode a value
// unanswered: no answer when the run ended (handler still ran)
// dropped: the run was already aborted, the handler was never called

interface RunError {
  code: RunErrorCode
  name: string
  message: string
  stack?: string
  fields?: Record<string, unknown> // all other own-enumerable props of the thrown error
  resetCause?: 'cpu' | 'memory' | 'wall' | 'abort' | 'internal' | 'unsupported' // ERR_INSTANCE_RESET only
  culpritRunId?: number // ERR_INSTANCE_RESET only: the run whose interruption reset the instance
  stage?: 'prefix' // the prefix itself failed to evaluate on this run's cold start
}
```

`run()` never throws for sandboxed failures. `ok: false` with an error code is
the normal failure path.

`started` says whether a failed or aborted run can be repeated. `false` is a
promise that no sandbox code ran for it. Prefix code counts when this run was
the one that started the instance. If it is not certain, it is `true`:

```ts
let result = await sandbox.run({ code })
if (result.status === 'failed' && !result.started)
  result = await sandbox.run({ code }) // nothing ran the first time
```

A sandbox process that dies is a failed result too, not a thrown error:

- `ERR_CHILD_CRASHED`: the process exited while the run was in it. The run that
  caused it can be one of another sandbox of your app.
- `ERR_CHILD_UNREACHABLE`: the connection was lost or could not be opened, and
  the process was not seen to exit; or no process can be started right now, or
  ever again because the app's main process has ended.
  If the system or the container has no memory left for one, it is
  `ERR_CAPACITY_MEMORY`.

The sandbox goes on: a new process starts by itself, `sandbox.alive` stays
`true`, and runs that were still waiting use the new one. Prepared code is sent
again on its next call and starts fresh, so what it kept in memory is gone.
iso4 never repeats a run that may have started; `started: false` tells you that you can.
After the first crash the next process starts at once. If crashes repeat it waits
a little, up to 30 s, and calls wait with it, also those in the queue. A `run()` or
`prefix.call()` has 10 s from when repeated crashes first hold it up. If they still
do then, it fails with `ERR_CHILD_UNREACHABLE` and `started: false`, or with
`ERR_CAPACITY_MEMORY` if by then there is no memory for a process. An
`AbortSignal`, `prefix.dispose()` or `sandbox.dispose()` ends the wait earlier.
Other waits, such as the one for a free slot, do not have this limit, and neither
does `prepare()`. A process that cannot be started at all fails calls at once
instead, until a later try works.

`createSandbox()`, `prepare()` and `readExports()` throw an `Error` with these
codes instead, and a run throws when you call `sandbox.dispose()` while it
is going. `createSandbox()` also throws if its settings or its package version
differ from those of the [running backend](#one-backend-per-app).

Invalid options throw as well, the same way they do from `prepare()`.
`sandbox.run()` and `prefix.call()` reject with an
`Error` whose `code` is a `SetupErrorCode`: `ERR_RESERVED_NAME` (a global
name the runtime owns), `ERR_UNDECLARED_BINDING`, `ERR_FROZEN_BINDING` or
`ERR_INVALID_REBIND` (a rebind the prefix does not allow),
`ERR_PREFIX_DISPOSED`, or `ERR_PREFIX_BROKEN` (the prefix failed to
evaluate on an earlier run; `cause` is that failure). The client checks
these before anything is sent, and
the runtime repeats the checks. `prepare()` also rejects with
`ERR_PREFIX_ID_TAKEN` when its `id` is still held with other code or other
memory limits; only the runtime checks that one. A malformed option, such as a limit out of range or a
global name that is not a well-formed string, rejects with a plain
`TypeError`. Nothing ran, so retrying with the same options can never
succeed. Every other code, including a syntax error (`ERR_USER_CODE`
named `SyntaxError`), is a result.

```ts
import type { SetupErrorCode } from '@iso4/sandbox'

const setupCodes: readonly string[] = [
  'ERR_RESERVED_NAME',
  'ERR_UNDECLARED_BINDING',
  'ERR_FROZEN_BINDING',
  'ERR_INVALID_REBIND',
  'ERR_PREFIX_DISPOSED',
  'ERR_PREFIX_BROKEN',
  'ERR_PREFIX_ID_TAKEN',
] satisfies SetupErrorCode[]

try {
  const result = await sandbox.run({ code, globals })
  if (!result.ok)
    console.log('the program failed:', result.error.code)
} catch (error) {
  if (!(error instanceof Error && 'code' in error && setupCodes.includes(error.code as string)))
    throw error
  console.log('the options are wrong:', error.code as SetupErrorCode)
}
```

One code is about a _neighbor_, not your own run: `ERR_INSTANCE_RESET` means a
run sharing the same warm instance had to be terminated mid-execution
(`resetCause` says why, `culpritRunId` names it, or is `0` if it was a run of
another sandbox of your app), so this run — in flight on
the now-untrusted instance — was failed with its real partial telemetry. It is
never retried automatically, because it may already have had side effects.

Thrown errors keep their identity across the bridge, in both directions:

- **Sandbox → host**: an uncaught sandbox throw surfaces as `ERR_USER_CODE`
  with the error's real `name`, `message`, `stack`, and every other
  own-enumerable property under `error.fields` (namespaced so a custom `code`
  property can't collide with the iso4 `error.code`). `name`/`message`/`stack`
  are reserved and never appear inside `fields`.
- **Host → sandbox**: a host handler that throws rejects the sandbox call with
  a real `Error` carrying the same `name` (`instanceof TypeError` works for
  built-ins) and its extra properties re-attached directly (`e.status`,
  `e.reason`, …). Sandbox code can catch it and continue; uncaught it fails
  the run with `ERR_HOST_BRIDGE`. The **host stack never crosses** into the
  sandbox.

> Every own property you attach to a host-thrown error is visible to sandbox
> code (the auto-populated stack is the one exception). Sandbox code is
> untrusted, and this includes properties a third-party SDK attaches to its own
> error objects — so if an error may carry request context or credentials
> (an SDK's `config`/`request`/`response`), throw a clean `Error` from your
> handler instead of re-throwing it wholesale. Sanitising is the handler's job,
> the same as with any value you return.

## Architecture

V8 runs in a separate Rust subprocess communicating over a Unix domain socket.
A second small program, `iso4-supervisor`, starts and watches it: the process
ends with the last sandbox or the main process of
[your app](#one-backend-per-app), also when that one is killed, and a process
that is stuck for some seconds is ended and replaced. That can hit one long
native call that no limit interrupts, a search through a huge string for example.
A slot pool admits as many runs at once as the runtime currently grants (the
rest queue FIFO — an `AbortSignal`, e.g. `AbortSignal.timeout()`, bounds the
wait);
connections to the subprocess open on demand and are reused, and `stats()`
reports this sandbox's count as `openConnections`. Five concurrent
`prefix.call()` calls each get their own run slot and execute in
parallel.

## License

MIT
