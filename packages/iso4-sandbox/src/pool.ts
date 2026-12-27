/**
 * Run admission and connection sharing for the sandbox — two separate
 * concerns:
 *
 * - {@link SlotPool} caps how many runs *execute* at once
 *   (`maxConcurrentRuns`); callers beyond it queue FIFO. A slot is a pure
 *   admission ticket, held from admission until the run's Result — a run
 *   whose Result reported pending `waitUntil` work releases its slot there,
 *   and the grace work rides the connection in the background: admission
 *   caps foreground execution, not epilogues.
 * - {@link ConnectionRegistry} shares connections: frames are multiplexed by
 *   run id, so one connection carries up to {@link RUNS_PER_CONNECTION}
 *   concurrent *foreground* runs, and a new one opens only when every open
 *   connection is at the cap. The cap bounds the blast radius of a
 *   connection-level death (protocol desync, outbound stall, socket error) to
 *   that many runs. Grace-phase (`waitUntil`) runs ride along uncounted:
 *   counting them would open a connection per epilogue burst, and each
 *   connection costs two runtime threads. So a connection death truncates
 *   the epilogues riding it too — their callers already hold their values,
 *   and a connection only dies on its own with the child process, which
 *   takes every epilogue anyway. A surplus connection is closed
 *   after {@link IDLE_CONNECTION_TTL_MS} idle; one is always kept, and
 *   `dispose()` closes them all.
 *
 * {@link RunPool} composes the two: a slot plus a shared connection per run.
 * Decoupling capacity from sockets is the point — the admission number is
 * the back-pressure knob, while the connection count follows demand at
 * roughly ceil(concurrent runs / cap).
 */

import { RunAbortedError } from './client'
import type { RuntimeIpcClient } from './client'

/**
 * How many concurrent runs one connection carries before another is opened.
 * Internal for now — the default was picked by benchmark; 1 gives one run
 * per connection.
 */
export const RUNS_PER_CONNECTION = 4

/**
 * How long a connection may sit with nothing routed on it before the registry
 * closes it, returning its two runtime threads (demux + writer). One
 * connection is always kept, so a steady low load never pays a reconnect.
 */
export const IDLE_CONNECTION_TTL_MS = 30_000

/**
 * How often idleness is sampled — the reap granularity on top of the TTL.
 */
const IDLE_SWEEP_MS = 5_000

interface SlotWaiter {
  resolve: () => void
  reject: (error: Error) => void
}

/**
 * The waiter queue is at `maxQueuedRuns`: the run is shed as a failed
 * result with `error.code: 'ERR_QUEUE_FULL'` instead of growing an
 * unbounded, memory-holding queue.
 */
export class QueueFullError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'QueueFullError'
  }
}

/**
 * `work`, unless a signal fires first: then a {@link RunAbortedError}. The
 * work itself goes on.
 * @param work
 * @param signal
 * @param hardAbortSignal
 */
export function untilAborted<T>(work: Promise<T>, signal?: AbortSignal, hardAbortSignal?: AbortSignal): Promise<T> {
  const signals = [signal, hardAbortSignal].filter((one) => one !== undefined)
  if (signals.length === 0)
    return work
  return new Promise((resolve, reject) => {
    const settle = (): void => {
      for (const one of signals)
        one.removeEventListener('abort', onAbort)
    }
    function onAbort(): void {
      settle()
      reject(new RunAbortedError(signals.find((one) => one.aborted)?.reason))
    }
    for (const one of signals)
      one.addEventListener('abort', onAbort)
    work.then(resolve, reject).finally(settle)
    if (signals.some((one) => one.aborted))
      onAbort()
  })
}

export async function closeWhenQuiescent(client: RuntimeIpcClient): Promise<void> {
  while (client.usable && !client.quiescent) {
    await new Promise((resolve) => {
      setTimeout(resolve, 5)
    })
  }
  await client.dispose()
}

/**
 * How long one call waits before it is sent, over all its waits.
 */
