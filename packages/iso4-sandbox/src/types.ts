/* eslint-disable @typescript-eslint/no-empty-object-type */
/**
 * \@iso4/sandbox — public API types.
 *
 * Execution model: prepare a prefix once (stored by the runtime), then
 * invoke its exports many times with `prefix.call({ export, args })`.
 * Prefix runs are served by resident warm instances, which skip isolate
 * boot and prefix evaluation on reuse; a one-off `sandbox.run({ code })`
 * always gets a fresh isolate.
 * Multiple concurrent callers each get their own pool slot and run in
 * parallel. See DESIGN.md §1 and §13.
 */

// ─────────────────────────────────────────────────────────────────────────
// Resource limits
// ─────────────────────────────────────────────────────────────────────────

/**
 * The two memory lines a REUSED isolate is held to, when the managed default
 * is not what you want. One-off `run()` isolates are never reused and take a
 * plain `memoryMb` number, with no headroom band.
 *
 * Both lines measure one number: objects plus buffers together (the V8 heap
 * plus external `ArrayBuffer` memory, as in `memoryBytes`).
 *
 * - `hard` **fails**: a run holding more than it when one of its steps ends
 *   (after a collection) fails with `ERR_MEMORY_LIMIT`, the instance is
 *   reset, and its co-resident runs fail with `ERR_INSTANCE_RESET`. A run
 *   whose objects alone are far over it (1.5 times) fails at once, without
 *   a collection. Within one step a run can go past the line (objects and
 *   buffers are guarded separately mid-step, and an allocation in flight
 *   may finish); it is caught at the latest when the step ends. This is the
 *   ceiling the container reserves against its admission line.
 * - `soft` **retires**: a warm instance whose memory sits above it at two
 *   consecutive finishes takes no further runs and is dropped once the runs
 *   it is already serving complete. No run fails and nothing is terminated —
 *   it is how a prefix that accumulates memory across reuse gets replaced
 *   instead of eventually killing a run. Omit it for a hard line only.
 *
 * A plain `memoryMb: number` is the managed form of this: the number is the
 * soft line and the hard line sits a headroom band above it (`+sqrt(8 × n)`
 * MB, so 128 → 160). Write the object when you want the exact numbers.
 */
export interface MemoryLimit {
  /**
   * The retirement line, in megabytes. Omit for no soft line: only `hard`
   * applies. Must be an integer ≥ 1 and below `hard`.
   */
  soft?: number
  /**
   * The terminating cap, in megabytes. Must be an integer ≥ 1 — `0` is not
   * accepted here, because an uncapped isolate has no line to enforce and a
   * runaway allocation would take the whole runtime process down with a
   * fatal OOM. Write `memoryMb: 0` for uncapped.
   */
  hard: number
}

/**
 * Limits for a one-off `sandbox.run()`, which always gets a fresh isolate —
 * so unlike prefix runs (whose isolates are shared and reused, cap set at
 * `prepare({ memoryMb })` or the sandbox default) it may cap its own heap.
 */
export interface OneOffResourceLimits extends ResourceLimits {
  /**
   * Hard cap on this run's isolate memory, in megabytes — objects and
   * buffers together (V8 heap plus external `ArrayBuffer`s). A run that
   * holds more than this when one of its steps ends (after a collection)
   * fails with `ERR_MEMORY_LIMIT`; a run whose objects alone are far over
   * it (1.5 times) fails at once, without a collection, even if most of
   * them are garbage. Within one step a run can go past the cap (objects
   * and buffers are guarded separately mid-step, and an allocation in
   * flight may finish); it is caught at the latest when the step ends.
   *
   * A one-off always gets a fresh isolate, so — unlike a prefix's reused
   * instances — there is nothing to retire and no headroom band. A plain number only, for the
   * same reason: {@link MemoryLimit}'s soft line would be inert here.
   *
   * `0` = uncapped (admitted against the memory budget instead of the 90%
   * line — see `memoryBudgetMb`). Must be an integer ≥ 0.
   * @default the sandbox-level `memoryMb` (128)
   */
  memoryMb?: number
}

/**
 * Per-run resource caps. Every field is optional at the call site
 * (`limits?: ResourceLimits`): pass only the limits you want to
 * override. The client sends just those over the wire and the **runtime owns
 * the defaults** — it fills in any field you leave unset. The `@default` values
 * documented below mirror the runtime's defaults (defined in
 * `crates/types/src/lib.rs`, the source of truth); if they ever drift, the
 * runtime wins.
 *
 * A field set to `0` is not the same as leaving it unset: `0` explicitly
 * disables that limit, whereas unset yields the runtime default. `cpuTimeMs`
 * and `wallTimeMs` cannot be disabled and reject `0`.
 *
 * Every field must be an integer from `0` to `2³² − 1`, except `cpuTimeMs`
 * and `wallTimeMs`, which must be from `1` to `2³² − 1`. Anything else
 * (negative, fractional, `NaN`, `Infinity`, a non-number) rejects the call
 * with a `TypeError` before anything runs.
 */
export interface ResourceLimits {
  /**
   * Maximum CPU time in milliseconds — what the run's own thread actually
   * burns on a core. Time waiting on host bridge calls (globals, host
   * imports) is excluded, and so is time the thread spends descheduled while
   * co-resident runs use the cores: a run gets its full allowance however
   * busy the host is, and `wallTimeMs` bounds how long that may take.
   * Must be at least 1: the CPU limit cannot be disabled.
   * @default 5_000
   */
  cpuTimeMs?: number

  /**
   * Cap on the run's own logic time — execution + async waits (the result's
   * `wallTimeMs`). Engine time for co-resident runs doesn't count.
   * Must be at least 1: the wall limit cannot be disabled.
   * @default 30_000
   */
  wallTimeMs?: number

  /**
   * Maximum bytes the sandbox may send as arguments in a single bridge call
   * (sandbox → host direction). Protects the host from receiving unexpectedly
   * large payloads generated by untrusted sandbox code.
   *
   * A violation terminates the run immediately with
   * `ERR_BRIDGE_PAYLOAD_TOO_LARGE`; sandbox code cannot catch it.
   *
   * Bridge responses (host → sandbox) are not separately capped here. The
   * binding limit is the host framing ceiling of 64 MiB, below the runtime's own
   * inbound allowance of `memoryMb`: a handler returning more than that cannot
   * be encoded, and the sandbox receives `ERR_HOST_BRIDGE` for that call rather
   * than the value. Cap large handler return values yourself if you want a
   * cleaner failure.
   *
   * Zero disables the per-call cap.
   * @default 16 * 1024 * 1024
   */
  maxBridgeCallBytes?: number

  /**
   * Maximum bytes allowed for the serialised export payload — one V8
   * serialization blob holding all exports combined. Exceeding this limit
   * terminates the run with `ERR_EXPORT_TOO_LARGE`.
   * Zero disables the cap.
   * @default 16 * 1024 * 1024
   */
  maxExportBytes?: number

  /**
   * Maximum bytes captured from `console.log` / `console.debug` / `console.info`
   * combined. Lines that would push the total over the limit are silently dropped.
   * Zero disables the cap.
   * @default 1 * 1024 * 1024
   */
  maxStdoutBytes?: number

  /**
   * Maximum bytes captured from `console.warn` / `console.error` combined.
   * Lines that would push the total over the limit are silently dropped.
   * Zero disables the cap.
   * @default 1 * 1024 * 1024
   */
  maxStderrBytes?: number

  /**
   * Maximum number of bridge calls (globals + host imports combined) a
   * single run may make. Zero disables the per-run limit entirely.
   *
   * Protects against untrusted sandbox code making unbounded calls to host
   * handlers (e.g. `while(true) { await myTool() }`) which consumes near-zero
   * CPU budget but can exhaust host resources (network, DB, LLM quota).
   *
   * A violation terminates the run immediately with
   * `ERR_BRIDGE_CALL_LIMIT_EXCEEDED`; sandbox code cannot catch it (unlike
   * host handler errors, which reject the call's promise and are catchable).
   *
   * @default 10
   */
  maxBridgeCalls?: number

  /**
   * Wall budget in milliseconds for `waitUntil` background work after the
   * run's value has been delivered. One budget for the whole registered
   * set, started when the result ships. Grace work additionally gets a fresh
   * CPU allotment sized like `cpuTimeMs`. `0` disables the grace phase
   * entirely: registered work dies when the value settles.
   * @default 30_000
   */
  graceMs?: number
}

// ─────────────────────────────────────────────────────────────────────────
// Globals (generic bridge — any non-reserved name is permitted)
// ─────────────────────────────────────────────────────────────────────────

/**
 * Host-provided globals. Any string not reserved by the runtime is permitted
 * as a name. Each value becomes a property of the sandbox's `globalThis`.
 *
 * Reserved names (rejected with `ERR_RESERVED_NAME`): `console`,
 * `waitUntil`, `setTimeout`, `clearTimeout`, `Headers`, `Request`,
 * `Response`, `TextEncoder`, `TextDecoder`, `URL`, `URLSearchParams`, plus
 * `NaN`, `undefined`, `Infinity` and `__proto__`. The first are owned by the
 * runtime; shadowing `Response` would silently break serialization. `NaN`,
 * `undefined` and `Infinity` are non-writable on the global object, so a host
 * global could never take effect; assigning `__proto__` replaces a prototype
 * instead of creating a property.
 *
 * A name that is not a JavaScript identifier (`my-tool`, `user.lookup`), or
 * is in `RESERVED_WORDS` other than `eval` and `arguments`, is
 * reachable only as `globalThis[name]`, not by bare name. A name that is
 * not a well-formed string (`'y\uD800'`) throws a `TypeError` before
 * anything is sent. Names starting with `__iso4_` are iso4's internal
 * namespace (the dispatcher, shim handlers): a host global there may be
 * silently overwritten or dropped, and `isValidGlobalName` does not flag it.
 *
 * `SANDBOX_GLOBALS` holds every name a fresh sandbox defines, V8 built-ins
 * included. Both sets and `isValidGlobalName`, which checks a name before
 * `prepare()`, come from `@iso4/sandbox/utils`.
 *
 * Common usage:
 * ```ts
 * globals: {
 * fetch: myFetchHandler,   // \@iso4/fetch provides createSafeFetch()
 * myTool: async (arg) => doSomething(arg),
 * }
 * ```
 *
 * `fetch` is not special — it goes through the same bridge path as any
 * other entry.
 *
 * Three value shapes are supported — see `HostGlobalValue`.
 */
export type HostGlobals = Record<string, HostGlobalValue>

