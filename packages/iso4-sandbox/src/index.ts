/**
 * \@iso4/sandbox - public entry point.
 *
 * Spawns the Rust V8 subprocess, admits runs through a slot pool over
 * lazily opened UDS connections, and exposes the `Sandbox` + `Prefix` API.
 */

import { Buffer } from 'node:buffer'
import { mkdtemp, rm } from 'node:fs/promises'
import { rmSync } from 'node:fs'
import { availableParallelism, tmpdir, totalmem } from 'node:os'
import { dirname, join } from 'node:path'
import process from 'node:process'
import { spawn } from 'node:child_process'
import { randomBytes } from 'node:crypto'
import type { ChildProcess } from 'node:child_process'

import { resolveRuntimeBinary } from './binary'
import type { ReadResult, RunAttempt, RunIdCounter } from './client'
import { ConnectionLostError, HandshakeTimeoutError, ProtocolDesyncError, RunAbortedError, RuntimeIpcClient } from './client'

import { QueueFullError, RunPool } from './pool'
import {
  PayloadDecodeError,
  decodePrecompileResultPayload,
  decodeRunCompletionPayload,
} from './ipc'
import type { CallPayload, DecodedRunComplete, ImportBindingPayload, WireHeapLimits } from './ipc'
import type {
  CallResult,
  HostGlobals,
  MemoryLimit,
  PrecompileOptions,
  PrefixCallOptions,
  PrefixDisposeOptions,
  RebindGlobals,
  Prefix,
  PrefixStatus,
  ReadExportsOptions,
  ReadExportsResult,
  ResourceLimits,
  RunCallOptions,
  RunError,
  SetupErrorCode,
  RunAborted,
  RunFailure,
  RunOptions,
  RunResult,
  Sandbox,
  SandboxOptions,
  SandboxStats,
  Imports,
  WaitUntilResult,
} from './types'

// ── Global processing (imported from globals.ts for testability) ──────────

import { declareGlobals, extractBridgeGlobals, processGlobals, setupError } from './globals.js'
import type { DeclaredGlobal } from './globals.js'
import {
  ImportRebindError,
  declaredImportShape,
  mergeRebindImports,
  processImports,
} from './imports.js'
import type { ImportHandlerMap } from './imports.js'
import { materializeHostTypesInGlobals, serializeHostValue } from './v8-codec.js'
import { brandKeyForToken, DESCRIPTOR_TOKEN_LEN, StreamSourceRegistry, withBodyStreamBinder } from './web-codec.js'

export type {
  ResourceLimits,
  OneOffResourceLimits,
  ResetCause,
  HostGlobals,
  HostGlobalValue,
  DataGlobal,
  BridgeCallEntry,
  BridgeCallEntryBase,
  BridgeCallFailureReason,
  BridgeGlobal,
  BridgeWithShim,
  GlobalOptions,
  StringGlobal,
  RebindValue,
  RebindGlobals,
  Imports,
  ImportValue,
  HostModuleObject,
  HostModuleValue,
  HostExportData,
  HostExportFunction,
  RebindImports,
  RebindHostModule,
  CallResult,
  CallSuccess,
  CallTarget,
  CreateSandbox,
  Sandbox,
  SandboxOptions,
  SandboxStats,
  PrecompileOptions,
  Prefix,
  PrefixCallOptions,
  PrefixDisposeOptions,
  PrefixStatus,
  ReadExportsOptions,
  ReadExportsResult,
  RunCallOptions,
  RunOptions,
  RunResult,
  RunSuccess,
  RunFailure,
  MemoryLimit,
  SandboxExports,
  RunError,
  RunErrorCode,
  SetupErrorCode,
  WaitUntilResult,
} from './types'

/**
 * Default queue bound. Fixed rather than a multiple of the concurrency,
 * which now moves with the workload: a threshold that moved with it would
 * tighten exactly when load rises. Sits above the ~8 k concurrent runs one
 * host process was measured to sustain, so it bounds memory without
 * shedding work the sandbox could still have taken.
 */
const DEFAULT_MAX_QUEUED_RUNS = 10_000

// The only host environment the child gets; `*` matches by prefix.
const CHILD_ENV = ['TZ', 'LANG', 'RUST_BACKTRACE', 'LC_*', 'ISO4_*']

// ── Public API ─────────────────────────────────────────────────────────────

// The next child's `--id`. One counter per module instance, so per thread:
// ids are not unique across worker threads yet.
let nextChildId = 1

