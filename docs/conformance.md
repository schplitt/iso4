# iso4 API Conformance

What a sandbox actually sees. Every entry here was measured against the
shipped runtime, not read off a design document — where this file and
`DESIGN.md` disagree, this file is the one that was tested, and the
disagreement is a bug in one of them.

**Support markers**, borrowed from
[Cloudflare's console table](https://developers.cloudflare.com/workers/runtime-apis/console/)
because the distinction they draw is the one that matters to library code:

|     | Meaning                                                                                              |
| --- | ---------------------------------------------------------------------------------------------------- |
| ✅  | Implemented. Behaves as the spec describes, within the deviations noted.                             |
| 🟡  | Present and partial. Some of the surface is missing or narrowed.                                     |
| ⚪  | Present and inert. Callable, never throws, does nothing. Exists so feature-detecting libraries load. |
| ❌  | Absent. `typeof` is `"undefined"`; touching it is a `ReferenceError`.                                |
| 🔴  | Present and throws.                                                                                  |
| ⛔  | Ends the whole run. Uncatchable, like a CPU or memory kill.                                          |

## The shape of the surface

iso4 is not a Workers-compatible runtime and does not try to be. It is an
isolate that runs host-supplied setup code once and many pieces of untrusted
code against it. Three consequences run through everything below:

1. **No ambient I/O.** There is no network, no filesystem, no clock the guest
   can advance. Anything that reaches outside the isolate is a capability the
   host passes in explicitly as a bridge global or an import — including
   `fetch`. A sandbox with no `fetch` configured has no `fetch`. A host
   global is a property of `globalThis`; one whose name is not an identifier
   (`my-tool`) is reachable only as `globalThis['my-tool']`.
2. **The clock is frozen** (`DESIGN.md` §7.11). `Date.now()` returns the same
   value for the whole of a turn and advances only when the runtime lets it.
   Anything whose only purpose is to measure elapsed time is therefore either
   absent or inert.
3. **Two stages, one environment.** Prefix code runs once per cold start;
   run code runs per call. `prepare()` runs nothing, so a broken prefix
   fails its first run with the prefix's own code (`stage: 'prefix'`) and
   is refused with `ERR_PREFIX_BROKEN` after that. The two stages see the
   same surface on purpose. Where they differ, it is stated.

---

## Console

Wrapped the same way workerd does it (`Worker::setupContext`): we take V8's
own `console` object and replace five methods on it. Everything else stays as
V8 built it, which means it is callable and does nothing, because V8 routes
its console through a `ConsoleDelegate` and iso4 registers none.

| Method                                                                                                                                                                           |     | Destination                            |
| -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --- | -------------------------------------- |
| `log` `debug` `info`                                                                                                                                                             | ✅  | `stdout`, returned on the run's result |
| `warn` `error`                                                                                                                                                                   | ✅  | `stderr`, returned on the run's result |
| `assert` `clear` `context` `count` `countReset` `dir` `dirxml` `group` `groupCollapsed` `groupEnd` `profile` `profileEnd` `table` `time` `timeEnd` `timeLog` `timeStamp` `trace` | ⚪  | nothing                                |

Output is buffered in Rust and delivered with the run's `Result` frame — there
are no streaming log frames. Each stream is capped by `limits.maxStdoutBytes`
/ `limits.maxStderrBytes`; a line that would cross the cap is dropped whole.

### How arguments are rendered

Arguments are rendered individually and joined with a single space. Plain data
becomes JSON; anything JSON cannot describe falls back to `String(value)`.

| Argument                          | Line                                                                        |
| --------------------------------- | --------------------------------------------------------------------------- |
| `'text'`                          | `text` — strings are never quoted                                           |
| `{ user: 'bob', tries: 3 }`       | `{"user":"bob","tries":3}`                                                  |
| `[1, 2, 3]`                       | `[1,2,3]`                                                                   |
| a class instance with `a = 1`     | `{"a":1}` — own fields, like any object                                     |
| an object with a `toJSON()`       | whatever `toJSON` returns                                                   |
| `new Error('boom')`               | `Error: boom` **plus its stack**, so the line contains newlines             |
| `new Map([['k', 1]])`             | `[object Map]` — JSON renders every Map as `{}`, so the type name says more |
| `Promise`, `Set`, `RegExp`        | likewise `[object Promise]`, `[object Set]`, `/re/g`                        |
| `new Uint8Array([1,2,3])`         | `1,2,3` — binary data would otherwise serialize one entry per byte          |
| `Symbol('s')`                     | `Symbol(s)`                                                                 |
| `null`, `undefined`, `42`, `true` | `null`, `undefined`, `42`, `true`                                           |

Rendering never fails a run. It reads guest properties — `toJSON`, `stack` —
so a throwing getter or a self-referencing object degrades to
`String(value)`, and in the worst case to `[unprintable]`.

The JSON is built by iso4 rather than `JSON.stringify`, so it never holds a
whole huge string in memory: an object's JSON stops after 64 KiB, and the
marker `… [truncated by iso4]` is added after it. A typed array's element
list stops the same way. A typed array nested in an object lists its indices
only, not extra properties set on it. A typed array, and an array JSON cannot
render, never call a custom `toString` or `join`: building that string inside
V8 is what the cap avoids.

Four known limits, all of which print `[object Object]` (`[object Array]` for
an array): an object that contains itself, an object nested more than 256
levels deep, an object whose getter throws, and any object JSON rejects for
another reason, such as one holding a BigInt. A `Date` renders as a quoted
ISO string. **`%s` and `%d` format specifiers are not substituted** — the
format string and the arguments are both printed.

**Timing methods are inert, not missing.** `console.time` and friends exist so
that library code calling them does not crash, but they read no clock and emit
nothing, which keeps them consistent with the frozen clock. This matches what
Cloudflare ships.

**Per stage:**

| Stage                                     | Destination                                                                          |
| ----------------------------------------- | ------------------------------------------------------------------------------------ |
| warm-up (prefix evaluation on cold start) | delivered once, on the result of the call that paid for the cold start, then cleared |
| per call                                  | that call's own `stdout`/`stderr`                                                    |

The method surface is identical at every stage; only the destination differs.

---

## Timers

| API                             |     | Notes                                                          |
| ------------------------------- | --- | -------------------------------------------------------------- |
| `setTimeout`                    | ✅  |                                                                |
| `clearTimeout`                  | ✅  |                                                                |
| `setInterval` / `clearInterval` | ❌  | a repeating timer has no natural end, and a run must terminate |
| `setImmediate`                  | ❌  | Node-only                                                      |
| `queueMicrotask`                | ❌  | gap — see below                                                |
| `scheduler.wait()`              | ❌  | Workers-specific                                               |

Timers are implemented natively inside the instance loop — no bridge, no IPC,
no thread per timer — and virtualized onto the frozen clock. Measured
behavior:

- ids are per-run numbers; `clearTimeout` cannot reach another run's timers
- `clearTimeout` of an unknown or `undefined` id is a silent no-op
- extra arguments are forwarded: `setTimeout(fn, ms, ...args)`
- a non-function callback throws `TypeError`; the string-eval form
  (`setTimeout('1+1', 0)`) is not supported and throws the same way
- `NaN`, negative, and omitted delays all fire immediately
- equal deadlines fire in creation order
- at most 10 000 timers may be pending per run

---

## Clock, dates, and time

| API           |     | Notes                                                                                                 |
| ------------- | --- | ----------------------------------------------------------------------------------------------------- |
| `Date`        | ✅  | `Date.now()` and `new Date()` read the frozen clock                                                   |
| `Intl`        | ✅  | full ICU data is embedded; `DateTimeFormat` with no argument formats the frozen "now"                 |
| `Temporal`    | 🟡  | `Temporal.Now.*` derives from the frozen instant; the rest is V8's, and V8's Temporal is still moving |
| `performance` | ❌  | `performance.now()` exists only to measure elapsed time                                               |

The clock advances at run entry and on every frame received from the host, in
whole milliseconds, monotonically. Inside a single stretch of JavaScript it
does not move — a busy loop cannot observe time passing. This is the workerd
model, one step stricter. `Date`, `Intl.DateTimeFormat` and `Temporal.Now`
are V8's own builtins (`[native code]`, native names and property
attributes); the freeze sits in the wall clock V8 reads from its platform.