/**
 * The value types accepted for a named global.
 *
 * - `HostExportFunction` — bridge call: every sandbox invocation dispatches
 *   to the host handler. Shorthand for `BridgeGlobal` with the defaults.
 * - `string` — a JS expression the runtime evaluates once and installs as
 *   `globalThis.<name>`. Use for pure sandbox utilities that need no host
 *   involvement. The expression is evaluated by Rust as its own script, so it
 *   never shifts the line numbers of user code. Shorthand for `StringGlobal`
 *   with the defaults.
 * - `BridgeGlobal` / `StringGlobal` — the same two as object forms, for when
 *   an option (`enumerable`) is needed.
 * - `DataGlobal` — a plain constant carried as data and installed natively;
 *   no code text, no host involvement.
 * - `BridgeWithShim` — bridge call + in-sandbox result wrapper. The handler
 *   can be rebound per `prefix.call()`; the shim is part of the prefix state.
 *
 * Every **object** form accepts `enumerable?: boolean` (default `true`).
 * The bare-function and bare-string shorthands are always enumerable.
 */

export type HostGlobalValue
  = HostExportFunction | string | BridgeWithShim<any> | DataGlobal | BridgeGlobal<any> | StringGlobal

/**
 * Shared option of every object-form global.
 *
 * `enumerable: false` keeps the name out of `for...in`, `Object.keys`, and
 * spreads of `globalThis`, so enumeration-driven sandbox code (serializers,
 * "copy the environment" patterns) never sweeps it up. This is hygiene, not
 * secrecy: the property still appears in `Object.getOwnPropertyNames` (a
 * language-level fact, identical in every engine), and code that knows the
 * name can still call it. A capability that must be undiscoverable belongs in
 * `imports`, which nothing can enumerate.
 */
export interface GlobalOptions {
  /**
   * Whether the installed global shows up in enumeration. Defaults to `true`,
   * matching how browsers keep `fetch` enumerable on `window`.
   */
  enumerable?: boolean
}

/**
 * Object form of the bare-function bridge global, for when options are
 * needed. `handler` is exactly the function the shorthand would be.
 *
 * ```ts
 * globals: { myTool: { kind: 'bridge', handler: async (q) => search(q), enumerable: false } }
 * ```
 */
export interface BridgeGlobal<
  H extends HostExportFunction = HostExportFunction,
> extends GlobalOptions {
  kind: 'bridge'
  /**
   * Bridge handler — every sandbox invocation dispatches to it. Can be
   * rebound per `prefix.call()` like a shorthand bridge global.
   */
  handler: H
}

/**
 * Object form of the bare-string expression global, for when options are
 * needed. `expr` is exactly the expression the shorthand would be.
 */
export interface StringGlobal extends GlobalOptions {
  kind: 'string'
  /**
   * JS expression the runtime evaluates once and installs under the name.
   */
  expr: string
}

/**
 * A plain **constant** global — a data value installed directly on the sandbox
 * global object, with no host involvement and no code text anywhere.
 *
 * The value crosses the wire as a V8 serialization blob and Rust materialises
 * it natively with `blob::deserialize_value` (the same path host-module data
 * leaves take):
 *
 * ```ts
 * globals: { config: { kind: 'data', value: userConfig } }
 * ```
 *
 * `value` accepts the same set as host-module data leaves (`HostExportData`):
 * primitives, `bigint`, `string`, `Uint8Array`, and plain objects/arrays.
 * Like string globals, a data global is a constant — it cannot be rebound per
 * `prefix.call()`.
 */
export interface DataGlobal extends GlobalOptions {
  kind: 'data'
  /**
   * Any `HostExportData`, or a `Request`/`Response`/`Headers` — including nested
   * inside a plain object or array, which the runtime rebuilds as real instances
   * (`docs/protocol.md` §4.4).
   */
  value: HostExportData | Request | Response | Headers
}

/**
 * A global that pairs a bridge handler with an in-sandbox shim that wraps
 * its return value. Typical use: adding `.json()` / `.text()` convenience
 * methods to a fetch response without extra bridge round-trips.
 *
 * The runtime installs this natively:
 *  1. `handler` is registered as a bridge stub under the private dispatch
 *     name `__iso4_<name>_h`.
 *  2. Rust evaluates the shim expression and builds the wrapper
 *     `async (...args) => await shim(await globalThis["__iso4_<name>_h"](...args))`,
 *     then sets it on the global object under `<name>` via the V8 API — the
 *     public name is a plain string passed to `object.set`, never code.
 *
 * The shim is a JS function expression `(result) => transformedResult` (sync
 * or async). Sandbox built-ins (TextDecoder, JSON, …) are available in scope.
 * The private stub `__iso4_<name>_h` stays on globalThis so the handler can
 * be rebound per `prefix.call()` while the shim itself stays fixed.
 */
/**
 * `H` is the specific handler function type. Carried through the type system
 * so `RebindGlobals` can enforce that any per-run replacement has the same
 * return type, keeping it compatible with the shim that is already compiled
 * into the prefix state.
 */
export interface BridgeWithShim<
  H extends (...args: unknown[]) => unknown = (...args: unknown[]) => unknown,
> extends GlobalOptions {
  kind: 'bridge-with-shim'
  /**
   * Bridge handler — registered as `__iso4_<name>_h` for rebinding.
   */
  handler: H
  /**
   * JS function expression that transforms the bridge return value.
   * Runs in the sandbox. May be async.
   *
   * @example
   * ```ts
   * shim: `(result) => ({
   *   ...result,
   *   ok:   result.status >= 200 && result.status < 300,
   *   json: () => JSON.parse(new TextDecoder().decode(result.body)),
   *   text: () => new TextDecoder().decode(result.body),
   * })`
   * ```
   */
  shim: string
}

/**
 * What can be supplied as a per-run override for a global declared at
 * precompile time:
 *
 * - `BridgeWithShim<H>` global — only the handler `H` itself. The shim is
 *   fixed with the prefix; rebinding must preserve the return type so the
 *   shim keeps working.
 * - `HostExportFunction` global — any compatible `HostExportFunction`.
 * - `string` global — cannot be rebound (fixed at prepare() time).
 */
export type RebindValue<V extends HostGlobalValue>
  = V extends BridgeWithShim<infer H> ? H
    : V extends BridgeGlobal<infer H> ? H
    : V extends HostExportFunction ? V
    : never

/**
 * The per-run globals override map for a `Prefix<G>`.
 *
 * String-valued and `DataGlobal` (constant) globals are filtered out entirely
 * (key remapping to `never`) rather than mapped to `?: never` — they cannot be
 * rebound because their value is fixed at prepare() time, and they should
 * not appear as valid keys at all.
 *
 * Each remaining key is optional and typed as `RebindValue<G[K]>`, which
 * enforces the correct constraint per global kind.
 */
export type RebindGlobals<G extends HostGlobals> = {
  [K in keyof G as G[K] extends string | DataGlobal | StringGlobal ? never : K]?: RebindValue<G[K]>
}

// ─────────────────────────────────────────────────────────────────────────
// Imports
// ─────────────────────────────────────────────────────────────────────────
//
// `imports` is a flat map keyed by specifier. The value type discriminates:
//
//   string → source module: host provides ESM source. V8 compiles it inside
//     the isolate; transitive `import`s resolve back through the same map.
//     Zero per-call bridge cost.
//
//   object → host module: host provides a JS object describing the module
//     shape. The runtime walks the object recursively and generates ESM
//     source that exposes the structure: function leaves become async
//     stubs that issue bridge calls to a host-side handler, data leaves
//     become JS literals. Nested objects mixing data and functions are
//     supported natively.

/**
 * Top-level `imports` shape. Keys are import specifiers; values are either
 * a source string or a host-module description object. A specifier that is
 * not a well-formed string (`'x\uD800'`) throws a `TypeError` before
 * anything is sent.
 *
 * `M` is the literal shape of the map. `precompile()` infers it from the
 * object literal so the declared specifiers and their value shapes flow
 * into `Prefix<G, M>` and feed `RebindImports<M>`.
 */
export type Imports<M extends Record<string, ImportValue> = Record<string, ImportValue>> = M

/**
 * A single import value. String = source module. Object = host module
 * description (nested up to 64 levels, see {@link HostModuleObject}).
 */
export type ImportValue = string | HostModuleObject

/**
 * A host-module description object. Each property is either:
 *
 *   - A function — the runtime builds an async bridge trampoline for it.
 *   - A data value (anything in {@link HostExportData}) — materialised in the
 *     isolate from its V8 serialization blob.
 *   - A nested object that itself contains a mix of functions and data —
 *     walked recursively.
 *
 * Class instances with prototype methods and stateful handles (streams,
 * sockets) are rejected at registration with a clear error naming the exact
 * path: V8's format would carry them, but only as their own enumerable
 * properties, so the methods you meant to send would vanish silently. Copy
 * what you mean to send into a plain object.
 *
 * Shapes may nest at most 64 levels (a node's path length from its top-level
 * export). A deeper shape is rejected at registration, naming the path. Plain
 * objects always describe shape, so this cap also applies to deep plain-object
 * data; data in any other container is bounded only by V8's deserializer.
 */
export interface HostModuleObject {
  [name: string]: HostModuleValue
}

/**
 * Any node the recursive walker may encounter inside a `HostModuleObject`.
 */
export type HostModuleValue =
  | HostExportFunction
  | HostExportData
  | HostModuleObject

/**
 * The set of data values that can cross the sandbox boundary.
 *
 * This mirrors what V8's serialization format can represent, so every value
 * here arrives on the other side as a **real instance** — a `Date` is a `Date`,
 * a `Map` is a `Map`, a `Float64Array` keeps its element type. Cyclic and
 * shared references are preserved, including object identity.
 *
 * What is *not* here cannot cross and is rejected loudly: functions (except as
 * declared function leaves), `Promise`, `Symbol`, `WeakMap`, `WeakSet`, and
 * `Proxy`. Class instances are also excluded — V8 would carry one, but only as
 * its own enumerable properties, silently dropping its prototype and methods.
 *
 * Two notes for hosts:
 *
 * - Node `Buffer` is a `Uint8Array` subclass, so it crosses fine, but it
 *   arrives as a plain `Uint8Array` (data preserved, subclass identity not).
 * - A `subarray` window carries only the bytes in its window.
 *
 * @see `docs/protocol.md` §4.2 for the full table, both directions.
 */