export async function createSandbox(options?: SandboxOptions): Promise<Sandbox> {
  if (options !== undefined && 'maxIsolates' in options) {
    // Untyped callers would otherwise silently fall back to the default
    // concurrency — the same removal contract as `limits.memoryMb`.
    throw new TypeError(
      '[@iso4/sandbox] maxIsolates was removed: capacity admits runs, not '
      + 'connections — set maxConcurrentRuns instead (same default: '
      + 'os.availableParallelism())',
    )
  }
  const binaryPath = resolveRuntimeBinary(options)
  validateMemoryMb(options?.memoryMb, 'memoryMb')
  const hostReserveMb = resolveHostReserveMb(options?.hostReserveMb)
  const warmBudgetBytes = resolveWarmBudgetBytes(options?.memoryBudgetMb, hostReserveMb)
  // Pinned or adaptive: an explicit number is enforced for the process
  // lifetime and the runtime's allowance is ignored; otherwise the sandbox
  // starts at one run per core and follows what the runtime reports.
  const pinnedConcurrency = options?.maxConcurrentRuns
  const maxConcurrentRuns = pinnedConcurrency ?? availableParallelism()
  if (!Number.isInteger(maxConcurrentRuns) || maxConcurrentRuns < 1) {
    // 0 or a negative value would queue every run forever (total deadlock),
    // and a fractional value admits more runs than documented.
    throw new TypeError(
      '[@iso4/sandbox] maxConcurrentRuns must be an integer >= 1',
    )
  }
  if (pinnedConcurrency !== undefined)
    warnIfSlotsOutrunMemory(maxConcurrentRuns, options?.memoryMb, warmBudgetBytes, hostReserveMb)
  const maxQueuedRuns = options?.maxQueuedRuns ?? DEFAULT_MAX_QUEUED_RUNS
  if (!Number.isInteger(maxQueuedRuns) || maxQueuedRuns < 0) {
    // 0 is valid (no queue: slots full = fail immediately); fractional or
    // negative bounds are nonsense.
    throw new TypeError(
      '[@iso4/sandbox] maxQueuedRuns must be an integer >= 0',
    )
  }

  // Access control on the socket is the directory it lives in: a fresh
  // owner-only (0700) directory per sandbox, so the kernel refuses any other
  // local user at connect time. Same model as workerd, postgres and
  // ssh-agent — the filesystem is the ACL, no application-level secret.
  const socketDir = await mkdtemp(join(tmpdir(), 'iso4-v8-'))
  const socketPath = join(socketDir, 'runtime.sock')

  // Random per-sandbox descriptor token (docs/protocol.md §5.1): every
  // connection sends it at handshake, and host-type descriptors are stamped
  // with the brand key derived from it, so the runtime rehydrates only
  // descriptors this host actually emitted. Never surfaced to sandbox code.
  const descriptorToken = randomBytes(DESCRIPTOR_TOKEN_LEN)
  const brandKey = brandKeyForToken(descriptorToken)

  // The runtime needs two capacity facts: the warm budget (the shedding
  // mark it holds its own RSS against) and the host reserve its admission
  // line subtracts from the container limit, so both lines share one base.
  // Concurrency is bounded by this host's slot pool;
  // there is no instance-count cap (celld's stance — their resident
  // ceiling defaults to unlimited).
  const proc = spawn(binaryPath, [
    '--socket',
    socketPath,
    '--id',
    String(nextChildId++),
    '--warm-budget-bytes',
    String(warmBudgetBytes),
    '--host-reserve-bytes',
    String(hostReserveMb * 1024 * 1024),
  ], {
    // stderr carries the [iso4-v8] lines; `ISO4_V8_TRACE=1` adds per-run traces.
    stdio: ['ignore', 'ignore', 'inherit'],
    env: Object.fromEntries(Object.entries(process.env).filter(([name]) =>
      CHILD_ENV.some((entry) => entry.endsWith('*') ? name.startsWith(entry.slice(0, -1)) : name === entry))),
  })

  proc.once('error', (err) => {
    process.stderr.write(`[@iso4/sandbox] failed to start V8 process: ${err.message}\n`)
  })

  // From here to the `return`, this function is the only owner of the child.
  // A caller that gets an exception never receives a `Sandbox`, so it has
  // nothing to call `dispose()` on — every failure has to shut the child down
  // itself or the process outlives the call, holding its isolate heaps and its
  // socket file until someone kills it by hand. A service that retries
  // `createSandbox` would otherwise collect one of those per attempt.
  try {
    // Run connections open lazily, on demand, and are reused for the process
    // lifetime — capacity is the slot pool's admission number, not a set of
    // sockets (see `pool.ts`). Nothing connects eagerly here except the
    // control connection below.
    let pool: RunPool
    // One counter for every connection to this child, so `run=N` names one run.
    const runIds: RunIdCounter = { last: 0 }
    const connect = (): Promise<RuntimeIpcClient> =>
      RuntimeIpcClient.connect({
        socketPath,
        descriptorToken,
        runIds,
        // Every Result carries the runtime's current allowance; an explicit
        // maxConcurrentRuns pins the number and ignores it.
        onSlotAllowance: pinnedConcurrency === undefined
          ? (allowance) => pool.setSlotLimit(allowance)
          : undefined,
      })
    pool = new RunPool(maxConcurrentRuns, maxQueuedRuns, connect)

    // Dedicated control connection for `stats()`: it never enters the
    // pool, so a capacity snapshot answers even while every run slot is busy —
    // exactly when it is most wanted. Opened eagerly, it is also the one
    // handshake `createSandbox` performs — a version or V8-format mismatch
    // still fails here, at creation, instead of at the first run.
    const statsClient = await connectAtStartup(connect, socketPath, proc)

    return new SandboxImpl(proc, pool, statsClient, socketPath, brandKey, options?.memoryMb)
  } catch (error) {
    proc.kill()
    // The runtime leaves its socket directory behind, and nothing else will
    // remove it now — `dispose()` is the only other place that does, and there
    // is no instance to call it on.
    await rm(socketDir, { recursive: true, force: true }).catch(() => {})
    throw error
  }
}

/**
 * The warm budget in bytes — the ONE capacity fact the runtime needs
 * (celld's model): the RSS mark it sheds against.
 * Independent of `memoryMb`: RSS is measured, not derived from per-isolate
 * caps, so an uncapped-heap sandbox is budgeted all the same.
 * @param memoryBudgetMb the explicit budget knob (> 0), or undefined for
 * the container-aware default
 * @param hostReserveMb what the default subtracts from the container limit
 */
function resolveWarmBudgetBytes(
  memoryBudgetMb: number | undefined,
  hostReserveMb: number,
): number {
  if (memoryBudgetMb !== undefined && !Number.isFinite(memoryBudgetMb)) {
    // Infinity/NaN would reach the child as `--warm-budget-bytes Infinity`,
    // kill it at arg parsing, and surface as an unrelated socket timeout.
    throw new TypeError(
      '[@iso4/sandbox] memoryBudgetMb must be a finite number of megabytes',
    )
  }
  if (memoryBudgetMb !== undefined && Math.floor(memoryBudgetMb * 1024 * 1024) < 1) {
    throw new TypeError(
      '[@iso4/sandbox] memoryBudgetMb must be a number of megabytes > 0',
    )
  }
  const budgetMb = memoryBudgetMb ?? defaultMemoryBudgetMb(hostReserveMb)
  // Clamp to the JS safe-integer range: beyond it the byte math rounds and
  // ≥ 1e21 stringifies to exponential notation, which kills the child.
  return Math.min(Math.floor(budgetMb * 1024 * 1024), Number.MAX_SAFE_INTEGER)
}

/**
 * Default Node-host reserve (~80 MB measured, plus margin) held back from the
 * container limit. Mirrors `container.rs` `DEFAULT_HOST_RESERVE_BYTES`: change both.
 */
const DEFAULT_HOST_RESERVE_MB = 128

/**
 * The host reserve both capacity lines are drawn from: the runtime gets it
 * on the command line, the default budget below subtracts the same number.
 * @param hostReserveMb the explicit knob, or undefined for the default
 */
function resolveHostReserveMb(hostReserveMb: number | undefined): number {
  if (hostReserveMb === undefined)
    return DEFAULT_HOST_RESERVE_MB
  if (!Number.isInteger(hostReserveMb) || hostReserveMb < 0) {
    // A fractional value would reach the child as a fractional byte count
    // and kill it at arg parsing; a negative one would ADD to the limit.
    throw new TypeError(
      '[@iso4/sandbox] hostReserveMb must be an integer >= 0 (megabytes; 0 = no reserve)',
    )
  }
  // Past the safe-integer range the byte count stringifies to exponential
  // notation and kills the child at arg parsing; such a reserve already
  // swallows every container limit, so clamping changes no real outcome.
  return Math.min(hostReserveMb, Math.floor(Number.MAX_SAFE_INTEGER / (1024 * 1024)))
}

/**
 * Default memory budget (the 80% shedding mark): 80% of what remains of the
 * container limit after the Node-host reserve — container/cgroup-aware via
 * `process.constrainedMemory()` (`os.totalmem()` lies inside containers;
 * the fallback covers bare metal, where constrainedMemory reports 0). The
 * runtime compares its own RSS against it, and derives its hard admission
 * line at 90% of the same base.
 *
 * Floored at 64 MB: on a host at or below the reserve the subtraction goes
 * to zero or negative, and a zero DEFAULT would silently disable the
 * watermarks on exactly the memory-starved machines that need them most.
 * The floor makes such a host shed warmth aggressively instead — degraded,
 * never unprotected — and says so on stderr.
 * Must equal core's `container.rs` `default_budget_bytes` while this host
 * computes it; both run `crates/core/testdata/default-budget.txt`.
 * @param hostReserveMb the reserve both lines are drawn from
 */
function defaultMemoryBudgetMb(hostReserveMb: number): number {
  const totalMb = containerLimitMb()
  const budgetMb = Math.floor((totalMb - hostReserveMb) * 0.8)
  if (budgetMb < 64) {
    process.stderr.write(
      `[@iso4/sandbox] host memory (${Math.floor(totalMb)} MB) leaves no room `
      + `for a warm budget after the ${hostReserveMb} MB host reserve — `
      + `flooring the budget at 64 MB (expect aggressive eviction); `
      + `set memoryBudgetMb explicitly to tune\n`,
    )
    return 64
  }
  return budgetMb
}