export interface CallWait {
  /**
   * Aborted once the call must give up. The first read starts the wait.
   */
  readonly signal: AbortSignal
  /**
   * What the call fails with, once it gave up.
   */
  readonly error: Error | undefined
}

/**
 * Where {@link RunPool} gets the connection of an admitted run.
 */
export interface Connections {
  readonly openConnections: number
  /**
   * One with room, or `undefined`. Synchronous: see {@link ConnectionRegistry.tryAcquire}.
   */
  tryAcquire: () => RuntimeIpcClient | undefined
  openOrWait: (signal?: AbortSignal, hardAbortSignal?: AbortSignal) => Promise<RuntimeIpcClient>
}

/**
 * Opens a fresh connection. Supplied by `createSandbox`, which holds the socket
 * path.
 */
export type ConnectFn = () => Promise<RuntimeIpcClient>

/**
 * FIFO admission over a fixed number of run slots. Purely a counter — it
 * never touches connections.
 */
export class SlotPool {
  private capacity: number
  private readonly maxQueued: number
  private active = 0
  private readonly waiters: SlotWaiter[] = []
  private disposed = false

  constructor(capacity: number, maxQueued: number) {
    this.capacity = capacity
    this.maxQueued = maxQueued
  }

  /**
   * Runs admitted concurrently right now — `stats()` reports this as
   * `slotLimit`.
   */
  get limit(): number {
    return this.capacity
  }

  /**
   * Take the runtime's current allowance. Growing admits queued callers
   * immediately; shrinking never interrupts a run — `active` walks down to
   * the new figure as runs finish (see {@link release}).
   * @param capacity the new admission number
   */
  setCapacity(capacity: number): void {
    if (this.disposed || capacity === this.capacity || capacity < 1)
      return
    this.capacity = capacity
    while (this.active < this.capacity) {
      const next = this.waiters.shift()
      if (next === undefined)
        return
      this.active++
      next.resolve()
    }
  }

  /**
   * The next caller has to queue.
   */
  get full(): boolean {
    return this.active >= this.capacity
  }

  /**
   * Callers currently queued for a slot — `stats()` reports this as
   * `queueDepth`.
   */
  get queueDepth(): number {
    return this.waiters.length
  }

  /**
   * Take a slot, or queue FIFO until one frees. Resolves with the wait in
   * milliseconds, or `undefined` when the slot was free — the immediate
   * path never reads a clock.
   * @param signal
   *   The caller's abort signal, honoured *while queued*. Per-run
   *   `wallTimeMs` / `cpuTimeMs` cannot bound that wait: the caller is
   *   upstream of the runtime and its `Run` frame has not been sent yet.
   *   `AbortSignal.timeout()` composes as a queue-wait bound — there is no
   *   separate timeout knob.
   * @param hardAbortSignal
   *   The caller's hard-abort signal. Soft and hard only differ once a run
   *   is executing; while queued, either firing dequeues the caller the
   *   same way.
   */
  acquire(signal?: AbortSignal, hardAbortSignal?: AbortSignal): Promise<number | undefined> {
    if (this.disposed)
      return Promise.reject(new Error('runtime is disposed'))

    // A signal that fired before admission (during argument serialization,
    // say) must reject here: `addEventListener` never fires for an
    // already-aborted signal, so queueing would strand the caller until an
    // unrelated run frees a slot.
    if (signal?.aborted)
      return Promise.reject(new RunAbortedError(signal.reason))
    if (hardAbortSignal?.aborted)
      return Promise.reject(new RunAbortedError(hardAbortSignal.reason))

    if (this.active < this.capacity) {
      this.active++
      return Promise.resolve(undefined)
    }

    if (this.waiters.length >= this.maxQueued) {
      return Promise.reject(new QueueFullError(
        `run queue is full (${this.waiters.length} queued behind `
        + `${this.capacity} executing runs, maxQueuedRuns: ${this.maxQueued}); `
        + 'the sandbox is overloaded — retry later, or raise maxQueuedRuns',
      ))
    }

    const queuedAt = performance.now()
    return new Promise<number | undefined>((resolve, reject) => {
      const admit = (): void => resolve(performance.now() - queuedAt)
      const waiter: SlotWaiter = { resolve: admit, reject }
      if (signal === undefined && hardAbortSignal === undefined) {
        this.waiters.push(waiter)
        return
      }

      const dequeue = (reason: unknown): void => {
        const at = this.waiters.indexOf(waiter)
        if (at !== -1)
          this.waiters.splice(at, 1)
        settle()
        reject(new RunAbortedError(reason))
      }
      const onAbort = (): void => dequeue(signal?.reason)
      const onHardAbort = (): void => dequeue(hardAbortSignal?.reason)
      signal?.addEventListener('abort', onAbort, { once: true })
      hardAbortSignal?.addEventListener('abort', onHardAbort, { once: true })
      function settle(): void {
        signal?.removeEventListener('abort', onAbort)
        hardAbortSignal?.removeEventListener('abort', onHardAbort)
      }

      waiter.resolve = () => {
        settle()
        admit()
      }
      waiter.reject = (error) => {
        settle()
        reject(error)
      }
      this.waiters.push(waiter)
    })
  }