export type HostExportData =
  | null
  | undefined
  | boolean
  | number
  | bigint
  | string
  | Date
  | RegExp
  | Error
  | Map<HostExportData, HostExportData>
  | Set<HostExportData>
  | ArrayBuffer
  | DataView
  | Int8Array
  | Uint8Array
  | Uint8ClampedArray
  | Int16Array
  | Uint16Array
  | Int32Array
  | Uint32Array
  | Float32Array
  | Float64Array
  | BigInt64Array
  | BigUint64Array
  | HostExportData[]
  | { [key: string]: HostExportData }

/**
 * A host-side function exposed as a global or import-tree leaf.
 *
 * Args and return are `unknown` — the bridge serialises/deserialises values
 * with V8 ValueSerializer; we don't try to model that at the type level.
 * The one invariant that matters (functions cannot cross the boundary as
 * argument values) is enforced at runtime by the V8 layer, not here. Arrays
 * with holes are refused as arguments too, host-side, and the sandbox call
 * rejects with a catchable `TypeError` before the handler runs.
 *
 * Use specific function types for your handlers and let TypeScript infer
 * them through `HostGlobals`, `RebindGlobals<G>`, and `RebindImports<M>`.
 */
// TODO: hand bridge handlers the run's AbortSignal (a context argument) so a
// host handler can cancel its own IO when the run is aborted — today an
// aborted run's in-flight handler finishes unaware and its response is
// dropped.
export type HostExportFunction = (...args: unknown[]) => unknown

/**
 * The rebindable subset of an `Imports<M>` declared at precompile time.
 *
 * Mirrors `RebindGlobals<G>` over the recursive host-module shape:
 *
 * - **Source imports** (string values) are fixed at prepare() time and
 *   cannot be rebound — their keys are excluded from the result.
 * - **Host imports** (object values) are walked recursively. Only function
 *   leaves survive; data leaves are excluded because their values are
 *   emitted as JS literals into the generated module.
 *
 * Passing a specifier or export name that was not declared at precompile
 * is a TypeScript error at compile time and `ERR_UNDECLARED_BINDING` at
 * runtime.
 *
 * When `M` is left at its wide default (no `imports` declared, or no
 * literal shape inferred), the rebind keyspace collapses to
 * `Record<string, never>` — the walker only kicks in for literal shapes,
 * which have finite depth.
 */
export type RebindImports<M extends Record<string, ImportValue>>
  = Record<string, ImportValue> extends M
    ? Record<string, never>
    : {
        [K in keyof M as M[K] extends string ? never : K]?:
        M[K] extends HostModuleObject ? RebindHostModule<M[K]> : never
      }

/**
 * Recursive walker over a `HostModuleObject`. Function leaves keep
 * their declared signature; nested objects recurse; data leaves drop out
 * entirely. Only used against literal shapes inferred by `precompile`, so
 * the recursion is always finite.
 */
export type RebindHostModule<T> = T extends HostExportFunction
  ? T
  : T extends HostModuleObject
    ? {
        [K in keyof T as T[K] extends HostExportFunction
          ? K
          : T[K] extends HostModuleObject
            ? K
            : never]?: T[K] extends HostExportFunction
          ? T[K]
          : T[K] extends HostModuleObject
            ? RebindHostModule<T[K]>
            : never
      }
    : never

// ─────────────────────────────────────────────────────────────────────────
// Sandbox (runtime)
// ─────────────────────────────────────────────────────────────────────────

export interface SandboxOptions {
  /**
   * Pin how many runs execute at once, overriding the number the runtime
   * derives for itself. Callers past it queue FIFO, honouring their
   * `AbortSignal` while they wait (`AbortSignal.timeout()` composes as a
   * queue-wait bound — there is no separate timeout option).
   *
   * **Leave this unset unless you have measured this workload on this
   * hardware.** By default the runtime sizes concurrency from the shape of
   * the runs it is serving and follows that shape as it changes; a fixed
   * number cannot. Set it when you need a hard ceiling — to leave cores to
   * the host app, or because you know the workload better than a
   * measurement of it would.
   *
   * It counts for this sandbox object alone. When several share one runtime
   * process, a number set by hand is used as it is, also when all of them
   * together exceed what the runtime would run at once; the sandboxes without
   * one share what is left, at least one run each.
   *
   * An admission number, not a socket count and not an isolate count: the
   * runs spread over a variable number of shared isolates, and co-resident
   * runs share that isolate's `memoryMb` heap cap between them.
   *
   * Must be an integer ≥ 1 — anything else throws at `createSandbox()`
   * (`0` would queue every run forever).
   */
  maxConcurrentRuns?: number

  /**
   * How many callers may wait for a run slot before new ones are shed with
   * `ERR_QUEUE_FULL`. Every queued caller holds its serialized arguments,
   * so an unbounded queue turns sustained overload into a host
   * out-of-memory crash.
   *
   * A fixed bound, deliberately not a multiple of the concurrency: that
   * number now moves with the workload, and a shed threshold moving with it
   * would tighten exactly when load rises.
   *
   * It counts for this sandbox object alone.
   *
   * `0` is valid: no queue at all. Must be an integer ≥ 0. Bounds queue
   * depth* only — a queued caller's wait *time* is bounded by its own
   * `AbortSignal`.
   * @default 10_000
   */
  maxQueuedRuns?: number

  /**
   * Default cap on memory each isolate can use, in megabytes: objects and
   * buffers together (the V8 heap plus all external `ArrayBuffer`
   * allocations), checked when each step of a run ends. Also determines
   * the BridgeResponse frame read cap (the sandbox cannot receive a
   * response larger than its own memory budget).
   *
   * This is the DEFAULT: `prepare({ memoryMb })` overrides it per prefix,
   * and `run({ limits: { memoryMb } })` per one-off run (fresh isolate).
   * What stays impossible is a per-run value on a warm instance — the cap
   * is baked into the isolate at creation and instances are shared across
   * runs of their prefix, which is why `prefix.call()` limits reject it.
   * Memory accumulates across calls on a warm instance — hitting the cap
   * taints the instance and the next call cold-starts.
   *
   * A plain number is the MANAGED form for a prefix's reused instances: it
   * is the retirement line, and the terminating cap sits a headroom band
   * above it (`+sqrt(8 × n)` MB, so `128` terminates at 160). An instance
   * over the number at two consecutive finishes is retired without failing
   * anything; a run that ends a step over the terminating cap fails. Within
   * one step a run can go past either line; it is caught at the latest when
   * the step ends. Pass a
   * {@link MemoryLimit} to set the two lines yourself, or `{ hard }` alone
   * for a single terminating cap and no retirement.
   *
   * One-off `run()` isolates take the same number as a plain hard cap — no
   * band, no retirement, since a fresh isolate is never reused. So `128`
   * means "retire a prefix instance at 128, kill it at 160" and "kill a
   * one-off at 128".
   *
   * Zero means no cap (such runs are admitted against the memory budget
   * instead of the 90% admission line). Must be an integer ≥ 0.
   * @default 128
   */
  memoryMb?: number | MemoryLimit

  /**
   * The runtime's memory budget (the shedding mark), in megabytes. The
   * runtime watches its own process's resident memory (RSS) against it;
   * Node is not measured. At/above the mark it evicts idle warm
   * instances by `memoryBytes × idleTime^1.2` score (highest first) AND stops
   * pooling new instances — prefix runs without a warm instance execute
   * on cold one-off isolates — until the child's RSS falls back to 80 %
   * of the mark (hysteresis, so eviction doesn't flap). Reusing an idle warm
   * instance is never refused for memory; it adds no memory. A run that
   * would join a warm instance already serving runs fails with
   * `ERR_CAPACITY_MEMORY` at/above the mark. Correctness never depends on warmth; the only observable cost of eviction is
   * cold-start latency. There is no instance-count cap — concurrency is
   * bounded by `maxConcurrentRuns`, memory by this mark.
   *
   * Above the budget sits one more, non-configurable line: the runtime
   * never CREATES an isolate when its own RSS plus the run's `memoryMb`
   * would cross 90 % of the container limit minus the `hostReserveMb`
   * reserve (128 MB by default) — such a run fails with
   * `ERR_CAPACITY_MEMORY` instead. As long as the host stays within
   * `hostReserveMb`, the newest admission is never what tips the container
   * into an OOM kill. Runs with `memoryMb: 0` (uncapped) are refused
   * already from the budget mark — their worst case has no arithmetic.
   *
   * A second such line counts everything in the container, the host too: the
   * run's `memoryMb` must also fit under 90 % of the container limit.
   *
   * The budget counts for all sandboxes of the app together, since they share
   * one process. Left out, it is the value that process runs with; another value
   * than that throws a `TypeError` that names both.
   *
   * Must be > 0. To never evict for this mark, pass a large number: a budget
   * above the container limit works. Idle instances are still dropped while the
   * whole container is over 90 % of its limit. Independent of
   * `memoryMb`: the child's RSS is measured, not derived from per-isolate caps.
   *
   * Default for the first sandbox: 80 % of what remains of the container
   * limit after the `hostReserveMb` reserve (128 MB) — container/cgroup-aware via
   * `process.constrainedMemory()`, falling back to `os.totalmem()`.
   * Services with a large host-side footprint should raise `hostReserveMb`.
   * On a host too small for that subtraction the default floors at 64 MB
   * (with a warning on stderr) rather than reaching 0 and disabling the
   * mark: memory-starved hosts get aggressive eviction, never no protection.
   * Explicit values are clamped to `Number.MAX_SAFE_INTEGER` bytes (above
   * that the byte math stops being exact); `0`, a negative or a non-finite
   * value throws.
   */
  memoryBudgetMb?: number

  /**
   * Megabytes of the container limit reserved for the Node processes of the
   * app before either capacity line is drawn — the default budget is 80 % of what
   * remains after it, and the runtime's admission line 90 %.
   *
   * Set it to what all Node processes of the app, the main process and its
   * cluster workers, use together at their peak: both lines measure only the
   * runtime's own process. The line that counts everything in the container
   * (see `memoryBudgetMb`) counts Node as it is, whatever this says.
   * Raise it when the host caches heavily (a request-driven cache, parsed
   * specs, a large in-memory index); lower it for a thin host that does
   * little but drive the sandbox. `0` gives the sandbox the whole limit.
   *
   * Counts for all sandboxes of the app together, since they share one
   * process. Left out, it is the value that process runs with; another value
   * than that throws a `TypeError` that names both.
   *
   * Must be an integer ≥ 0.
   * @default 128
   */
  hostReserveMb?: number