/**
 * The container limit in megabytes, as the runtime reads it.
 * `constrainedMemory()` reports 0/undefined when there is no cgroup limit —
 * except on cgroup v1, where "unlimited" is a sentinel near 2^63 (seen on
 * GitHub Actions runners). Take the smaller of it and the host total instead
 * of trusting either alone: a real container limit is below the host total,
 * and the sentinel is above it.
 */
function containerLimitMb(): number {
  const constrained = process.constrainedMemory?.() || Number.POSITIVE_INFINITY
  return Math.min(constrained, totalmem()) / (1024 * 1024)
}

/**
 * The memory one run may reach, in megabytes — what capacity planning has to
 * reserve for a slot. The worst case is a prefix instance's TERMINATING line,
 * band included; a one-off's is the bare cap. An unset `memoryMb` reaches the
 * child as 128 (the runtime's `types.rs` `DEFAULT_MEMORY_MB`). `0` = uncapped,
 * which has no arithmetic.
 * @param memoryMb
 */
function runCeilingMb(memoryMb: number | MemoryLimit | undefined): number {
  return hardCeilingMb(memoryMb) ?? 128 + heapBandMb(128)
}

/**
 * Explicit knobs that promise more concurrent heap than this container can
 * hold. Warns, never throws: the ceiling is a worst case, and a
 * workload whose runs stay well under it may never feel this.
 * @param maxConcurrentRuns the explicit slot count
 * @param memoryMb
 * @param warmBudgetBytes
 * @param hostReserveMb
 */
function warnIfSlotsOutrunMemory(
  maxConcurrentRuns: number,
  memoryMb: number | MemoryLimit | undefined,
  warmBudgetBytes: number,
  hostReserveMb: number,
): void {
  const ceilingMb = runCeilingMb(memoryMb)
  const budgetMb = Math.floor(warmBudgetBytes / (1024 * 1024))
  // memoryMb: 0 (uncapped) has no ceiling; a sub-megabyte budget floors to 0.
  if (ceilingMb <= 0 || budgetMb <= 0)
    return
  const wantMb = maxConcurrentRuns * ceilingMb
  if (wantMb <= budgetMb)
    return
  const lineMb = Math.floor((containerLimitMb() - hostReserveMb) * 0.9)
  let consequence = `over the ${budgetMb} MB memory budget — warm instances are `
    + `evicted to hold the mark; lower maxConcurrentRuns or memoryMb, or raise `
    + `memoryBudgetMb`
  if (wantMb > lineMb) {
    consequence = `over the runtime's ${lineMb} MB admission line — runs that need `
      + `a new isolate fail with ERR_CAPACITY_MEMORY; lower maxConcurrentRuns or memoryMb`
  }
  process.stderr.write(
    `[@iso4/sandbox] maxConcurrentRuns ${maxConcurrentRuns} × a ${ceilingMb} MB `
    + `heap ceiling = ${wantMb} MB, ${consequence}\n`,
  )
}

// ── Helpers ────────────────────────────────────────────────────────────────

async function connectAtStartup(
  connect: () => Promise<RuntimeIpcClient>,
  socketPath: string,
  proc: ChildProcess,
  timeoutMs = 5_000,
): Promise<RuntimeIpcClient> {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    try {
      return await connect()
    } catch (error) {
      // No socket file yet, or bound but not yet listening: the child creates
      // the file at bind() and accepts only after listen().
      const code = (error as { code?: string }).code
      if (code !== 'ENOENT' && code !== 'ECONNREFUSED')
        throw error
      // A child that died at startup — bad argument, a socket it could not
      // bind — will never create the file, so waiting out the timeout and then
      // blaming the socket reports the symptom and hides the cause. Its stderr
      // is inherited, so the real complaint is already on the host's stderr;
      // name the exit here so the thrown error points at it.
      if (proc.exitCode !== null || proc.signalCode !== null) {
        throw new Error(
          `[@iso4/sandbox] the V8 process exited before its socket appeared `
          + `(exit code ${proc.exitCode}, signal ${proc.signalCode}). `
          + `Its own diagnostics are on this process's stderr.`,
        )
      }
      await new Promise((resolve) => {
        setTimeout(resolve, 50)
      })
    }
  }
  throw new Error(
    `[@iso4/sandbox] V8 process socket not available after ${timeoutMs}ms: ${socketPath}`,
  )
}

/**
 * Map a decoded `RunComplete` frame to the public {@link WaitUntilResult},
 * synthesizing a truncated report when the connection died mid-grace.
 * @param report the decoded frame, or `undefined` on connection loss
 */
function waitUntilResultFrom(report: DecodedRunComplete | undefined): WaitUntilResult {
  if (report === undefined) {
    return {
      status: 'truncated',
      durationMs: 0,
      wallTimeMs: 0,
      cpuTimeMs: 0,
      stdout: [],
      stderr: [],
      bridgeCalls: [],
      error: { name: 'Error', message: 'connection lost during the waitUntil grace phase' },
    }
  }
  const out: WaitUntilResult = {
    status: report.status,
    durationMs: report.durationMs,
    wallTimeMs: report.wallTimeMs,
    cpuTimeMs: report.cpuTimeMs,
    stdout: report.stdout,
    stderr: report.stderr,
    bridgeCalls: report.bridgeCalls,
  }
  if (report.error !== undefined)
    out.error = report.error
  return out
}

/**
 * The `ResourceLimits` fields the wire carries as a `u32`; `0` disables each,
 * except `cpuTimeMs` and `wallTimeMs`, which must be at least 1.
 */
const U32_LIMIT_FIELDS = [
  'cpuTimeMs',
  'wallTimeMs',
  'maxBridgeCallBytes',
  'maxExportBytes',
  'maxStdoutBytes',
  'maxStderrBytes',
  'maxBridgeCalls',
  'graceMs',
] as const satisfies readonly (keyof ResourceLimits)[]

const U32_MAX = 0xFFFF_FFFF

/**
 * Refuse a limit the wire cannot carry as a `u32` instead of letting the
 * encoder throw a `RangeError` or silently truncate a fraction.
 * @param limits the caller's `limits` option
 */
function validateLimits(limits: ResourceLimits | undefined): void {
  if (limits === undefined)
    return
  if (limits === null || typeof limits !== 'object')
    throw new TypeError('[@iso4/sandbox] limits must be an object')
  for (const field of U32_LIMIT_FIELDS) {
    const value: unknown = limits[field]
    const min = field === 'cpuTimeMs' || field === 'wallTimeMs' ? 1 : 0
    if (value !== undefined && !(Number.isInteger(value) && (value as number) >= min && (value as number) <= U32_MAX)) {
      throw new TypeError(
        `[@iso4/sandbox] limits.${field} must be an integer from ${min} to ${U32_MAX}`,
      )
    }
  }
}

/**
 * Only the public `u32` fields; heap caps come from `heapCapsForWire`, so an
 * untyped caller cannot smuggle `memoryMb`/`hardMemoryMb` onto the wire.
 * @param limits the validated `limits` option
 */