  /**
   * Free a slot. The longest-queued caller takes it directly; only when
   * nobody waits does the active count drop.
   *
   * Above capacity — the allowance shrank under runs already executing —
   * the slot is never handed on: `active` has to walk down to the new
   * figure, and passing it to a waiter would hold it there forever.
   */
  release(): void {
    if (this.active <= this.capacity) {
      const next = this.waiters.shift()
      if (next !== undefined) {
        next.resolve()
        return
      }
    }
    this.active--
  }

  dispose(): void {
    if (this.disposed)
      return
    this.disposed = true
    for (const { reject } of this.waiters.splice(0))
      reject(new Error('runtime disposed'))
  }
}

/**
 * One tracked connection plus when the registry last saw traffic on it — the
 * idle TTL runs from there.
 */
interface PooledConnection {
  client: RuntimeIpcClient
  busyAt: number
}

/**
 * The sandbox's open connections, shared by run id multiplexing: each
 * carries up to {@link RUNS_PER_CONNECTION} concurrent runs, one is opened
 * lazily when every open connection is at the cap, and a broken one is
 * dropped when observed so the next caller opens a replacement.
 */
export class ConnectionRegistry implements Connections {
  /**
   * Every open connection — `stats()` reports this (plus in-flight opens)
   * as `openConnections`. A connection that died stays counted until the
   * next `tryAcquire()` observes and drops it — the number is the
   * registry's ledger, not a per-read socket probe.
   */
  private readonly connections: PooledConnection[] = []
  private sweepTimer: ReturnType<typeof setInterval> | undefined
  /**
   * Connects in flight — counted in the ledger so a burst of opens is
   * visible, not a blind spot.
   */
  private opening = 0
  /**
   * Callers parked on the opens in flight, each holding a claim on a place
   * of the connection that settles first. Settled with `undefined` when that
   * open failed, which sends the caller back to {@link openOrWait}'s
   * decision.
   */
  private readonly waiters: Array<(client: RuntimeIpcClient | undefined) => void> = []
  private readonly connect: ConnectFn
  private disposed = false

  constructor(connect: ConnectFn) {
    this.connect = connect
  }

  get openConnections(): number {
    return this.connections.length + this.opening
  }

  /**
   * A usable connection below the per-connection run cap, or `undefined`
   * when every one is full (the caller opens a fresh one via {@link open}).
   *
   * Synchronous on purpose: the caller starts its run in the same tick, and
   * run registration in the client is synchronous from that call — so the
   * load this observed cannot go stale under it, and the cap is exact
   * rather than best-effort. First-fit keeps packing deterministic:
   * connection count settles at ceil(active runs / cap). A connection that
   * died is dropped here, not handed out.
   */
  tryAcquire(): RuntimeIpcClient | undefined {
    if (this.disposed)
      throw new Error('runtime is disposed')
    for (let i = 0; i < this.connections.length; i++) {
      const entry = this.connections[i]!
      if (!entry.client.usable) {
        entry.client.dispose().catch(() => {})
        this.connections.splice(i, 1)
        i--
        continue
      }
      if (entry.client.load < RUNS_PER_CONNECTION) {
        entry.busyAt = Date.now()
        return entry.client
      }
    }
    return undefined
  }