  /**
   * Override the path to the Rust V8 binary, `iso4-v8`.
   * Default: auto-detect from \@iso4/v8-* platform packages. The program that
   * starts and watches it, `iso4-supervisor`, always comes from there.
   *
   * All sandboxes of the app use one binary: another one than the running
   * process has throws a `TypeError` that names both.
   */
  binaryPath?: string
}

/**
 * A point-in-time capacity/usage snapshot from `sandbox.stats()`.
 *
 * `activeRuns`, `queueDepth`, `slotLimit` and `openConnections` are those of
 * the sandbox object you ask. Everything else, all about memory and warm
 * instances, is that of the whole runtime process, which several sandbox
 * objects can share.
 *
 * The process's numbers are mutually consistent (taken under one
 * registry lock); those of the sandbox are separate reads. All of it is stale the moment it returns —
 * diagnostics, not synchronization.
 */
export interface SandboxStats {
  /**
   * This sandbox's runs executing right now: one-off `run()`s plus prefix
   * runs on warm instances, those with `waitUntil` work left included. Several
   * prefix runs may share one instance, so this can exceed the busy-instance
   * count.
   */
  activeRuns: number
  /**
   * This sandbox's callers queued for a free run slot (`slotLimit` runs are
   * already executing).
   */
  queueDepth: number
  /**
   * Runs this sandbox admits concurrently right now. Follows the runtime's
   * own figure as the workload changes, or this sandbox's part of it when
   * several share the process, unless `maxConcurrentRuns` pinned it.
   */
  slotLimit: number
  /**
   * This sandbox's connections to the runtime as its pool tracks them (the
   * dedicated `stats()` control connection not included). Runs are
   * multiplexed onto shared connections — several concurrent runs per
   * connection, another opened only when all are at the internal
   * per-connection cap — and connections are kept for the process lifetime,
   * so this rises to roughly the concurrency high-water mark divided by the
   * cap and stays there. Capacity is `maxConcurrentRuns`, an admission
   * number decoupled from sockets. It is a ledger, not a per-read socket
   * probe: a connection that died stays counted until the next run
   * observes and replaces it.
   */
  openConnections: number
  /**
   * Resident warm instances of the process — busy plus idle. Bounded by memory (the RSS
   * mark), not by a count.
   */
  warmInstances: number
  /**
   * Idle warm instances of the process, ready to serve their prefix without a cold start.
   */
  idleInstances: number
  /**
   * Summed memory of the process's idle instances in bytes (objects plus buffers, as
   * {@link RunSuccess.memoryBytes}), each measured after its last call —
   * or, where the runtime's idle settle is switched on, after the
   * collection a parked instance runs, which is the smaller and truer
   * number (a busy instance's current memory is unknown mid-call).
   */
  idleMemoryBytes: number
  /**
   * The memory mark the runtime sheds against, in bytes —
   * the `memoryBudgetMb` that counts for all sandboxes of the app.
   * Utilization is `rssBytes / budgetBytes`.
   */
  budgetBytes: number
  /**
   * The runtime process's own resident set size in bytes at snapshot time
   * — the signal both capacity lines act on. 0 when the platform offers
   * no reader.
   */
  rssBytes: number
  /**
   * The isolate admission line in bytes: 90 % of the container limit minus
   * the host reserve. A run needing a new isolate whose `memoryMb` would
   * not fit under it fails with `ERR_CAPACITY_MEMORY`. 0 = no container limit
   * readable, line disabled.
   */
  hardLineBytes: number
  /**
   * True while the runtime is shedding: the child's RSS reached the warm
   * budget and has not yet fallen back to 80 % of it. While shedding, idle
   * instances are evicted by score and new warm admissions stop (prefix runs
   * without an idle instance degrade to cold one-off isolates).
   */
  underPressure: boolean
  /**
   * Per-prefix instance counts of the process, keyed by prefix id —
   * saturation of a single hot prefix is diagnosable here. Prefixes of other
   * sandboxes on the process are in it, summed under one id.
   */
  prefixes: Record<string, { idle: number, busy: number }>
}

export interface Sandbox {
  /**
   * Execute a piece of JavaScript in a fresh V8 isolate.
   * For repeated use with a shared context, prefer prepare() + prefix.call().
   *
   * With `call`, the freshly evaluated module's export at `call.export` is
   * invoked and the result carries its return `value` instead of `exports`:
   *
   * ```ts
   * await sandbox.run({
   *   code: `export default { async fetch(request) { return new Response('hi') } }`,
   *   call: { export: 'default.fetch', args: [request] },
   * })
   * ```
   *
   * Invalid options reject, like `prepare()`: a global name the runtime owns
   * rejects with an `Error` whose `code` is `ERR_RESERVED_NAME`; a malformed
   * option (a bad limit or `memoryMb`, a global name that is not a
   * well-formed string, an invalid host-module shape) rejects with a plain
   * `Error`/`TypeError`.
   * Nothing ran. Everything that happens once the run starts resolves as
   * `{ ok: false, error }` — see {@link RunErrorCode}.
   */
  run: {
    (options: RunCallOptions): Promise<CallResult>
    (options: RunOptions): Promise<RunResult>
  }

  /**
   * Load a module once and read its serializable exports — the
   * deploy/registration path (IaC-style declaration exports read when a
   * function is created, never per request). Builds no prefix and retains
   * nothing. Function exports are skipped and reported, so a module that
   * also exports handlers reads cleanly. Rejects on a syntax or runtime
   * error (`ERR_USER_CODE`), a missing import, or any other run failure.
   */
  readExports: (options: ReadExportsOptions) => Promise<ReadExportsResult>

  /**
   * Prepare a prefix of code for repeated runs.
   *
   * `prepare()` stores the source and declared shape; it does not evaluate
   * the prefix. It rejects only for options it can check without running
   * anything: a missing or bad `id`, a reserved or malformed global name,
   * an invalid import shape, a bad limit or `memoryMb`, or an `id` still
   * held with other code or other memory limits (`ERR_PREFIX_ID_TAKEN`). A
   * prefix that does not compile, throws at top level, imports something
   * unknown, calls the bridge, never settles, or exceeds the warm-up budget
   * fails on its first `call()` as an
   * `{ ok: false }` result with the matching {@link RunErrorCode}
   * (`ERR_USER_CODE`, `ERR_MODULE_NOT_FOUND`, `ERR_IMPORT`,
   * `ERR_PREFIX_BRIDGE_CALL`, `ERR_PREFIX_DID_NOT_SETTLE`,
   * `ERR_WARMUP_LIMIT`). Validating a prefix is the caller's job: parse the
   * source yourself (an `oxc`/`acorn` pass catches syntax errors), or do one
   * trial run after `prepare()` — its instance stays warm, so nothing is
   * wasted:
   *
   * ```ts
   * const prefix = await sandbox.prepare({ id: 'ready-check', code: 'export const ready = () => true' })
   * const check = await prefix.call({ export: 'ready' }) // a side-effect-free export
   * if (!check.ok && check.error.stage === 'prefix') throw new Error(`broken prefix: ${check.error.message}`)
   * ```
   *
   * The type parameter `G` is inferred from the `globals` you pass and flows
   * into the returned `Prefix<G>`. This lets TypeScript enforce at the call
   * site that `prefix.call()` can only rebind names declared here:
   *
   * ```ts
   * const prefix = await sandbox.prepare({
   *   id: 'agent',
   *   code,
   *   globals: { fetch: myHandler, myTool: otherHandler },
   * })
   * // prefix: Prefix<{ fetch: ..., myTool: ... }>
   *
   * prefix.call({ export: 'default', globals: { fetch: newHandler } })          // ✅
   * prefix.call({ export: 'default', globals: { undeclared: someHandler } })    // ❌ TS error
   * ```
   *
   * Globals declared here serve as **default** implementations for all runs.
   * `prefix.call()` may override any subset; omitted names reuse the default.
   */

  /**
   * eslint-disable \@typescript-eslint/no-empty-object-type
   */
  prepare: <
    G extends HostGlobals = {},
    M extends Imports = {},
  >(
    options: PrecompileOptions<G, M>,
  ) => Promise<Prefix<G, M>>

  /**
   * @deprecated Renamed to {@link Sandbox.prepare}. `precompile` stays as an
   * alias (identical behavior) and is slated for removal in a future major.
   */
  precompile: <
    G extends HostGlobals = {},
    M extends Imports = {},
  >(
    options: PrecompileOptions<G, M>,
  ) => Promise<Prefix<G, M>>

  /**
   * A point-in-time capacity/usage snapshot: active runs, queue
   * depth, warm-instance counts and their measured memory. Served over a
   * dedicated control connection, so it answers even while every run slot
   * is busy. See {@link SandboxStats}.
   */
  stats: () => Promise<SandboxStats>

  /**
   * Leave the sandbox process. This sandbox's runs that are going or waiting
   * reject, and its prefixes are invalidated; other sandboxes of the app go on.
   * The last one to leave ends the process and resolves once it is gone.
   */
  dispose: () => Promise<void>

  /**
   * Enables `await using sandbox = await createSandbox()` syntax.
   */
  [Symbol.asyncDispose]: () => Promise<void>

  /**
   * `true` until `dispose()`. A sandbox process that dies does not end the
   * sandbox: a new one takes its place, see `ERR_CHILD_CRASHED`.
   */
  readonly alive: boolean
}

export type CreateSandbox = (options?: SandboxOptions) => Promise<Sandbox>

// ─────────────────────────────────────────────────────────────────────────
// Precompiled prefix
// ─────────────────────────────────────────────────────────────────────────

/**
 * Options for `sandbox.precompile()`.
 *
 * `G` is the shape of globals this prefix declares. TypeScript infers it
 * from the `globals` field, so the returned `Prefix<G>` is typed to allow
 * only those names to be rebound in subsequent `prefix.call()` calls.
 */
export interface PrecompileOptions<
  G extends HostGlobals,
  M extends Imports,