function wireLimits(limits: ResourceLimits | undefined): ResourceLimits {
  const out: ResourceLimits = {}
  for (const field of U32_LIMIT_FIELDS) {
    if (limits?.[field] !== undefined)
      out[field] = limits[field]
  }
  return out
}

/**
 * A heap cap must be an integer number of megabytes ≥ 0 (0 = uncapped):
 * the wire carries it as a u32, and a fractional or negative value would
 * silently misencode instead of capping.
 * @param value the candidate cap — a plain number, or the two-line object
 * @param where the option name for the error message
 */
function validateMemoryMb(value: number | MemoryLimit | undefined, where: string): void {
  if (value === undefined)
    return
  if (typeof value === 'number') {
    if (!Number.isInteger(value) || value < 0 || value > U32_MAX) {
      throw new TypeError(
        `[@iso4/sandbox] ${where} must be an integer from 0 to ${U32_MAX} (megabytes; 0 = uncapped)`,
      )
    }
    return
  }
  if (value === null || typeof value !== 'object') {
    throw new TypeError(
      `[@iso4/sandbox] ${where} must be a number of megabytes or { soft?, hard }`,
    )
  }
  if (!Number.isInteger(value.hard) || value.hard < 1 || value.hard > U32_MAX) {
    // 0 here would leave V8 unlimited, so a runaway allocation aborts the
    // whole runtime process. Uncapped is `memoryMb: 0`.
    throw new TypeError(
      `[@iso4/sandbox] ${where}.hard must be an integer from 1 to ${U32_MAX} (megabytes) — `
      + 'write memoryMb: 0 for uncapped',
    )
  }
  if (value.soft === undefined)
    return
  if (!Number.isInteger(value.soft) || value.soft < 1) {
    throw new TypeError(
      `[@iso4/sandbox] ${where}.soft must be an integer >= 1 (megabytes) — `
      + 'omit it for a hard line only',
    )
  }
  if (value.soft >= value.hard) {
    // Soft is checked at a finish, hard during allocation — at or above it,
    // soft could never fire first.
    throw new TypeError(
      `[@iso4/sandbox] ${where}.soft (${value.soft}) must be below `
      + `${where}.hard (${value.hard})`,
    )
  }
}

/**
 * Headroom above a managed cap before the terminating line — mirrors
 * `iso4_types::heap_band_mb` in the runtime, which is the source of truth (the
 * wire sends the cap, not the band; this copy only sizes host-side
 * defaults). Geometric mean of the cap and 8 MB: 8 → +8, 128 → +32.
 * @param capMb
 */
function heapBandMb(capMb: number): number {
  return capMb <= 0 ? 0 : Math.round(Math.sqrt(8 * capMb))
}

/**
 * The terminating ceiling a cap implies for a REUSED instance — the widest
 * of the two paths, so the number capacity planning reserves. A one-off's
 * ceiling is the bare cap (no band).
 * @param value a resolved `memoryMb` setting
 */
function hardCeilingMb(value: number | MemoryLimit | undefined): number | undefined {
  if (value === undefined)
    return undefined
  if (typeof value === 'number')
    return value + heapBandMb(value)
  return value.hard
}

/**
 * Split a `memoryMb` setting into the two wire fields. A plain number is
 * managed — the runtime derives the terminating line from it, so no override
 * is sent; the object form sends both explicitly, with an absent `soft`
 * carried as `0` (no retirement line).
 * @param value a resolved `memoryMb` setting
 */
function heapCapsForWire(
  value: number | MemoryLimit | undefined,
): WireHeapLimits {
  if (value === undefined)
    return {}
  if (typeof value === 'number')
    return { memoryMb: value }
  return { memoryMb: value.soft ?? 0, hardMemoryMb: value.hard }
}

/**
 * The failed result for a run shed at the host-side queue bound
 * (`maxQueuedRuns`). Nothing reached the runtime, so telemetry is genuinely
 * zero. Distinct from `ERR_CAPACITY_MEMORY` (the runtime's memory admission):
 * this wall is queue depth, that one is memory.
 * @param error the pool's refusal, carrying the bound in its message
 */
function queueFullResult(error: QueueFullError): RunFailure {
  return hostFailure({ code: 'ERR_QUEUE_FULL', name: 'Error', message: error.message })
}

/**
 * A failed result the host builds itself. It has no report of the
 * runtime it could use, so there is no telemetry to carry.
 * @param error
 */
function hostFailure(error: RunError): RunFailure {
  return {
    status: 'failed',
    ok: false,
    error,
    stdout: [],
    stderr: [],
    durationMs: 0,
    wallTimeMs: 0,
    cpuTimeMs: 0,
    bridgeCalls: [],
  }
}

/**
 * Stamp what the run waited for its slot onto its result. Absent when it
 * never queued; an aborted run reports no time of its own either.
 * @param result the run's outcome
 * @param queueWaitMs the wait the pool measured
 */
function withQueueWait<T extends RunResult | CallResult>(
  result: T,
  queueWaitMs: number | undefined,
): T {
  if (queueWaitMs !== undefined && result.status !== 'aborted')
    result.queueWaitMs = queueWaitMs
  return result
}

/**
 * How long the runs of a lost connection wait for the process's exit: a
 * dying process closes its sockets before its exit is reported.
 */
const EXIT_WAIT_MS = 500

/**
 * Tells a sandbox process that died from one that only lost a connection.
 */
class ExitWatch {
  readonly proc: ChildProcess
  /**
   * One wait per lost connection, shared by its runs.
   */
  private readonly waits = new WeakMap<object, Promise<void>>()
  private readonly pending = new Set<() => void>()
  private over = false

  constructor(proc: ChildProcess) {
    this.proc = proc
    proc.once('exit', () => this.end())
  }

  /**
   * `true` is proof, `false` only means no exit was seen.
   */
  get exited(): boolean {
    return this.proc.exitCode !== null || this.proc.signalCode !== null
  }

  /**
   * {@link exited}, after giving the exit {@link EXIT_WAIT_MS} to be reported.
   * @param connection identifies the lost connection
   */
  async exitedAfterLoss(connection: object): Promise<boolean> {
    if (this.exited || this.over)
      return this.exited
    let wait = this.waits.get(connection)
    if (wait === undefined) {
      wait = new Promise((resolve) => {
        let timer: ReturnType<typeof setTimeout> | undefined
        const settle = (): void => {
          clearTimeout(timer)
          this.pending.delete(settle)
          resolve()
        }
        timer = setTimeout(settle, EXIT_WAIT_MS)
        this.pending.add(settle)
      })
      this.waits.set(connection, wait)
    }
    await wait
    return this.exited
  }

  /**
   * End every wait now, and start no other.
   */
  end(): void {
    this.over = true
    for (const settle of this.pending)
      settle()
  }
}

/**
 * The result for a run the pool or its connection gave no answer
 * ({@link RunAttempt.lost}), or `undefined` when the error is one to throw.
 * @param error
 * @param exit
 * @param connection the connection the run was sent on, if it got that far
 * @param signals the run's abort signals
 */