With the OS sandbox on (Linux), time zone data is read only from
`/etc/localtime` and `/usr/share/zoneinfo`.

---

## Encoding and URLs

| API                                       |     | Notes                                                                                                          |
| ----------------------------------------- | --- | -------------------------------------------------------------------------------------------------------------- |
| `TextEncoder`                             | ✅  | `encode`, `encodeInto`, `encoding`                                                                             |
| `TextDecoder`                             | 🟡  | `decode`, `encoding`. Malformed sequences use WHATWG replacement. No `fatal`, `ignoreBOM`, or `stream` options |
| `URL`                                     | ✅  | backed by [ada](https://github.com/ada-url/ada), the parser Node itself uses                                   |
| `URLSearchParams`                         | ✅  |                                                                                                                |
| `TextEncoderStream` / `TextDecoderStream` | ❌  | no stream globals to build on                                                                                  |
| `atob` / `btoa`                           | ❌  | gap                                                                                                            |
| `URLPattern`                              | ❌  |                                                                                                                |

`URL.prototype`, `URLSearchParams.prototype` and `Headers.prototype` carry a
few underscore-prefixed internal helpers (`_apply`, `_parse`, `_sorted`, …).
They are implementation detail, not API, and may disappear.

---

## Fetch types

The classes exist even when no `fetch` is configured, because they are how
request and response values cross the bridge.

| Class      |               | Missing Versus the Spec                                                                            |
| ---------- | ------------- | -------------------------------------------------------------------------------------------------- |
| `Headers`  | ✅            | — (case-insensitive, keeps duplicates, `getSetCookie` present)                                     |
| `Request`  | 🟡            | `formData`, `blob`, `signal`, `mode`, `credentials`, `cache`, `integrity`, `referrer`, `keepalive` |
| `Response` | 🟡            | `formData`, `blob`                                                                                 |
| `fetch`    | ❌ by default | host-supplied capability; `@iso4/fetch` ships a hardened implementation                            |

Host-supplied `Request`/`Response`/`Headers` arrive as real instances at any
position in a value — nested, in `Map`/`Set` entries, shared or cyclic.
Their backing properties are non-enumerable, matching guest-created instances.

`Request.body` and `Response.body` are `null` only when there is no body.
Streamed bodies exist on the wire in both directions. Buffered and streamed bodies alike are read through the runtime's own stream
object rather than a spec `ReadableStream` — see `DESIGN.md` §7.3 and
`docs/protocol.md` §5.5.

---

## Streams and events

| API                                                 |     |
| --------------------------------------------------- | --- |
| `ReadableStream` `WritableStream` `TransformStream` | ❌  |
| `CompressionStream` / `DecompressionStream`         | ❌  |
| `AbortController` / `AbortSignal`                   | ❌  |
| `Event` `EventTarget` `CustomEvent`                 | ❌  |
| `MessageChannel` `MessagePort` `BroadcastChannel`   | ❌  |
| `WebSocket` `EventSource`                           | ❌  |
| `DOMException`                                      | ❌  |

Aborts are delivered by the host at turn boundaries rather than through an
in-sandbox `AbortSignal` (`DESIGN.md` §14.7). An in-sandbox abort surface is
recorded as future scope.

---

## Modules

| Specifier                           |     | Notes                                                                                       |
| ----------------------------------- | --- | ------------------------------------------------------------------------------------------- |
| `node:async_hooks`                  | 🟡  | `AsyncLocalStorage` only (`run`, `getStore`). Available in prefix code and one-off run code |
| every other `node:*`                | ❌  | `ERR_MODULE_NOT_FOUND`. No stub modules                                                     |
| bare specifiers (`fs`, `lodash`, …) | ❌  | `ERR_MODULE_NOT_FOUND`                                                                      |
| host-declared imports               | ✅  | the host declares every specifier a run may import, as source or as a data-shaped module    |
| dynamic `import()`                  | ⛔  | terminates the run with `ERR_IMPORT`; `try`/`catch` cannot intercept it                     |

There is no resolver, no `node_modules`, and no `require`. Unlike Workers,
iso4 ships **no non-functional stubs**: an unavailable module fails at import
rather than at first call.

`ERR_MODULE_NOT_FOUND` names the missing specifier, plus the importing module
when that is not the run's own code: `Cannot find module 'missing:b' imported
from 'src:a'`. Every other linking failure, such as a missing named export, is
`ERR_IMPORT` with V8's message. A source import that does not compile is
`ERR_USER_CODE` named `SyntaxError`. Dynamic `import()` is `ERR_IMPORT` too, with the message
`dynamic import() is not supported: '<specifier>'`; it stops execution on the
spot, in run code, timers, `waitUntil` work and prefix code alike, and a
prefix that calls it fails its first run. Arguments V8 itself rejects
(`import(Symbol())`, `import('x', 5)`, a throwing `toString` or `with` getter)
give a catchable error instead, before anything loads.

---

## Host bridge values

Arguments to a bridge global or import must not contain an array with holes
(`[1, , 3]`, `delete a[i]`, `a.length = n` past the last element), at any
depth. The call rejects with a catchable `TypeError` before the host handler
runs; uncaught, that is `ERR_HOST_BRIDGE`. Exports may still carry holes.
`DESIGN.md` §12.1.

---

## Databases (`env.db`)

Internal for now: no option of `@iso4/sandbox` gives code a database, and without one there is no
`env.db`. Code prepared with a database finds it in the prefix's functions; while the prefix
evaluates, `query`, `batch` and `exec` are refused with `ERR_PREFIX_BRIDGE_CALL`.

| API                         |     | Notes                                                                                                        |
| --------------------------- | --- | ------------------------------------------------------------------------------------------------------------ |
| `env.db.query(sql, params)` | ✅  | One statement. Gives `{ columns, raw, rows, meta }`                                                          |
| `env.db.batch(statements)`  | ✅  | A list of `[sql, params]` as one save, all or nothing. Gives a list of results. A second argument is refused |
| `env.db.exec(sql)`          | ✅  | Several statements in one text, all or nothing. No parameters and no rows; gives `undefined`                 |
| `env.db.transaction()`      | 🔴  | Always rejects with `ERR_DB_TRANSACTION_UNSUPPORTED`                                                         |
| prepared statements         | ❌  | The runtime keeps compiled statements itself                                                                 |

Deviations from plain SQLite, the same in all three calls:

- Refused with `ERR_DB_BLOCKED`: `BEGIN`, `COMMIT`, `ROLLBACK` and savepoints, `ATTACH`,
  `VACUUM INTO`, temporary tables, `changes()` and `total_changes()`, names that begin with
  `_iso4_`, and every `PRAGMA` that is not on a short list (`DESIGN.md` §18.4).
- Foreign keys are checked. `VACUUM` runs only in `query`.
- A whole number beyond 2^53 - 1 cannot be read (`ERR_DB_INT_PRECISION`); `CAST(x AS TEXT)` can.
- SQL sees the frozen clock, and `last_insert_rowid()` gives the last row the same run inserted.

The error of a statement in a batch has its place in the list as `statement`, from 0.

---

## Language and engine

| API                                   |     | Notes                                                                                                                                                                                                                                                                                                                                                                                                   |
| ------------------------------------- | --- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| ECMAScript built-ins                  | ✅  | whatever the embedded V8 provides, including `Temporal`, `Iterator` helpers, `AsyncDisposableStack`                                                                                                                                                                                                                                                                                                     |
| `eval` / `new Function`               | 🟡  | allowed while prefix code evaluates, `EvalError` from run code. `DESIGN.md` §7.4                                                                                                                                                                                                                                                                                                                        |
| `Error.captureStackTrace`             | ✅  | V8 extension; `Error.stackTraceLimit` is 10                                                                                                                                                                                                                                                                                                                                                             |
| `ArrayBuffer`                         | 🟡  | a length, `maxByteLength` or `transfer()` length above the hard memory line, at most 32 GiB − 1 (also the cap with `memoryMb: 0`), is a catchable `RangeError`; a buffer that does not fit what is left of the line ends the run with `ERR_MEMORY_LIMIT`, also when the `RangeError` is caught. A resizable buffer sent by the host keeps its own `maxByteLength`, even above the cap. `DESIGN.md` §4.1 |
| `ArrayBuffer.prototype.resize`        | 🟡  | replaced by a native wrapper: growing past the hard memory line ends the whole run with `ERR_MEMORY_LIMIT`, which cannot be caught. `TypeError` text for a bad receiver differs: `[object Number]` where V8 prints `42`, `#<Object>` (the global object) where V8 prints `undefined` or `null`. If the wrapper cannot run, it throws `[iso4] ArrayBuffer resize is unavailable`                         |
| `SharedArrayBuffer`                   | ❌  | deleted from the global object                                                                                                                                                                                                                                                                                                                                                                          |
| `Atomics`                             | 🟡  | present and legal on plain `ArrayBuffer`s; `Atomics.wait` is disabled isolate-wide                                                                                                                                                                                                                                                                                                                      |
| `WebAssembly`                         | ❌  | deleted from the global object; wasm codegen is additionally denied isolate-wide. `DESIGN.md` §7.5                                                                                                                                                                                                                                                                                                      |
| `process` `Buffer` `require` `global` | ❌  | Node globals are not provided                                                                                                                                                                                                                                                                                                                                                                           |
| `navigator` `self` `caches` `crypto`  | ❌  |                                                                                                                                                                                                                                                                                                                                                                                                         |

**Code generation** is a prefix-stage capability on purpose: setup code
may compile fast paths from strings (the zod pattern), and the moment per-run
code starts, `eval` and `new Function` throw a catchable `EvalError` at the
call site. There is no override. This is the same line workerd draws.

**Memory** (objects plus buffers) is checked about every 10 ms while a step
runs, not only when it ends. Live memory over the hard line in the middle of
a step ends the run with `ERR_MEMORY_LIMIT` when a check lands, even if the
step drops it before it ends. Before, only the end of the step counted. So a
short overshoot passes or fails depending on timing. Dropped memory alone
does not fail a run: the check collects first. For a new buffer, what is
left of the line is the line minus the buffers held and the objects as of
the last full collection. `DESIGN.md` §4.1

---

## Known deviations

None at present.

---

## Gaps worth closing

None of these are implemented; they are listed in the order they are likely to
be missed, and none is blocked by anything architectural.

1. `queueMicrotask` — trivially expressible, and libraries reach for it.
2. `atob` / `btoa` — pure computation, no capability implications.
3. `structuredClone` — the V8 serializer is already linked in for the wire.
4. `crypto.getRandomValues` and `crypto.randomUUID` — needs a decision on
   whether a sandbox may have entropy at all, since randomness makes a prefix
   non-reproducible.
5. `AbortController` / `AbortSignal` — the mechanism exists at the host level;
   this is the in-sandbox surface for it.
6. `Event` / `EventTarget` — a prerequisite for most of the rest.
7. `Blob`, `FormData`, `File` and the `Request`/`Response` methods that
   consume them.
8. Web Streams. The largest of these by far, and the only one that would
   change the shape of the runtime rather than add to it.

---

## Verifying this document

The behavior above is pinned by tests, not by prose:

- Console surface, wrapped-versus-inert split, and prepare/run parity:
  `crates/core/src/v8/console.rs`, the `Console capture` test block.
- Frozen clock, including console timing inertness:
  `packages/iso4-sandbox/tests/clock.test.ts`.
- Timers: `DESIGN.md` §7.8 and the timer tests in `crates/core/src/v8/timers.rs`.
- `env.db`: `crates/server/tests/database.rs` and `crates/server/tests/batch.rs`.
- Prefix/run environment parity: `the_console_surface_is_identical_in_prefix_and_run_code`.

If you change what the sandbox exposes, update this file in the same commit.