> {
  /**
   * The prefix's id, chosen by the host: any non-empty, well-formed string
   * of at most 200 UTF-8 bytes (a `TypeError` otherwise). Preparing an id
   * this sandbox still holds with the same code and memory limits returns
   * another handle to the same prefix; the sandbox gives it up when the last
   * handle is disposed. Other code or other memory limits under a held id
   * throw `ERR_PREFIX_ID_TAKEN`.
   *
   * Other sandboxes of the app may use the id too: with the same code, globals,
   * imports and memory limits they share its warm instances, else each has its own.
   */
  id: string

  /**
   * ESM prefix source, evaluated at the start of every run. Top-level await works.
   *
   * @example
   *   import { search } from 'tools:search';
   *   globalThis.search = search;
   */
  code: string

  /**
   * Cap on isolate memory for THIS prefix, in megabytes — objects and
   * buffers together (V8 heap plus external `ArrayBuffer`s; the soft line
   * retires, the hard line fails), baked into every instance serving it (e.g.
   * 256 MB edge functions beside 32 MB codemode functions in one sandbox).
   * Per-prefix and per-one-off are the only granularities: a per-run value
   * on a warm instance stays impossible — the cap is fixed at isolate
   * creation and instances are shared across runs.
   *
   * A plain number is the managed form (retirement line + headroom band);
   * pass a {@link MemoryLimit} for exact lines. This is the granularity the
   * soft line is really for: prefix instances are the ones that get reused
   * long enough to accumulate. `0` = uncapped (admitted against the memory
   * budget instead of the 90% line). Must be an integer ≥ 0.
   * @default the sandbox-level `memoryMb` (128)
   */
  memoryMb?: number | MemoryLimit

  /**
   * Declares the globals that sandbox code will be able to call.
   *
   * This defines the **bridge surface shape** — the full set of names the
   * sandbox may invoke as globals. Names declared here:
   *
   * - Become bridge stubs in the V8 context on every `prefix.call()`.
   * - Can be rebound per call via `prefix.call({ globals })`.
   * - Cannot be supplemented at run time — a name not declared here will
   *   cause `ERR_UNDECLARED_BINDING` if passed to `prefix.call()`.
   *
   * The handlers provided here are the **default** implementations reused by
   * any `prefix.call()` that does not override them.
   */
  globals?: G

  /**
   * Declares the imports the sandbox code may resolve.
   *
   * The inferred shape feeds `Prefix<G, M>` so `prefix.call()` knows which
   * specifiers exist and which exports may be rebound.
   */
  imports?: M

  /**
   * Default limits for every `call()` on this prefix. A call's
   * own `limits` overrides them field by field, so a run can change one
   * knob without restating the rest; a field set in neither place takes the
   * runtime default. Checked here like per-run limits (a `TypeError` for a
   * bad value). The heap cap is not part of this: set it with `memoryMb`.
   *
   * Prefix evaluation itself runs under the fixed warm-up budget
   * (1 s wall / 1 s CPU), not these limits.
   */
  limits?: ResourceLimits

  /**
   * Optional filename for stack traces. Default: "<prefix>".
   */
  filename?: string
}

/**
 * Handle to a precompiled prefix.
 *
 * `G` is the shape of globals declared at prepare time. `prefix.call()`
 * accepts only `Partial<G>` for its `globals` field — you may override any
 * declared global's implementation per call, but you cannot add names that
 * were not declared at prepare time.
 *
 * **Warm instances.** Runs on a prefix are served by resident
 * isolates: the first run cold-starts one (prefix evaluated once, under the
 * fixed warm-up budget), later runs reuse it and skip isolate boot and
 * prefix re-evaluation. Warmth is a cache, never a guarantee — module-scope
 * state MAY survive between runs on one instance, but any instance can be
 * evicted at any moment (a CPU/memory limit firing mid-execution, an abort
 * landing on running code, memory pressure,
 * `dispose()`), and concurrent runs of one prefix may share an instance or
 * be served by separate ones that share no state. Other sandboxes of the app
 * that prepared the same code under the same id use the same instances, and
 * with them module-scope state; when a run of theirs is stopped in the middle
 * of its code, yours on that instance fail with `ERR_INSTANCE_RESET`.
 * Do not rely on carryover, and do not rely
 * on per-run isolation within a prefix either: keep durable state outside
 * the sandbox, and do per-request setup inside the handler — lazy init
 * (`conn ??= await setup()`) runs under that call's budget and re-runs
 * correctly after any eviction.
 */
export interface Prefix<
  G extends HostGlobals = {},
  M extends Imports = {},
> {
  /**
   * The id passed to `prepare()`.
   */
  readonly id: string

  /**
   * Call a function exported by this prefix's module — nothing is compiled
   * per request. On a warm instance the prefix is not even re-evaluated:
   * `export` resolves against the retained module and the result carries
   * the function's return value:
   *
   * ```ts
   * const prefix = await sandbox.prepare({ id: 'checkout', code: bundle })
   * const result = await prefix.call({ export: 'default.fetch', args: [request] })
   * ```
   *
   * Globals declared at prepare time are active. You may rebind any subset
   * of them per call via `options.globals`; the prepare-time handler is used
   * for any name not overridden here. Same rule for `imports`, restricted to
   * host-import function exports declared in `M`.
   */
  call: (options: PrefixCallOptions<G, M>) => Promise<CallResult>

  /**
   * Release this handle. Subsequent call() calls on it reject with
   * `ERR_PREFIX_DISPOSED`, and so do this handle's calls that were not sent
   * to the runtime yet: one queued for a slot or a connection at once, one
   * still serializing its arguments once they have been read. This
   * handle's calls already running finish (`mode: 'graceful'`, the default)
   * or are hard-aborted like a fired `hardAbortSignal` (`mode: 'abort'`):
   * they end with `status: 'aborted'` and the `ERR_PREFIX_DISPOSED` error
   * as `reason`, and the `waitUntil` work of calls that already returned is
   * cut too. Other handles of the same id are untouched. `dispose()` does
   * not wait for running calls.
   *
   * The sandbox gives the prefix up when its last handle
   * to the id is disposed, and the runtime drops it once no sandbox of the app
   * holds it; that last handle's `dispose()` resolves once the
   * runtime confirmed it, or once the connection or the runtime ended
   * first (the next `prepare()` of the id then disposes it again). It
   * rejects only when the request could not be sent, such as after
   * `sandbox.dispose()`. Idempotent, and works on a broken prefix too; a
   * later `dispose({ mode: 'abort' })` still hard-aborts this handle's
   * calls that are still running.
   */
  dispose: (options?: PrefixDisposeOptions) => Promise<void>

  /**
   * Enables `await using prefix = await sandbox.precompile(...)` syntax.
   * Disposes gracefully.
   */
  [Symbol.asyncDispose]: () => Promise<void>

  /**
   * `true` until `dispose()`. A broken prefix is still alive: it is held
   * by the runtime and the host still owns its disposal.
   */
  readonly alive: boolean

  /**
   * `'ready'` until the runtime reports a prefix-stage failure, `'broken'`
   * from then on (see {@link PrefixStatus}), `'disposed'` after
   * `dispose()`. The client learns `'broken'` from the first run's
   * `{ ok: false, error: { stage: 'prefix' } }` result, or from an
   * `ERR_PREFIX_BROKEN` refusal if that result went to another client.
   */
  readonly status: PrefixStatus

  /**
   * The stored cold-start failure once the prefix is broken, `undefined`
   * before. Kept through `dispose()`. Always has `code`, `name`, `message`
   * and `stack`; `stage` and `fields` are present only when this client saw
   * the failing run's own result rather than a later `ERR_PREFIX_BROKEN`
   * refusal.
   */
  readonly error: RunError | undefined
}

/**
 * Lifecycle of a {@link Prefix}. `'broken'` means the prefix failed to
 * evaluate with one of its own, repeatable errors; every later run is
 * refused with `ERR_PREFIX_BROKEN` and the only retry is a new `prepare()`.
 * Load-dependent cold-start failures (`ERR_WARMUP_LIMIT`,
 * `ERR_MEMORY_LIMIT`) never break a prefix — the next run cold-starts again.
 */
export type PrefixStatus = 'ready' | 'broken' | 'disposed'

/**
 * Options for `prefix.dispose()`.
 */
export interface PrefixDisposeOptions {
  /**
   * What happens to this handle's calls already running in the runtime:
   * `'graceful'` (default) lets them finish, `'abort'` hard-aborts them
   * (`status: 'aborted'`, `reason` = the `ERR_PREFIX_DISPOSED` error) and
   * cuts the `waitUntil` work of calls that already returned. Calls not sent
   * yet reject with `ERR_PREFIX_DISPOSED` in both modes; one still
   * serializing its arguments rejects once they have been read.
   */
  mode?: 'graceful' | 'abort'
}

/**
 * Options for `prefix.call()` — a {@link CallTarget} plus the per-call
 * rebinding surface.
 *
 * `G` is the declared-globals shape from the matching `prepare()` call.
 * The `globals` field is typed as `Partial<G>` — only names present in `G`
 * may be overridden. Passing any other name is a TypeScript error at compile
 * time and rejects with `ERR_UNDECLARED_BINDING` at runtime. Every rebind
 * refusal rejects; nothing runs.
 */
export interface PrefixCallOptions<
  G extends HostGlobals,
  M extends Imports,
> extends CallTarget {
  /**
   * Override implementations for a **subset** of globals declared at
   * prepare() time. Only names present in `G` are accepted (TypeScript
   * error + a runtime rejection with `ERR_UNDECLARED_BINDING` for anything
   * else), but the function signature does not need to match the
   * prepare-time handler exactly — any `HostExportFunction`-compatible value
   * is accepted.
   */
  globals?: RebindGlobals<G>
  /**
   * Rebind host-module function exports declared at prepare() time.
   * Source module imports are frozen at prepare() time and cannot be rebound;
   * data exports are baked into the synthetic module. TypeScript enforces
   * this at the type level via `RebindImports<M>`; anything that slips
   * through rejects the call at runtime — `ERR_UNDECLARED_BINDING` for
   * locations never declared, `ERR_FROZEN_BINDING` for source modules and
   * data leaves, `ERR_INVALID_REBIND` for a non-function override value.
   */
  imports?: RebindImports<M>
  /**
   * Limits for this call, applied field by field on top of the prefix's
   * `prepare({ limits })` defaults. `memoryMb` is not a per-run option here.
   */
  limits?: ResourceLimits
  /**
   * Abort the run. Firing this is always SOFT: while queued the caller is
   * dequeued; a running run is abandoned at its next execution boundary —
   * nothing is interrupted mid-execution, the warm instance survives, and
   * co-resident runs are untouched. The result resolves with
   * `status: 'aborted'` carrying the runtime's real partial telemetry.
   *
   * A soft abort cannot reach code that never yields: a synchronous loop
   * keeps its thread until its CPU or wall limit fires, a hard abort
   * ({@link hardAbortSignal}), or dispose.
   */
  signal?: AbortSignal
  /**
   * HARD abort — the opt-in escalation. Firing this interrupts the run
   * wherever it is: executing JS is terminated immediately, and when that
   * lands mid-execution the shared instance is discarded and co-resident
   * runs fail with `ERR_INSTANCE_RESET` (cause `abort`). On a run that is
   * queued or suspended it degrades to the same clean abandon as `signal`,
   * so firing it is never worse than a soft abort. Typical use: fire
   * `signal` first, then this after your own patience runs out.
   */
  hardAbortSignal?: AbortSignal
}