async function resultForError(
  error: unknown,
  exit: ExitWatch,
  connection: object | undefined,
  signals: (AbortSignal | undefined)[],
): Promise<RunFailure | RunAborted | undefined> {
  if (error instanceof RunAbortedError)
    return abortedResult(error.reason)
  if (error instanceof QueueFullError)
    return queueFullResult(error)
  if (error instanceof ProtocolDesyncError)
    return hostFailure({ code: 'ERR_PROTOCOL_DESYNC', name: error.name, message: error.message })
  if (error instanceof ConnectionLostError || error instanceof HandshakeTimeoutError) {
    // The client answers for an abort once it has the run.
    const aborted = connection === undefined ? signals.find((signal) => signal?.aborted) : undefined
    if (aborted !== undefined)
      return abortedResult(aborted.reason)
    const crashed = error instanceof ConnectionLostError && error.givenUp
      ? exit.exited
      : await exit.exitedAfterLoss(connection ?? error)
    return hostFailure(crashed
      ? {
          code: 'ERR_CHILD_CRASHED',
          name: 'Error',
          message: `the sandbox process exited before the run finished (exit code ${exit.proc.exitCode}, signal ${exit.proc.signalCode})`,
        }
      : {
          code: 'ERR_CHILD_UNREACHABLE',
          name: 'Error',
          message: `the connection to the sandbox process failed: ${error.message}`,
        })
  }
  return undefined
}

/**
 * The longest `prepare({ id })`, in UTF-8 bytes; the runtime enforces it too.
 */
const MAX_PREFIX_ID_BYTES = 200

/**
 * Reads a run's reply where the client asks for it, and keeps the outcome
 * for the run. A value the host refuses to rebuild is no malformed reply:
 * sandbox code can forge one, and `take` throws its error.
 * @param decode
 */
function replyReader<T>(decode: (raw: Parameters<ReadResult>[0]) => T): { readResult: ReadResult, take: () => T } {
  let take!: () => T
  return {
    readResult: (raw) => {
      try {
        const value = withBodyStreamBinder((id) => raw.outStreams.attach(id), () => decode(raw))
        take = () => value
      } catch (error) {
        if (error instanceof PayloadDecodeError)
          throw error
        take = () => {
          throw error
        }
      }
    },
    take: () => take(),
  }
}

/**
 * Codes the runtime reports for a run whose options are invalid. The client
 * checks first; this catches what it cannot know, such as a prefix whose
 * cold start broke it. Runs throw these, like `prepare()`, instead of returning them.
 */
const SETUP_ERROR_CODES: ReadonlySet<SetupErrorCode> = new Set<SetupErrorCode>([
  'ERR_RESERVED_NAME',
  'ERR_UNDECLARED_BINDING',
  'ERR_FROZEN_BINDING',
  'ERR_INVALID_REBIND',
  'ERR_PREFIX_BROKEN',
])

/**
 * The error `prepare()`, `readExports()` and `run()` throw for a failure the
 * runtime reported: an `Error` carrying the runtime's `code`, `name`, `stack`.
 * @param error the reported failure
 */
function thrownRunError<C extends string>(error: Pick<RunError, 'name' | 'message' | 'stack'> & { code: C }): Error & { code: C } {
  const err = new Error(error.message) as Error & { code: C }
  err.name = error.name
  err.code = error.code
  if (error.stack)
    err.stack = error.stack
  return err
}

/**
 * The result of an aborted run. `error` always carries `ERR_ABORTED`; the
 * telemetry is zero unless the runtime answered.
 * @param reason whatever was passed to `abort(reason)`
 * @param from the runtime's `ERR_ABORTED` answer, when there was one
 */
function abortedResult(reason: unknown, from?: RunResult | CallResult): RunAborted {
  return {
    status: 'aborted',
    ok: false,
    error: { code: 'ERR_ABORTED', name: 'AbortError', message: 'run was aborted' },
    reason,
    stdout: from?.stdout ?? [],
    stderr: from?.stderr ?? [],
    durationMs: from?.durationMs ?? 0,
    wallTimeMs: from?.wallTimeMs ?? 0,
    cpuTimeMs: from?.cpuTimeMs ?? 0,
    bridgeCalls: from?.bridgeCalls ?? [],
  }
}

// ── SandboxImpl ─────────────────────────────────────────────────────────────

class SandboxImpl implements Sandbox {
  private readonly proc: ChildProcess
  private readonly exit: ExitWatch
  private readonly pool: RunPool
  /**
   * Control connection for `stats()` — outside the pool so a snapshot
   * answers even when every run slot is busy.
   */
  private readonly statsClient: RuntimeIpcClient
  private readonly socketPath: string
  /**
   * Uniform per-isolate heap cap, set once at `createSandbox` and sent in
   * the heap block of every one-off `Run` and `Precompile` unless overridden.
   * `undefined` defers to the runtime default (128 MB).
   */
  private readonly memoryMb: number | MemoryLimit | undefined
  /**
   * Last-resort cleanup registered on the host's `exit`, removed by
   * `dispose()` so a program that creates and disposes many sandboxes does not
   * accumulate listeners.
   */
  private readonly exitHook: () => void
  /**
   * Session brand key for host-type descriptors (see `web-codec.ts`) —
   * derived from the sandbox's random descriptor token, stamped onto every
   * descriptor this host emits.
   */
  private readonly brandKey: string
  /**
   * Live handles per prefix id; the runtime drops the prefix when the last
   * one is disposed. `stored`: a prepare under this hold reached the runtime.
   */
  private readonly prefixHolds = new Map<string, { holders: number, stored: boolean }>()
  /**
   * Disposes still waiting for the runtime's answer, by id; a prepare of the id waits for it.
   */
  private readonly prefixDisposes = new Map<string, Promise<void>>()
  private _alive = true
  private disposed = false

  constructor(
    proc: ChildProcess,
    pool: RunPool,
    statsClient: RuntimeIpcClient,
    socketPath: string,
    brandKey: string,
    memoryMb?: number | MemoryLimit,
  ) {
    this.proc = proc
    this.exit = new ExitWatch(proc)
    this.pool = pool
    this.statsClient = statsClient
    this.socketPath = socketPath
    this.brandKey = brandKey
    this.memoryMb = memoryMb
    proc.once('exit', () => {
      this._alive = false
    })
    // Nothing but `dispose()` stops the runtime, so a host that exits without
    // calling it leaves the process running, holding its isolate heaps and its
    // socket file with no owner. This is the backstop for forgetting: it runs
    // on a normal exit and on the way out of an uncaught exception, and both
    // steps are synchronous because nothing asynchronous runs during exit.
    //
    // It is a backstop, not a replacement. A host killed by a signal runs no
    // JavaScript at all, so the only complete answer is calling `dispose()`.
    this.exitHook = () => {
      this.proc.kill()
      try {
        rmSync(dirname(this.socketPath), { recursive: true, force: true })
      } catch {
        // already gone, or never created
      }
    }
    process.once('exit', this.exitHook)
  }

  get alive(): boolean {
    return this._alive
  }