  /**
   * Close connections that have carried nothing for {@link
   * IDLE_CONNECTION_TTL_MS}, newest first (first-fit packs onto the oldest),
   * keeping one. The sweep only runs while there is a surplus to reap.
   */
  private sweep(): void {
    const now = Date.now()
    for (let i = this.connections.length - 1; i >= 0 && this.connections.length > 1; i--) {
      const entry = this.connections[i]!
      if (!entry.client.quiescent) {
        entry.busyAt = now
        continue
      }
      if (now - entry.busyAt < IDLE_CONNECTION_TTL_MS)
        continue
      this.connections.splice(i, 1)
      entry.client.dispose().catch(() => {})
    }
    if (this.connections.length <= 1)
      this.stopSweep()
  }

  private startSweep(): void {
    if (this.sweepTimer !== undefined || this.connections.length <= 1)
      return
    this.sweepTimer = setInterval(() => this.sweep(), IDLE_SWEEP_MS)
    // The sweep alone must never keep the host's event loop alive.
    this.sweepTimer.unref?.()
  }

  private stopSweep(): void {
    if (this.sweepTimer === undefined)
      return
    clearInterval(this.sweepTimer)
    this.sweepTimer = undefined
  }

  /**
   * A place on a connection for a caller {@link tryAcquire} turned away:
   * open one, or wait for an open already in flight when it still has room.
   *
   * A fresh connection seats {@link RUNS_PER_CONNECTION} runs, one of them
   * the caller that opened it, so the opens in flight promise
   * `opening * (RUNS_PER_CONNECTION - 1)` places to waiters. Deciding and
   * taking a place are synchronous with `opening++`, so callers arriving in
   * one tick see each other's claims: a burst of N opens ceil(N / cap)
   * connections rather than N. Single-flighting them onto one connection
   * instead would be wrong — it cannot seat them.
   */
  async openOrWait(): Promise<RuntimeIpcClient> {
    for (;;) {
      if (this.disposed)
        throw new Error('runtime is disposed')
      if (this.opening * (RUNS_PER_CONNECTION - 1) - this.waiters.length < 1)
        return this.open()
      const client = await new Promise<RuntimeIpcClient | undefined>((resolve) => {
        this.waiters.push(resolve)
      })
      if (client !== undefined)
        return client
    }
  }

  /**
   * Open a fresh connection and add it to the shared set, seating the
   * waiters that claimed a place on it. A failed connect fails this caller's
   * run, leaves the ledger untouched and sends its waiters back to decide.
   */
  async open(): Promise<RuntimeIpcClient> {
    if (this.disposed)
      throw new Error('runtime is disposed')
    this.opening++
    let opened: RuntimeIpcClient | undefined
    try {
      const client = await this.connect().catch((error: unknown) => {
        // dispose() ends the process, which can fail the connect first.
        throw this.disposed ? new Error('runtime is disposed', { cause: error }) : error
      })
      if (this.disposed) {
        client.dispose().catch(() => {})
        throw new Error('runtime is disposed')
      }
      this.connections.push({ client, busyAt: Date.now() })
      this.startSweep()
      opened = client
      return client
    } finally {
      this.opening--
      // At most the places this connection has: the seated callers register
      // their runs later, so nothing else counts them yet.
      for (const settle of this.waiters.splice(0, RUNS_PER_CONNECTION - 1))
        settle(opened)
    }
  }

  /**
   * Hand out nothing more. Open connections stay: a dead process may have
   * left answers in them, and their other end is closed already.
   */
  retire(): void {
    this.disposed = true
    this.stopSweep()
    for (const settle of this.waiters.splice(0))
      settle(undefined)
  }

  /**
   * {@link retire}, and close each connection once nothing is on it.
   */
  async leave(): Promise<void> {
    this.retire()
    await Promise.all(this.connections.splice(0).map(({ client }) => closeWhenQuiescent(client)))
  }