// ─────────────────────────────────────────────────────────────────────────
// Host → sandbox calls
// ─────────────────────────────────────────────────────────────────────────

/**
 * Addresses a function that lives inside the sandbox, **relative to the
 * module's exports** — never `globalThis`. Either a top-level exported
 * function (`"handler"`) or a method on an exported object
 * (`"default.fetch"`).
 *
 * The receiver (`this`) is the object the final path segment was read from —
 * plain `a.b.c()` semantics — so `export default { fetch() { this.… } }` and
 * `export default new Worker()` (prototype methods included) both work.
 * A path that does not resolve, or resolves to something that is not
 * callable, fails the run with `ERR_CALL_TARGET_NOT_FOUND`.
 */
export interface CallTarget {
  /**
   * Dot-separated export path, e.g. `"default.fetch"` or `"handler"`.
   */
  export: string
  /**
   * Arguments for the call. They cross the boundary as **one** V8
   * serialization blob holding the array (identity between arguments
   * preserved), so anything in {@link HostExportData} is accepted — plus
   * `Request` / `Response` / `Headers` at any depth, which arrive in the
   * sandbox as real instances. Defaults to `[]`.
   */
  args?: unknown[]
}

// ─────────────────────────────────────────────────────────────────────────
// Direct run (no prefix)
// ─────────────────────────────────────────────────────────────────────────

export interface RunOptions {
  code: string
  limits?: OneOffResourceLimits
  globals?: HostGlobals
  imports?: Imports
  /**
   * Abort the run. Firing this is always SOFT: while queued the caller is
   * dequeued; a running run is abandoned at its next execution boundary —
   * nothing is interrupted mid-execution, the warm instance survives, and
   * co-resident runs are untouched. The result resolves with
   * `status: 'aborted'` carrying the runtime's real partial telemetry.
   *
   * A soft abort cannot reach code that never yields: a synchronous loop
   * keeps its thread until its CPU or wall limit fires, a hard abort
   * ({@link hardAbortSignal}), or dispose.
   */
  signal?: AbortSignal
  /**
   * HARD abort — the opt-in escalation. Firing this interrupts the run
   * wherever it is: executing JS is terminated immediately, and when that
   * lands mid-execution the shared instance is discarded and co-resident
   * runs fail with `ERR_INSTANCE_RESET` (cause `abort`). On a run that is
   * queued or suspended it degrades to the same clean abandon as `signal`,
   * so firing it is never worse than a soft abort. Typical use: fire
   * `signal` first, then this after your own patience runs out.
   */
  hardAbortSignal?: AbortSignal
  filename?: string
}

/**
 * `run()` options with a call: the module is evaluated, then
 * `call.export` is resolved against its freshly evaluated exports and
 * invoked. The result carries the function's return {@link CallSuccess.value}
 * instead of `exports` — never both.
 */
export interface RunCallOptions extends RunOptions {
  call: CallTarget
}

/**
 * Options for `sandbox.readExports()` — the deploy/registration path: load a
 * module once and read its declaration exports (IaC-style limits, connection
 * requirements, …). Function-valued exports are absent and reported in
 * {@link ReadExportsResult.skippedExports}, so reading the declarations of a
 * module that also exports handlers is not an error.
 */
export interface ReadExportsOptions {
  code: string
  limits?: ResourceLimits
  filename?: string
}

/**
 * What `sandbox.readExports()` resolves to. Unlike `run()`, failures reject
 * the returned promise, since the deploy path treats a broken module as
 * exceptional rather than as a result variant.
 */
export interface ReadExportsResult {
  exports: SandboxExports
  /**
   * Export names absent from `exports` because their value cannot cross the
   * boundary — see {@link RunSuccess.skippedExports}.
   */
  skippedExports: string[]
}

// ─────────────────────────────────────────────────────────────────────────
// Result
// ─────────────────────────────────────────────────────────────────────────

/**
 * Why a run was aborted — whatever value was passed to the aborting
 * `AbortController.abort(reason)` (or left `undefined`). Opaque to iso4 and
 * surfaced verbatim on {@link RunAborted.reason}; a consumer built on top
 * (e.g. a durable-workflow kernel expressing "suspend") gives it meaning.
 */
export type AbortReason = unknown

export type RunResult = RunSuccess | RunFailure | RunAborted

/**
 * Result of a run that carried a {@link CallTarget}: on success the called
 * function's return value replaces `exports` — never both. Failures and
 * aborts are shared with {@link RunResult}.
 */
export type CallResult = CallSuccess | RunFailure | RunAborted

/**
 * The success arm of a {@link CallResult}. Logs, timings, and bridge records
 * are identical to {@link RunSuccess}; only the value slot differs.
 */
export interface CallSuccess {
  status: 'completed'
  ok: true
  /**
   * The called function's return value — awaited first when the function
   * returned a Promise. Anything V8's serialization format carries arrives
   * as a real instance, including a `Response`.
   *
   * A `Response`/`Request` whose body STREAMS (sandbox code returned
   * `new Response(asyncIterable)` or passed `request.body` through)
   * arrives with a real `ReadableStream` body: read it or cancel it. Your
   * reads drive the sandbox's production under flow control (a slow
   * reader pauses the source); a stream neither read nor cancelled for
   * 10 seconds is dropped by the runtime and later reads reject. Body
   * failures after this result was delivered reject the read, never
   * change this result — the same split as a `fetch` body dying
   * mid-transfer.
   */
  value: unknown
  stdout: string[]
  stderr: string[]
  /**
   * Complete wall-clock from dispatch to the processed conclusion — async
   * waits, engine time for co-resident runs, machinery: everything. May
   * exceed the `wallTimeMs` limit, which counts {@link wallTimeMs} instead.
   */
  durationMs: number
  /**
   * The call's own logic time: execution plus async waits, each wait counted
   * until its answer arrived — engine time is excluded and visible as
   * `durationMs - wallTimeMs`. This is the number `limits.wallTimeMs` caps.
   * `cpuTimeMs ≤ wallTimeMs ≤ durationMs`.
   */
  wallTimeMs: number
  /**
   * CPU burned on the run's own thread; bridge waits excluded (itemized in
   * `bridgeCalls`), as is time spent descheduled under contention — so this
   * does not grow with how many runs share the host. V8's background threads
   * (GC, compilation) are not attributable to a run and are not included.
   */
  cpuTimeMs: number
  /**
   * See {@link RunSuccess.queueWaitMs}.
   */
  queueWaitMs?: number
  bridgeCalls: BridgeCallEntry[]
  /**
   * Memory the isolate holds after the call, in bytes: the JavaScript
   * objects plus the buffers (ArrayBuffer, typed arrays, stream data).
   * Measured without collecting garbage first, so it can include garbage,
   * except in two cases where the runtime collects first and reports the
   * reading after that collection: the run ended over the hard line, or a
   * warm call ended over the soft line because of buffers. It does not
   * include compiled code or V8's own bookkeeping. `undefined` when the
   * run was refused before it reached an isolate or its result was too
   * large to send; `0` when no reading could be taken (the instance died
   * or its warm-up failed).
   */
  memoryBytes?: number
  /**
   * Present when the call registered background work with `waitUntil` —
   * see {@link RunSuccess.waitUntil}. Never rejects.
   */
  waitUntil?: Promise<WaitUntilResult>
}

/**
 * Metadata for a single bridge call attempt, recorded by the Rust runtime on
 * the run's own clock. No payloads — names, timing, and sizes only — so
 * recording is cheap enough to stay always-on. Unbounded: every attempt gets
 * an entry (~100 bytes); consumers that only care about a subset filter the
 * list themselves.
 */
export type BridgeCallEntry = BridgeCallEntryBase & (
  | { ok: true }
  | { ok: false, reason: BridgeCallFailureReason }
)

/**
 * Why a bridge call did not succeed ({@link BridgeCallEntry} with
 * `ok: false`).
 *
 * - `blocked`: refused inside the runtime (`maxBridgeCalls`, payload over
 *   `maxBridgeCallBytes`, function argument, invalid import handle, failed
 *   write). Never reached the host; the sandbox promise rejected.
 * - `error`: the host answered with an error — the handler threw or
 *   rejected, the host could not decode the arguments, or the return value
 *   could not be serialized. The sandbox promise rejected.
 * - `unanswered`: sent, but no answer by the time these records were taken —
 *   abort, a limit, an uncaught throw, or the sandbox never awaited it. The
 *   handler ran (or is still running); its answer is discarded. On a run
 *   with pending `waitUntil` work the Result's records are a snapshot, so a
 *   call still in flight shows here even if it settles during the epilogue.
 * - `dropped`: the run's signal was already aborted when the call reached
 *   the host, so the handler was never invoked.
 */
export type BridgeCallFailureReason = 'blocked' | 'error' | 'unanswered' | 'dropped'

/**
 * Fields shared by every {@link BridgeCallEntry}.
 */
export interface BridgeCallEntryBase {
  /**
   * The name sandbox code called. Plain globals appear as-is (`fetch`),
   * shimmed globals under their public name (not the private stub), and
   * host-module import leaves as `<specifier>.<path>` (e.g.
   * `tools:search.query`).
   */
  name: string
  /**
   * Offset from run start to the attempt, in milliseconds — same clock as
   * the result's `durationMs`, so entries line up on a run timeline.
   */
  startMs: number
  /**
   * Round-trip time the sandbox waited for the response (host handler + IPC),
   * in milliseconds. For `unanswered` and `dropped` calls: the time until
   * the run ended. `0` for blocked attempts.
   */
  durationMs: number
  /**
   * Serialized size of the call's arguments in bytes — the same size
   * `maxBridgeCallBytes` is enforced against. `0` for attempts blocked
   * before argument serialization.
   */
  argBytes: number
  /**
   * Serialized size of the successful response value in bytes. `0` when the
   * handler failed or the call never settled.
   */
  responseBytes: number
}

/**
 * Outcome of a run's `waitUntil` grace phase, delivered through
 * {@link RunSuccess.waitUntil} / {@link CallSuccess.waitUntil}. The promise
 * always **resolves** (never rejects), so ignoring it — the intended common
 * case — produces no unhandled-rejection noise.
 */