  async run(options: RunCallOptions): Promise<CallResult>
  async run(options: RunOptions): Promise<RunResult>
  async run(options: RunOptions & Partial<RunCallOptions>): Promise<RunResult | CallResult> {
    if (options.signal?.aborted) {
      return abortedResult(options.signal.reason)
    }
    if (options.hardAbortSignal?.aborted) {
      return abortedResult(options.hardAbortSignal.reason)
    }
    validateLimits(options.limits)
    // A one-off run always gets a fresh isolate, so its own cap is legal:
    // per-run, per-prefix and the sandbox default are the three
    // granularities; only per-run-on-a-warm-instance stays impossible.
    if (typeof options.limits?.memoryMb === 'object') {
      // The soft line retires a warm instance; a one-off's isolate is
      // never reused, so it would be inert here.
      throw new TypeError(
        '[@iso4/sandbox] limits.memoryMb takes a number of megabytes — the '
        + '{ soft, hard } form belongs on createSandbox or prepare, whose '
        + 'instances are reused',
      )
    }
    validateMemoryMb(options.limits?.memoryMb, 'limits.memoryMb')
    const runMemoryMb = options.limits?.memoryMb ?? this.memoryMb
    const { defs, dispatch } = processGlobals(options.globals ?? {})
    // Drain any Request/Response body before the payload encoder, which is
    // synchronous. See materializeHostTypesInGlobals.
    await materializeHostTypesInGlobals(defs, this.brandKey)
    // Host modules cross the wire as shape data; the runtime builds them
    // natively and dispatches function-leaf calls back here by
    // (specifier, path) through `handlers`.
    const { bindings, handlers } = processImports(options.imports)
    // Call args cross as one blob holding the argument array — the same
    // host-type-aware leg as bridge responses, so a real `Request` (whose
    // body drain is async) works at any depth.
    // Per-run stream registry: bodies that outgrow the probe cross as
    // stream handles pumped under flow control instead of inline bytes.
    const streams = new StreamSourceRegistry()
    const attempt: RunAttempt = {}
    try {
      const call = options.call === undefined
        ? undefined
        : {
            exportPath: options.call.export,
            argsBlob: await serializeHostValue(options.call.args ?? [], this.brandKey, streams),
          }
      return await this.pool.withClient(async (client) => {
        // `call` present ⇒ the value blob is the function's return value;
        // absent ⇒ the exports object. Never both. A result body that
        // streamed hydrates through the run's outbound registry into
        // a real ReadableStream.
        const reply = replyReader((raw) => call === undefined
          ? decodeRunCompletionPayload(raw.result, undefined, raw.droppedCallIds).result
          : decodeRunCompletionPayload(raw.result, 'call', raw.droppedCallIds).result)
        // Every global is installed natively by the runtime, so user code
        // always starts at line 1.
        const raw = await client.runRawCode(options.code, {
          filename: options.filename,
          heap: heapCapsForWire(runMemoryMb),
          limits: wireLimits(options.limits),
          globals: defs,
          dispatch,
          imports: bindings,
          importDispatch: handlers,
          signal: options.signal,
          hardAbortSignal: options.hardAbortSignal,
          call,
          streams,
          readResult: reply.readResult,
          attempt,
        })
        const decoded = reply.take()
        if (decoded.status === 'failed' && (SETUP_ERROR_CODES as ReadonlySet<string>).has(decoded.error.code))
          throw thrownRunError({ ...decoded.error, code: decoded.error.code as string as SetupErrorCode })
        // waitUntil: the value arrived early; hand the caller the grace
        // outcome as a never-rejecting promise. A streaming-only epilogue
        // carries no waitUntil work and stays invisible.
        if (raw.epilogue !== undefined && raw.graceWork && decoded.ok)
          decoded.waitUntil = raw.epilogue.then(waitUntilResultFrom)
        // Graceful terminate: a run whose signal aborted and whose Rust
        // Result carries ERR_ABORTED is a deliberate abort, not a failure —
        // remap to `status: 'aborted'` with the abort reason, keeping the real
        // telemetry Rust reported.
        if (decoded.status === 'failed' && decoded.error.code === 'ERR_ABORTED') {
          if (options.signal?.aborted)
            return abortedResult(options.signal.reason, decoded)
          if (options.hardAbortSignal?.aborted)
            return abortedResult(options.hardAbortSignal.reason, decoded)
        }
        return withQueueWait(decoded, attempt.queueWaitMs)
      }, options.signal, options.hardAbortSignal, attempt)
    } catch (error) {
      // It looks at the signals before the release: that calls the `cancel()` of
      // streams the caller passed in, which may abort the run.
      let failed: Promise<RunFailure | RunAborted | undefined> | undefined
      try {
        if (error === attempt.lost)
          failed = resultForError(error, this.exit, attempt.client, [options.signal, options.hardAbortSignal])
      } finally {
      // Failure before or during the exchange: nothing will pump these
      // sources anymore; release them (idempotent with the client's own
      // terminal cleanup on the success paths).
        streams.releaseAll()
      }
      const result = await failed
      if (result === undefined)
        throw error
      return withQueueWait(result, attempt.queueWaitMs)
    }
  }

  /**
   * A capacity/usage snapshot from the runtime's registry merged with the
   * host pool's queue counter. See {@link Sandbox.stats}.
   */
  async stats(): Promise<SandboxStats> {
    const raw = await this.statsClient.stats()
    return {
      activeRuns: raw.oneoffRunning + raw.warmRuns,
      slotLimit: this.pool.slotLimit,
      queueDepth: this.pool.queueDepth,
      openConnections: this.pool.openConnections,
      warmInstances: raw.warmBusy + raw.warmIdle,
      idleInstances: raw.warmIdle,
      idleMemoryBytes: raw.idleMemoryBytes,
      budgetBytes: raw.warmBudgetBytes,
      rssBytes: raw.rssBytes,
      hardLineBytes: raw.hardLineBytes,
      underPressure: raw.underPressure,
      prefixes: Object.fromEntries(
        raw.prefixes.map((p) => [p.prefixId, { idle: p.idle, busy: p.busy }]),
      ),
    }
  }

  /**
   * Load a module once and read its serializable exports — the deploy path.
   * Function exports are skipped and reported; failures reject. See
   * {@link Sandbox.readExports}.
   * @param options
   */
  async readExports(options: ReadExportsOptions): Promise<ReadExportsResult> {
    const result = await this.run({
      code: options.code,
      filename: options.filename,
      limits: options.limits,
    })
    if (result.status !== 'completed')
      throw thrownRunError(result.error)
    return { exports: result.exports, skippedExports: result.skippedExports }
  }

  /**
   * @deprecated Renamed to {@link SandboxImpl.prepare}; kept as an alias.
   * @param options
   */
  async precompile<
    // eslint-disable-next-line @typescript-eslint/no-empty-object-type
    G extends HostGlobals = {},
    // eslint-disable-next-line @typescript-eslint/no-empty-object-type
    M extends Imports = {},
  >(
    options: PrecompileOptions<G, M>,
  ): Promise<Prefix<G, M>> {
    return this.prepare<G, M>(options)
  }

