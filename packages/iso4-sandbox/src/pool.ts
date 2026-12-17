/**
 * Connection sharing for the sandbox. Admission is the runtime's: it refuses
 * a run it cannot take (`ERR_CAPACITY_CPU`, `ERR_CAPACITY_MEMORY`), so the
 * host holds no gate and no queue.
 *
 * {@link ConnectionRegistry} shares connections: frames are multiplexed by
 * run id, so one connection carries up to {@link RUNS_PER_CONNECTION}
 * concurrent *foreground* runs, and a new one opens only when every open
 * connection is at the cap. The cap bounds the blast radius of a
 * connection-level death (protocol desync, outbound stall, socket error) to
 * that many runs. Grace-phase (`waitUntil`) runs ride along uncounted:
 * counting them would open a connection per epilogue burst, and each
 * connection costs two runtime threads. A surplus connection is closed
 * after {@link IDLE_CONNECTION_TTL_MS} idle; one is always kept, and
 * `dispose()` closes them all.
 */

import { RunAbortedError } from './client'
import type { RuntimeIpcClient } from './client'

/**
 * How many concurrent runs one connection carries before another is opened.
 * Internal for now — the #127 bench matrix picks the shipped default; 1
 * reproduces the pre-multiplexing one-run-per-connection topology exactly.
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

/**
 * Opens a fresh connection. Supplied by `createSandbox`, which holds the socket
 * path.
 */
export type ConnectFn = () => Promise<RuntimeIpcClient>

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
export class ConnectionRegistry {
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
      const client = await this.connect()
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

  async dispose(): Promise<void> {
    if (this.disposed)
      return
    this.disposed = true
    this.stopSweep()
    for (const settle of this.waiters.splice(0))
      settle(undefined)
    // Abrupt by design: the sandbox kills the child right after, so there
    // is nothing to drain for.
    await Promise.all(this.connections.splice(0).map(({ client }) => client.dispose()))
  }
}

/**
 * What `createSandbox` hands to `SandboxImpl`: a shared connection per run.
 */
export class RunPool {
  private readonly connections: ConnectionRegistry

  constructor(connect: ConnectFn) {
    this.connections = new ConnectionRegistry(connect)
  }

  get openConnections(): number {
    return this.connections.openConnections
  }

  /**
   * Pick a shared connection and run `fn` on it.
   * @param fn ran with the shared connection
   * @param signal the caller's abort signal; already aborted = never sent
   * @param hardAbortSignal the caller's hard-abort signal, same as `signal` here
   */
  async withClient<T>(
    fn: (client: RuntimeIpcClient) => Promise<T>,
    signal?: AbortSignal,
    hardAbortSignal?: AbortSignal,
  ): Promise<T> {
    // A signal that fired before the send (during argument serialization,
    // say) must not start the run.
    if (signal?.aborted)
      throw new RunAbortedError(signal.reason)
    if (hardAbortSignal?.aborted)
      throw new RunAbortedError(hardAbortSignal.reason)
    const client = this.connections.tryAcquire() ?? await this.connections.openOrWait()
    return fn(client)
  }

  async dispose(): Promise<void> {
    await this.connections.dispose()
  }
}