export interface WaitUntilResult {
  /**
   * `settled`: every registered promise finished within the grace budget.
   * `truncated`: the budget (or a host abort) cut the work short.
   * `failed`: at least one registered promise rejected — a normal outcome,
   * the code finished via its error path; the rest were still driven.
   */
  status: 'settled' | 'truncated' | 'failed'
  /**
   * Complete wall time of the grace phase (after the result shipped), ms.
   */
  durationMs: number
  /**
   * The grace phase's own logic time — same rule as
   * {@link RunSuccess.wallTimeMs}, metered separately from the run's.
   */
  wallTimeMs: number
  /**
   * CPU burned by the instance's turns during the grace phase, ms.
   */
  cpuTimeMs: number
  /**
   * Console lines written during the grace phase — the run's own lines
   * arrived on the result itself.
   */
  stdout: string[]
  stderr: string[]
  /**
   * Bridge calls attempted during the grace phase.
   */
  bridgeCalls: BridgeCallEntry[]
  /**
   * The first rejection when `status === 'failed'`, or the fatal error that
   * ended a truncated phase, when one exists.
   */
  error?: { name: string, message: string }
}

/**
 * `status` is the primary discriminant across all three outcomes; `ok` is kept
 * as a convenience alias for `status === 'completed'`, so the common guard
 * stays `if (result.ok)`. Reach for `switch (result.status)` when a deliberate
 * abort must be told apart from a genuine failure.
 */
export interface RunSuccess {
  status: 'completed'
  ok: true
  exports: SandboxExports
  /**
   * Export names absent from `exports` because their value cannot cross the
   * boundary — a function (`export default { fetch }`), a Promise, or a value
   * whose serialization failed. Skipping is never fatal; the names are
   * reported here so nothing is silently hidden.
   *
   * A Promise is skipped **whatever its state**: the export path never awaits,
   * so `export default Promise.resolve(42)` is dropped exactly like a pending
   * one. Export the value instead — `export default await something()` — which
   * works because the module's own evaluation settles before the runtime reads
   * the namespace. `prefix.call()` is the opposite: it awaits a returned
   * Promise and resolves to its value.
   */
  skippedExports: string[]
  /**
   * Lines this run wrote to `console.log` / `.debug` / `.info`, capped by
   * `limits.maxStdoutBytes`. On a {@link CallResult}, prefix code shares the
   * same console: when a call cold-starts a warm instance, what the prefix
   * logged while evaluating arrives once, on that call's result, ahead of
   * the call's own lines.
   *
   * Only `log`/`debug`/`info`/`warn`/`error` are captured. The rest of the
   * sandbox's `console` is callable but emits nothing — see
   * `docs/conformance.md`.
   */
  stdout: string[]
  /**
   * Same as {@link RunSuccess.stdout}, for `console.warn` / `.error`.
   */
  stderr: string[]
  /**
   * Complete wall-clock time of the run (dispatch to the processed
   * conclusion), measured in the runtime — async waits, engine time for
   * co-resident runs, machinery: everything. May exceed the `wallTimeMs`
   * limit, which counts {@link wallTimeMs} instead. Milliseconds with
   * microsecond resolution.
   */
  durationMs: number
  /**
   * The run's own logic time: execution plus async waits, each wait counted
   * until its answer arrived — engine time is excluded and visible as
   * `durationMs - wallTimeMs`. This is the number `limits.wallTimeMs` caps.
   * `cpuTimeMs ≤ wallTimeMs ≤ durationMs`.
   */
  wallTimeMs: number
  /**
   * CPU burned on the run's own thread — time waiting on host bridge calls,
   * and time descheduled under contention, are excluded. Milliseconds with
   * microsecond resolution.
   */
  cpuTimeMs: number
  /**
   * How long this run waited on the host for a free run slot
   * (`maxConcurrentRuns`), before its frame was sent. Absent when a slot was
   * free and the run went straight out. Milliseconds with microsecond
   * resolution.
   *
   * The wait sits outside the other three clocks, which the runtime measures
   * from dispatch onwards — end to end, a caller sees this plus
   * {@link durationMs} plus frame transit. Rising `queueWaitMs` is the sign
   * that admission, not the code, is the bottleneck.
   */
  queueWaitMs?: number
  /**
   * One entry per bridge call the sandbox attempted, in attempt order —
   * including attempts that never reached the host (see
   * {@link BridgeCallFailureReason}). Recorded by the Rust runtime.
   */
  bridgeCalls: BridgeCallEntry[]
  /**
   * Memory the isolate holds after the run, in bytes: the JavaScript
   * objects plus the buffers (ArrayBuffer, typed arrays, stream data).
   * Measured without collecting garbage first, so it can include garbage,
   * except in two cases where the runtime collects first and reports the
   * reading after that collection: the run ended over the hard line, or a
   * warm call ended over the soft line because of buffers. It does not
   * include compiled code or V8's own bookkeeping. `undefined` when the
   * run was refused before it reached an isolate or its result was too
   * large to send; `0` when no reading could be taken (the instance died
   * or its warm-up failed).
   */
  memoryBytes?: number
  /**
   * Present when the run registered background work with `waitUntil`:
   * the value in this result was delivered early, the work keeps running
   * runtime-side, and this promise resolves with the grace phase's outcome
   * once it ends. `undefined` for every run that registered nothing. Safe to
   * ignore — it never rejects.
   */
  waitUntil?: Promise<WaitUntilResult>
}

export interface RunFailure {
  status: 'failed'
  ok: false
  /**
   * `false` is a promise: no sandbox code ran for this run, so repeating it
   * is safe. Prefix code counts when this run cold-started the instance.
   * `true` means code ran, or may have: whenever that is uncertain, such as a
   * connection lost at the wrong moment, it is `true`.
   */
  started: boolean
  error: RunError
  stdout: string[]
  stderr: string[]
  durationMs: number
  /**
   * See {@link RunSuccess.wallTimeMs}.
   */
  wallTimeMs: number
  cpuTimeMs: number
  /**
   * See {@link RunSuccess.queueWaitMs}. Absent on a run that failed before
   * admission — `ERR_QUEUE_FULL` is refused at the bound without waiting.
   */
  queueWaitMs?: number
  bridgeCalls: BridgeCallEntry[]
  /**
   * Memory the isolate holds after the run, in bytes: the JavaScript
   * objects plus the buffers (ArrayBuffer, typed arrays, stream data).
   * Measured without collecting garbage first, so it can include garbage,
   * except in two cases where the runtime collects first and reports the
   * reading after that collection: the run ended over the hard line, or a
   * warm call ended over the soft line because of buffers. It does not
   * include compiled code or V8's own bookkeeping. `undefined` when the
   * run was refused before it reached an isolate or its result was too
   * large to send; `0` when no reading could be taken (the instance died
   * or its warm-up failed).
   */
  memoryBytes?: number
}

/**
 * The run was stopped by an abort — a pre-aborted or mid-run `signal` passed to
 * `run()`, or a host handler that aborted the run. A deliberate outcome, not a
 * crash: `error` is retained (its `code` is always `ERR_ABORTED`) so existing
 * `!result.ok` / `error.code` checks keep working, and `reason` carries the
 * value handed to `abort(reason)`.
 */
export interface RunAborted {
  status: 'aborted'
  ok: false
  /**
   * See {@link RunFailure.started}. `false` for a signal that had already
   * fired at entry, and for a run aborted while it waited in the queue.
   */
  started: boolean
  error: RunError
  reason?: AbortReason
  stdout: string[]
  stderr: string[]
  durationMs: number
  /**
   * See {@link RunSuccess.wallTimeMs}.
   */
  wallTimeMs: number
  cpuTimeMs: number
  /**
   * Bridge calls recorded before the abort landed. Populated when the runtime
   * terminates gracefully — the common case, where the run was suspended
   * awaiting a bridge response. Empty (and `durationMs`/`cpuTimeMs` zero) only
   * when graceful termination falls back to socket teardown — e.g. a run
   * aborted while stuck in a tight synchronous loop, or a signal already
   * aborted at run entry.
   */
  bridgeCalls: BridgeCallEntry[]
}

export type SandboxExports = {
  /**
   * Value of `export default` in user code, or `undefined`.
   */
  default: unknown
} & {
  /**
   * Named exports live directly on the export object.
   */
  [name: string]: unknown
}

export interface RunError {
  code: RunErrorCode
  name: string
  message: string
  /**
   * Stack trace of the thrown error. `name`/`message`/`stack` are reserved:
   * they are always read from the error's dedicated properties and never
   * appear inside `fields`, so a thrown object cannot spoof them there.
   */
  stack?: string
  /**
   * All other own enumerable properties of the thrown error (everything
   * except name/message/stack), e.g. `status`, `reason`, or a `data` payload
   * from a custom error class — nested here so nothing can collide with
   * `code`. Present for ERR_USER_CODE and ERR_HOST_BRIDGE when the thrown
   * value is an object with serializable own properties.
   */
  fields?: Record<string, unknown>
  /**
   * Present only for `ERR_INSTANCE_RESET`: what interrupted the co-resident
   * run that took the shared instance down with it.
   */
  resetCause?: ResetCause
  /**
   * Present only for `ERR_INSTANCE_RESET`: the wire run id of the run whose
   * interruption reset the instance — an opaque number, but the same for
   * all victims of one reset in this sandbox, so they can be correlated. `0` when no run
   * caused it (the instance retired while idle), or a run of another sandbox
   * that shares the runtime.
   */
  culpritRunId?: number
  /**
   * `'prefix'` when the cold start this run paid for failed with one of the
   * prefix's own, repeatable errors (`ERR_USER_CODE`, `ERR_MODULE_NOT_FOUND`,
   * `ERR_IMPORT`, `ERR_PREFIX_BRIDGE_CALL`, `ERR_PREFIX_DID_NOT_SETTLE`), so
   * the failure is the prefix's, not the run code's. Absent for run-code
   * failures and for load-dependent cold-start failures (`ERR_WARMUP_LIMIT`,
   * `ERR_MEMORY_LIMIT`), which do not break the prefix. The same run moves
   * {@link Prefix.status} to `'broken'` (DESIGN.md §16.4).
   */
  stage?: 'prefix'
}

/**
 * Why a shared instance was reset under an innocent victim — see
 * `RunError.resetCause`. Every cause describes what the culprit run
 * (`culpritRunId`) did, never this run.
 *
 * `'unsupported'`: the culprit used something the runtime does not support
 * (today: dynamic `import()`), so the runtime ended it.
 */
export type ResetCause = 'cpu' | 'memory' | 'wall' | 'abort' | 'internal' | 'unsupported'