  /**
   * Store a prefix for repeated runs; nothing is evaluated. See
   * {@link Sandbox.prepare}.
   * @param options
   */
  async prepare<
    // eslint-disable-next-line @typescript-eslint/no-empty-object-type
    G extends HostGlobals = {},
    // eslint-disable-next-line @typescript-eslint/no-empty-object-type
    M extends Imports = {},
  >(
    options: PrecompileOptions<G, M>,
  ): Promise<Prefix<G, M>> {
    if (typeof options.code !== 'string')
      throw new TypeError(`prepare({ code }) must be a string, got ${options.code === null ? 'null' : typeof options.code}`)
    const id: unknown = options.id
    if (typeof id !== 'string')
      throw new TypeError(`prepare({ id }) must be a string, got ${id === null ? 'null' : typeof id}`)
    if (id.length === 0)
      throw new TypeError('prepare({ id }) must not be empty')
    if (!id.isWellFormed())
      throw new TypeError('prepare({ id }) must be well-formed Unicode (no lone surrogates)')
    const idBytes = Buffer.byteLength(id, 'utf8')
    if (idBytes > MAX_PREFIX_ID_BYTES)
      throw new TypeError(`prepare({ id }) must be at most ${MAX_PREFIX_ID_BYTES} UTF-8 bytes, got ${idBytes}`)
    validateMemoryMb(options.memoryMb, 'memoryMb')
    validateLimits(options.limits)
    // Per-prefix heap cap: sent once on Precompile; the runtime stores
    // it with the prefix and creates every instance serving it with it.
    const prefixMemoryMb = options.memoryMb ?? this.memoryMb
    // Throws for a malformed or reserved global name before a client is taken.
    const rawGlobals = options.globals ?? {} as G
    const { defs } = processGlobals(rawGlobals)
    const declaredGlobals = declareGlobals(rawGlobals)
    // The runtime must drop the old prefix before this Precompile reaches it.
    for (let pending = this.prefixDisposes.get(id); pending !== undefined; pending = this.prefixDisposes.get(id))
      await pending.catch(() => {})
    // Held from the request on, so a concurrent dispose of the same id cannot drop it.
    const hold = this.prefixHolds.get(id) ?? { holders: 0, stored: false }
    hold.holders++
    this.prefixHolds.set(id, hold)
    const release = async (): Promise<void> => {
      if (--hold.holders > 0)
        return
      if (this.prefixHolds.get(id) === hold)
        this.prefixHolds.delete(id)
      if (hold.stored)
        await this.dropPrefix(id)
    }
    let prefix: Prefix<G, M>
    try {
      prefix = await this.pool.withClient(async (client) => {
        await materializeHostTypesInGlobals(defs, this.brandKey)
        // The declared import shape travels as data and is stored with the
        // prefix on the Rust side — it is the runtime's reference for building
        // the modules on every run and for validating rebind attempts. The
        // handler map is kept here as the per-run dispatch defaults.
        const { bindings, handlers } = processImports(options.imports)
        // Set before sending: a lost reply must still dispose what the runtime stored.
        hold.stored = true
        const { reply, hash } = await client.precompile({
          id,
          code: options.code,
          filename: options.filename,
          heap: heapCapsForWire(prefixMemoryMb),
          globals: defs,
          imports: bindings,
        })
        const result = decodePrecompileResultPayload(reply)

        if (!result.ok)
          throw thrownRunError(result.error)

        return new PrefixImpl<G, M>(id, hash, this.pool, this.exit, release, declaredGlobals, handlers, declaredImportShape(bindings), this.brandKey, wireLimits(options.limits))
      })
    } catch (error) {
      await release().catch(() => {})
      throw error
    }
    return prefix
  }

  /**
   * Send `DisposePrefix` and wait for the answer. If the connection ended
   * first and the sandbox is still alive, send it once more and ignore how
   * that ends. Rejects only when the first request could not be sent.
   * @param id the prefix id
   */
  private async dropPrefix(id: string): Promise<void> {
    const send = (): Promise<boolean> => this.pool.withClient((client) => client.disposePrefix(id))
    const disposed = (async () => {
      if (await send() || !this._alive)
        return
      await send().catch(() => false)
    })()
    this.prefixDisposes.set(id, disposed)
    try {
      await disposed
    } finally {
      if (this.prefixDisposes.get(id) === disposed)
        this.prefixDisposes.delete(id)
    }
  }

  async dispose(): Promise<void> {
    // A dead process still leaves the hook, the connections and the socket directory.
    if (this.disposed)
      return
    this.disposed = true
    this._alive = false
    process.removeListener('exit', this.exitHook)
    this.exit.end()
    await this.pool.dispose()
    await this.statsClient.dispose()
    this.proc.kill()
    // Best-effort cleanup: the Rust process leaves the socket file on disk
    // after it exits. Remove its directory; ignore if it's already gone.
    try {
      await rm(dirname(this.socketPath), { recursive: true, force: true })
    } catch {
      // already removed or never created - that's fine
    }
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.dispose()
  }
}

// ── PrefixImpl ───────────────────────────────────────────────────────────────