  async dispose(): Promise<void> {
    if (this.disposed)
      return
    this.retire()
    // Abrupt by design: the sandbox kills the child right after, so there
    // is nothing to drain for.
    await Promise.all(this.connections.splice(0).map(({ client }) => client.dispose()))
  }
}

/**
 * What `createSandbox` hands to `SandboxImpl`: slot admission composed with
 * connection sharing, exposed through the same borrow-run shape as before.
 */
export class RunPool {
  private readonly slots: SlotPool
  private readonly connections: Connections

  /**
   * @param maxConcurrentRuns
   * @param maxQueuedRuns
   * @param connections of the process the runs go to; not ended here
   */
  constructor(maxConcurrentRuns: number, maxQueuedRuns: number, connections: Connections) {
    this.slots = new SlotPool(maxConcurrentRuns, maxQueuedRuns)
    this.connections = connections
  }

  get queueDepth(): number {
    return this.slots.queueDepth
  }

  get slotLimit(): number {
    return this.slots.limit
  }

  get openConnections(): number {
    return this.connections.openConnections
  }

  /**
   * Adopt the runtime's concurrency allowance. Ignored by `createSandbox`
   * when `maxConcurrentRuns` pinned the number.
   * @param allowance runs the runtime grants; `0` = no opinion yet
   */
  setSlotLimit(allowance: number): void {
    if (allowance > 0)
      this.slots.setCapacity(allowance)
  }

  /**
   * Take a run slot (queueing FIFO when `maxConcurrentRuns` are executing),
   * pick a shared connection, run `fn`, then release the slot when `fn`
   * settles — which is at the run's Result. A run that ended with pending
   * `waitUntil` work holds no slot during its grace phase: the grace frames
   * ride the shared connection, routed by run id, until its RunComplete.
   * @param fn ran with the shared connection and how long the slot was
   * waited for — `undefined` when one was free
   * @param signal the caller's abort signal, honoured while queued
   * @param hardAbortSignal the caller's hard-abort signal — while queued it
   * dequeues exactly like `signal`
   * @param before
   * what the connection's process still needs before `fn`, if anything. The
   * connection is chosen anew after it: other runs took places meanwhile
   * @param wait the call's, if its wait has an end; `fn` is past it
   */
  async withClient<T>(
    fn: (client: RuntimeIpcClient, queueWaitMs: number | undefined) => Promise<T>,
    signal?: AbortSignal,
    hardAbortSignal?: AbortSignal,
    before?: (client: RuntimeIpcClient) => Promise<void> | undefined,
    wait?: CallWait,
  ): Promise<T> {
    // Made only for a call that has to wait.
    let either: AbortSignal | undefined
    const hardAbortOrGiveUp = (): AbortSignal | undefined => {
      either ??= wait === undefined || hardAbortSignal === undefined
        ? wait?.signal ?? hardAbortSignal
        : AbortSignal.any([hardAbortSignal, wait.signal])
      return either
    }

    let client: RuntimeIpcClient
    let queueWaitMs: number | undefined
    let admitted = false
    try {
      queueWaitMs = await this.slots.acquire(signal, this.slots.full ? hardAbortOrGiveUp() : hardAbortSignal)
      admitted = true
      for (;;) {
        client = this.connections.tryAcquire() ?? await this.connections.openOrWait(signal, hardAbortOrGiveUp())
        // It can give up between the end of a wait and this line.
        if (wait?.error !== undefined)
          throw wait.error
        const pending = before?.(client)
        if (pending === undefined)
          break
        await untilAborted(pending, signal, hardAbortOrGiveUp())
      }
    } catch (error) {
      if (admitted)
        this.slots.release()
      const gaveUp = wait?.error !== undefined && error instanceof RunAbortedError && error.reason === wait.error
      throw gaveUp ? wait.error : error
    }

    try {
      return await fn(client, queueWaitMs)
    } finally {
      this.slots.release()
    }
  }

  /**
   * Refuses every run that waits for a slot, and every later one.
   */
  dispose(): void {
    this.slots.dispose()
  }
}