/**
 * Why a run's options were refused before anything ran. `sandbox.run()`,
 * `prefix.call()` and `prepare()` reject with an `Error`
 * whose `code` is one of these; a run never returns them as a result. The
 * client checks first and throws without a runtime round trip; the runtime
 * repeats every check (except `ERR_INVALID_REBIND`) and the client throws its
 * answer the same way; the runtime alone raises `ERR_PREFIX_ID_TAKEN`, from
 * `prepare()`. `ERR_PREFIX_DISPOSED`: the prefix was disposed; a prefix the
 * runtime no longer holds fails with `ERR_PREFIX_UNKNOWN` instead.
 */
export type SetupErrorCode =
  | 'ERR_PREFIX_DISPOSED'
    /**
     * The prefix is broken: its cold start failed with one of the prefix's
     * own, repeatable errors (`ERR_USER_CODE`, `ERR_MODULE_NOT_FOUND`,
     * `ERR_IMPORT`, `ERR_PREFIX_BRIDGE_CALL`, `ERR_PREFIX_DID_NOT_SETTLE`),
     * so no later run on it can succeed. The thrown error's `cause` is that
     * stored failure, also available as {@link Prefix.error}. The run that
     * paid for the cold start got it as an `{ ok: false }` result with
     * `stage: 'prefix'`; every run after that is refused without booting an
     * isolate. The only retry is a new `prepare()`.
     */
  | 'ERR_PREFIX_BROKEN'
    /**
     * A `prefix.call()` binding (global or import rebind)
     * names something that was never declared at `prepare()` time, a
     * runtime-owned name included. Declared-but-locked locations are
     * `ERR_FROZEN_BINDING`.
     */
  | 'ERR_UNDECLARED_BINDING'
    /**
     * A host global uses a name the runtime owns (`console`, `setTimeout`,
     * `Response`, … — see {@link HostGlobals}) and may not shadow it, or one
     * of the non-writable `NaN`, `undefined` and `Infinity`, or `__proto__`.
     */
  | 'ERR_RESERVED_NAME'
    /**
     * A rebind targets a declared location that is frozen with the prefix: a
     * source module, a host-module data leaf, or a data or string global.
     * Only function leaves and function globals can be rebound.
     */
  | 'ERR_FROZEN_BINDING'
    /**
     * A rebind offered a value of the wrong type for its declared location —
     * a function leaf or a function global can only be rebound with a
     * function, a host module or object node only with a plain object.
     * Host-detected, never reported by the runtime.
     */
  | 'ERR_INVALID_REBIND'
    /**
     * `prepare()` named an id this sandbox still holds with other code or
     * other memory limits; the message names which. Dispose every handle to
     * the id first, or pick another id.
     */
  | 'ERR_PREFIX_ID_TAKEN'

/**
 * Why a run failed, in a `{ ok: false }` result. Setup refusals are thrown
 * instead and carry a {@link SetupErrorCode}. `readExports()` rejects on
 * any failure; `prepare()` never runs anything, so a broken prefix reports
 * these on its first run.
 */
export type RunErrorCode =
  | /**
     * Uncaught exception or rejected top-level await in sandbox JS, in run
     * or prefix code. A syntax error is one too: `name` is `SyntaxError`,
     * `stack` carries the file and line (`<prefix>` or the prefix's
     * `filename` when the prefix is broken), and for a source import the
     * message names the specifier.
     */
  'ERR_USER_CODE'
  | 'ERR_MEMORY_LIMIT'
  | 'ERR_CPU_TIMEOUT'
  | 'ERR_WALL_TIMEOUT'
  | 'ERR_ABORTED'
    /**
     * No module with this specifier. The message names it, and the importing
     * module when that is not the run's own code.
     */
  | 'ERR_MODULE_NOT_FOUND'
    /**
     * Any other import failure, with V8's message: a missing named export,
     * or another module-linking error. Also a dynamic `import()`, which is
     * not supported and ends the whole run; sandbox code cannot catch it.
     * An `import()` whose arguments V8 itself rejects (`import(Symbol())`)
     * throws a catchable error instead, and loads nothing.
     */
  | 'ERR_IMPORT'
  | 'ERR_FUNCTION_ARGUMENT_NOT_SUPPORTED'
  | 'ERR_EXPORT_NOT_SERIALIZABLE'
    /**
     * A registered host type (`Request`, `Response`, …) cannot cross this
     * boundary in this position — an unimplemented tag, or content that is not
     * self-contained such as a stream body — or a host value nests too deep
     * for the runtime to read. See `docs/protocol.md` §4.4.5.
     */
  | 'ERR_TYPE_NOT_SERIALIZABLE'
  | 'ERR_EXPORT_TOO_LARGE'
    /**
     * A `call.export` path did not resolve against the module's exports, or
     * resolved to a value that is not callable. The message says which and
     * names the path.
     */
  | 'ERR_CALL_TARGET_NOT_FOUND'
  | 'ERR_HOST_BRIDGE'
  | 'ERR_BRIDGE_PAYLOAD_TOO_LARGE'
  | 'ERR_BRIDGE_CALL_LIMIT_EXCEEDED'
    /**
     * This run was an innocent victim: a co-resident run on the same shared
     * instance was interrupted mid-execution (CPU/memory guard, a forced
     * abort, or a dynamic `import()`, reported as cause `unsupported`), so the
     * instance could no longer be trusted and every run in flight on it
     * failed. Carries `resetCause` and `culpritRunId`; the
     * telemetry fields are this run's real partial values. Never retried
     * automatically — the victim may have had side effects.
     */
  | 'ERR_INSTANCE_RESET'
    /**
     * The runtime's memory admission refused this run. Either it needed a
     * NEW isolate, and the runtime's own memory plus its `memoryMb` would
     * cross 90% of the container limit minus `hostReserveMb` — or the run is uncapped
     * (`memoryMb: 0`) while memory is already at the budget. Or it would
     * join a warm instance already serving runs while memory is at or
     * above the budget (`memoryBudgetMb`). A new isolate is also refused when
     * its `memoryMb` does not fit under 90% of the container limit with
     * everything in the container counted, the host too, or while that
     * could not be measured for 10 s. It is also the code while the system or
     * the container has no memory left to start the sandbox process. The message names the limit that was hit and
     * carries the measured numbers. Nothing ran; retrying after memory
     * frees is safe. Concurrency overload is `ERR_QUEUE_FULL` or
     * `ERR_CAPACITY_CPU`, not this: the capacity limits are separate, and
     * only this one is memory.
     */
  | 'ERR_CAPACITY_MEMORY'
    /**
     * The runtime refused this run because its cores are full: this sandbox's
     * oldest waiting turn has waited over 20 ms, the runtime's cap of fresh
     * runs waiting for a first turn is taken, or the places still free are
     * kept for other sandboxes that share the runtime. The message says which. One-offs and
     * prefix calls on new or existing instances are all refused. Nothing ran;
     * retrying later is safe.
     */
  | 'ERR_CAPACITY_CPU'
    /**
     * Shed at the host-side queue bound: `maxQueuedRuns` callers were
     * already waiting for a run slot. Never reached the runtime; telemetry
     * is zero. Retry when load falls, or raise `maxQueuedRuns`.
     */
  | 'ERR_QUEUE_FULL'
    /**
     * Prefix top-level evaluation never settled — nothing in the isolate
     * can resolve the awaited promise while a prefix evaluates. Reported on
     * the run that cold-started the instance.
     */
  | 'ERR_PREFIX_DID_NOT_SETTLE'
    /**
     * Prefix code called a bridge callable (bridge global, shim global, or
     * host-import function). The bridge does not exist while a prefix
     * evaluates, so bridge calls in a prefix are not supported (yet) — do
     * the call in `run()` code instead. Reported on the run that
     * cold-started the instance.
     */
  | 'ERR_PREFIX_BRIDGE_CALL'
    /**
     * Warm-up (prefix evaluation + per-instance runtime installs) exceeded its fixed budget
     * (1 s wall / 1 s CPU — not configurable; Cloudflare's script-startup
     * model). Enforced at every instance cold start and reported on the run
     * that paid for it. Move expensive setup into the handler: lazy init on
     * first call runs under that call's budget and survives warm reuse.
     */
  | 'ERR_WARMUP_LIMIT'
    /**
     * The runtime does not hold this prefix: it was never prepared there,
     * was dropped, or was prepared with other code. Nothing ran.
     */
  | 'ERR_PREFIX_UNKNOWN'
    /**
     * The runtime answered with a `Result` belonging to a different run, sent
     * a frame that has no place in the run protocol, or sent bytes the host
     * cannot read. Host-detected, never
     * reported by the runtime: the two sides lost frame alignment on that
     * connection, so what became of this run is unknown. `started` is `true`
     * for a run already sent, `false` for one that was not, and the telemetry
     * fields are zero.
     *
     * The connection is destroyed and replaced before the result is returned,
     * so a retry runs on a fresh one. Seeing this at all is a bug worth
     * reporting; it should be unreachable.
     */
  | 'ERR_PROTOCOL_DESYNC'
    /**
     * The sandbox process exited before the run finished. Host-detected;
     * telemetry is zero. `started: false` means no sandbox code ran and the
     * run can be repeated; iso4 repeats none by itself. The sandbox goes on
     * with a new process: runs that were still waiting get it, and a repeat
     * does too. All sandboxes of the app share the process, so its end fails
     * the runs of all of them. Which run ended it is not known.
     *
     * A process that is stuck for some seconds is ended as well. One long
     * native call can do that, such as a search through a huge string, which
     * no limit interrupts. So is a process in a container whose memory is at
     * 95 % of its limit, everything in it counted, the host too; the message
     * says so. Without a container limit none is ended for memory.
     */
  | 'ERR_CHILD_CRASHED'
    /**
     * The connection to the sandbox process was lost or could not be opened,
     * and the process was not seen to exit, or no process can be started.
     * The first is not proof that it lives.
     * Causes: another run on the same connection was hard-aborted and got no
     * answer in time, an answer to a host call could not be sent, this host
     * stopped reading, or it has no free file handles. While no process can
     * be started runs fail with this at once; iso4 goes on trying every 250 ms
     * to 30 s. Once the main process of the app has ended, it does not: every
     * later call of a worker that still lives fails with this.
     * After repeated crashes the next process waits as long before its
     * start, and a run that has waited 10 s for it fails with this too. The
     * message carries the cause. Host-detected; telemetry is zero. `started: false` means no
     * sandbox code ran and the run can be repeated; the next run opens a new
     * connection.
     */
  | 'ERR_CHILD_UNREACHABLE'
  | 'ERR_INTERNAL'