// eslint-disable-next-line @typescript-eslint/no-empty-object-type
class PrefixImpl<G extends HostGlobals = {}, M extends Imports = {}>
implements Prefix<G, M> {
  readonly id: string
  /**
   * The code hash sent at `prepare()`; every run carries it.
   */
  private readonly hash: Uint8Array
  private readonly pool: RunPool
  private readonly exit: ExitWatch
  /**
   * Gives up this handle's hold on the id; the last one disposes the prefix.
   */
  private readonly release: () => Promise<void>
  /**
   * The global shape declared at `prepare()`, with the default handlers a run
   * falls back to when it does not override them (DESIGN.md §11.4).
   */
  private declaredGlobals: ReadonlyMap<string, DeclaredGlobal>
  /**
   * Host-import function-leaf handlers declared at `prepare()`, keyed by
   * `(specifier, path)`; a run's overrides apply on top.
   */
  private defaultImportHandlers: ImportHandlerMap
  /**
   * The import shape declared at `prepare()`, for client-side rebind checks.
   */
  private declaredImports: readonly ImportBindingPayload[]
  /**
   * `prepare({ limits })` snapshot: the per-run defaults, overridden field by field.
   */
  private readonly defaultLimits: ResourceLimits
  /**
   * Session brand key for host-type descriptors — see `SandboxImpl`.
   */
  private readonly brandKey: string
  private _status: PrefixStatus = 'ready'
  /**
   * The cold-start failure that broke this prefix, cached from the first
   * result or refusal that reported it; later runs throw it without a round trip.
   */
  private _error: RunError | undefined
  /**
   * This handle's calls not settled yet. `dispose()` aborts a call's
   * controller: before the send it dequeues the call, after it hard-aborts.
   */
  private readonly openCalls = new Set<{ controller: AbortController, sent: boolean }>()

  constructor(
    id: string,
    hash: Uint8Array,
    pool: RunPool,
    exit: ExitWatch,
    release: () => Promise<void>,
    declaredGlobals: ReadonlyMap<string, DeclaredGlobal>,
    defaultImportHandlers: ImportHandlerMap,
    declaredImports: readonly ImportBindingPayload[],
    brandKey: string,
    defaultLimits: ResourceLimits = {},
  ) {
    this.id = id
    this.hash = hash
    this.pool = pool
    this.exit = exit
    this.release = release
    this.declaredGlobals = declaredGlobals
    this.defaultImportHandlers = defaultImportHandlers
    this.declaredImports = declaredImports
    this.brandKey = brandKey
    this.defaultLimits = defaultLimits
  }

  get alive(): boolean {
    return this._status !== 'disposed'
  }

  get status(): PrefixStatus {
    return this._status
  }

  get error(): RunError | undefined {
    return this._error
  }

  /**
   * Remember the prefix-stage failure that broke this prefix. Disposal wins.
   * @param error the stored cold-start failure
   */
  private markBroken(error: RunError): void {
    if (this._status !== 'ready')
      return
    this._status = 'broken'
    this._error = error
  }

  /**
   * The `ERR_PREFIX_BROKEN` refusal, with the cold-start failure as `cause`.
   * @param cause the stored failure, or the one a runtime refusal carried
   */
  private brokenError(cause: RunError | undefined = this._error): Error {
    const err = setupError(
      'ERR_PREFIX_BROKEN',
      `prefix '${this.id}' is broken: its cold start failed with ${cause?.code}: ${cause?.message}`,
    )
    err.cause = cause
    return err
  }

  /**
   * The `ERR_PREFIX_DISPOSED` refusal for a call after or cut by dispose.
   */
  private disposedError(): Error {
    return setupError('ERR_PREFIX_DISPOSED', `prefix '${this.id}' has been disposed or never existed`)
  }

  /**
   * Call a function exported by this prefix's module. See {@link Prefix.call}.
   * Disposal/abort guards, bridge-global extraction and import-rebind merging
   * run first; the args are serialized only after those checks pass, so a
   * refused call never registers a stream source.
   * @param options
   */
  async call(options: PrefixCallOptions<G, M>): Promise<CallResult> {
    if (this._status === 'disposed')
      throw this.disposedError()
    if (this._status === 'broken')
      throw this.brokenError()

    if (options.signal?.aborted) {
      return abortedResult(options.signal.reason)
    }
    if (options.hardAbortSignal?.aborted) {
      return abortedResult(options.hardAbortSignal.reason)
    }
    validateLimits(options.limits)
    if (options.limits !== undefined && 'memoryMb' in options.limits) {
      throw new TypeError(
        '[@iso4/sandbox] limits.memoryMb is not a per-run option for prefix '
        + 'runs: the cap is baked into the shared warm isolates at creation '
        + '— set it per prefix via prepare({ memoryMb }), or the sandbox '
        + 'default via createSandbox({ memoryMb })',
      )
    }
    // Only bridge stubs are re-installed per run; value globals come from the prefix.
    const { defs, dispatch } = extractBridgeGlobals(
      (options.globals ?? {}) as RebindGlobals<HostGlobals>,
      this.declaredGlobals,
    )
    // Run overrides on top of the precompile handlers, checked against the declared shape.
    let merged: ReturnType<typeof mergeRebindImports>
    try {
      merged = mergeRebindImports(
        options.imports as Imports | undefined,
        this.defaultImportHandlers,
        this.declaredImports,
      )
    } catch (e) {
      if (e instanceof ImportRebindError)
        throw setupError(e.code, e.message)
      throw e
    }
    const streams = new StreamSourceRegistry()
    const attempt: RunAttempt = {}
    const open = { controller: new AbortController(), sent: false }
    this.openCalls.add(open)
    // The handle's abort acts as a second hard-abort signal for this call.
    const hardAbortSignal = options.hardAbortSignal === undefined
      ? open.controller.signal
      : AbortSignal.any([options.hardAbortSignal, open.controller.signal])
    let epilogue: Promise<unknown> | undefined
    try {
      // Same host-type-aware args leg as SandboxImpl.run — a real `Request`
      // (async body drain) works at any depth, as one blob holding the array.
      // The stream registry covers both the args and this run's bridge
      // responses.
      const call: CallPayload = {
        exportPath: options.export,
        argsBlob: await serializeHostValue(options.args ?? [], this.brandKey, streams),
      }
      return await this.pool.withClient(async (client) => {
        // Disposed while waiting for a connection: never sent.
        if (open.controller.signal.aborted)
          throw open.controller.signal.reason
        open.sent = true
        // The value blob is the function's return value. Streamed result
        // bodies hydrate through the run's outbound registry.
        const reply = replyReader((raw) => decodeRunCompletionPayload(raw.result, 'call', raw.droppedCallIds))
        const raw = await client.prefixRun({
          prefixId: this.id,
          hash: this.hash,
          limits: { ...this.defaultLimits, ...wireLimits(options.limits) },
          globals: defs,
          dispatch,
          importRebinds: merged.rebinds,
          importDispatch: merged.handlers,
          signal: options.signal,
          hardAbortSignal,
          call,
          streams,
          readResult: reply.readResult,
          attempt,
        })
        const completion = reply.take()
        const decoded = completion.result
        if (decoded.status === 'failed' && (decoded.error.code as string) === 'ERR_PREFIX_BROKEN') {
          // The runtime remembered a cold start this client did not see.
          if (completion.prefixCause !== undefined)
            this.markBroken(completion.prefixCause)
          throw this.brokenError(completion.prefixCause ?? this._error)
        }
        if (decoded.status === 'failed' && decoded.error.stage === 'prefix')
          this.markBroken(decoded.error)
        if (decoded.status === 'failed' && (SETUP_ERROR_CODES as ReadonlySet<string>).has(decoded.error.code))
          throw thrownRunError({ ...decoded.error, code: decoded.error.code as string as SetupErrorCode })
        // waitUntil — see the note in SandboxImpl.run.
        if (raw.epilogue !== undefined && raw.graceWork && decoded.ok) {
          decoded.waitUntil = raw.epilogue.then(waitUntilResultFrom)
          epilogue = raw.epilogue
        }
        // See the note in SandboxImpl.run — remap a graceful ERR_ABORTED Result
        // to `status: 'aborted'`, preserving the runtime's telemetry.
        if (decoded.status === 'failed' && decoded.error.code === 'ERR_ABORTED') {
          if (options.signal?.aborted)
            return abortedResult(options.signal.reason, decoded)
          if (hardAbortSignal.aborted)
            return abortedResult(hardAbortSignal.reason, decoded)
        }
        return withQueueWait(decoded, attempt.queueWaitMs)
      }, options.signal, hardAbortSignal, attempt)
    } catch (error) {
      // See the note in SandboxImpl.run.
      let failed: Promise<RunFailure | RunAborted | undefined> | undefined
      try {
        if (error === attempt.lost)
          failed = resultForError(error, this.exit, attempt.client, [options.signal, hardAbortSignal])
      } finally {
        streams.releaseAll()
      }
      // Disposed before the send: the same refusal as a call after dispose.
      if (!open.sent && open.controller.signal.aborted)
        throw open.controller.signal.reason
      const result = await failed
      if (result === undefined)
        throw error
      return withQueueWait(result, attempt.queueWaitMs)
    } finally {
      // A call with background work stays open, so an abort dispose can cut it.
      const close = (): boolean => this.openCalls.delete(open)
      if (epilogue === undefined)
        close()
      else
        epilogue.then(close, close)
    }
  }

  async dispose(options?: PrefixDisposeOptions): Promise<void> {
    const mode = options?.mode ?? 'graceful'
    if (mode !== 'graceful' && mode !== 'abort')
      throw new TypeError(`dispose({ mode }) must be 'graceful' or 'abort', got ${String(mode)}`)
    const first = this._status !== 'disposed'
    this._status = 'disposed'
    // Calls not sent yet always end; sent ones only in abort mode.
    for (const open of this.openCalls) {
      if (!open.sent || mode === 'abort')
        open.controller.abort(this.disposedError())
    }
    if (!first)
      return
    this.declaredGlobals = new Map()
    this.defaultImportHandlers = new Map()
    this.declaredImports = []
    // The last handle resolves once the runtime answered that the prefix is gone.
    await this.release()
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.dispose()
  }
}
