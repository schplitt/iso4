/**
 * Connection sharing:
 *
 * - `ConnectionRegistry` shares connections up to `RUNS_PER_CONNECTION`
 *   concurrent runs each, opens another lazily when all are full, and drops
 *   broken ones so the next caller opens a replacement — a transient connect
 *   failure fails one run instead of permanently costing capacity. Surplus
 *   connections are closed once idle past the TTL.
 * - `RunPool` hands each run a shared connection. It holds no gate and no
 *   queue: the runtime refuses what it cannot take.
 */

import { describe, expect, test, vi } from 'vitest'

import { ConnectionRegistry, IDLE_CONNECTION_TTL_MS, RUNS_PER_CONNECTION, RunPool } from '../src/pool'
import { RunAbortedError } from '../src/client'
import type { RuntimeIpcClient } from '../src/client'

/**
 * Minimal stand-in for a shared connection: `usable`, `load` and `quiescent`
 * are the only things the pool reads, and `dispose` the only thing it calls.
 * @param usable whether the fake reports itself as reusable
 */
function fakeClient(usable = true): RuntimeIpcClient & { usable: boolean, load: number } {
  return {
    usable,
    load: 0,
    get quiescent(): boolean {
      return this.load === 0
    },
    dispose: vi.fn(async () => {}),
  } as unknown as RuntimeIpcClient & { usable: boolean, load: number }
}

/**
 * Hold a run on the pool until `release()` is called. `started` resolves
 * once the callback is genuinely running — `withClient` awaits the
 * connection, so that is microtasks later than this call.
 * @param pool the pool to run on
 * @param onRelease ran inside the callback, after the release and before it returns
 */
function hold(pool: RunPool, onRelease?: () => void): {
  started: Promise<void>
  release: () => void
  done: Promise<void>
} {
  let release: () => void = () => {}
  let markStarted: () => void = () => {}
  const started = new Promise<void>((r) => {
    markStarted = r
  })
  const done = pool.withClient(async () => {
    markStarted()
    await new Promise<void>((r) => {
      release = r
    })
    onRelease?.()
  })
  return { started, release: () => release(), done }
}

describe('ConnectionRegistry', () => {
  test('shares one connection up to the run cap, then reports full', async () => {
    const shared = fakeClient()
    const connect = vi.fn().mockResolvedValue(shared)
    const registry = new ConnectionRegistry(connect)
    expect(registry.openConnections).toBe(0)
    expect(registry.tryAcquire()).toBeUndefined()

    await expect(registry.open()).resolves.toBe(shared)
    expect(registry.openConnections).toBe(1)

    // Below the cap the same connection serves every caller.
    for (let load = 0; load < RUNS_PER_CONNECTION; load++) {
      shared.load = load
      expect(registry.tryAcquire()).toBe(shared)
    }

    // At the cap the registry reports full — the caller opens another.
    shared.load = RUNS_PER_CONNECTION
    expect(registry.tryAcquire()).toBeUndefined()
    expect(connect).toHaveBeenCalledTimes(1)
  })

  test('counts a connect in flight, and a failed one leaves the ledger intact', async () => {
    const fresh = fakeClient()
    let settle: (c: RuntimeIpcClient) => void = () => {}
    const connect = vi.fn()
      .mockRejectedValueOnce(new Error('ECONNREFUSED'))
      .mockImplementationOnce(() => new Promise<RuntimeIpcClient>((r) => {
        settle = r
      }))
    const registry = new ConnectionRegistry(connect)

    await expect(registry.open()).rejects.toThrow(/ECONNREFUSED/)
    expect(registry.openConnections).toBe(0)

    const opening = registry.open()
    expect(registry.openConnections).toBe(1) // in flight, already visible
    settle(fresh)
    await expect(opening).resolves.toBe(fresh)
    expect(registry.openConnections).toBe(1)
  })

  test('drops a connection observed dead; the caller opens a replacement', async () => {
    const dying = fakeClient(true)
    const connect = vi.fn().mockResolvedValueOnce(dying)
    const registry = new ConnectionRegistry(connect)

    await registry.open()
    dying.usable = false

    expect(registry.tryAcquire()).toBeUndefined()
    expect(dying.dispose).toHaveBeenCalled()
    expect(registry.openConnections).toBe(0)
  })

  test('closes surplus connections idle past the TTL, and keeps one', async () => {
    vi.useFakeTimers()
    try {
      const busy = fakeClient()
      const idleA = fakeClient()
      const idleB = fakeClient()
      const registry = new ConnectionRegistry(vi.fn()
        .mockResolvedValueOnce(busy)
        .mockResolvedValueOnce(idleA)
        .mockResolvedValueOnce(idleB))
      for (let i = 0; i < 3; i++)
        await registry.open()
      expect(registry.openConnections).toBe(3)

      // Carrying a run: idleness never accrues, however long the run takes.
      busy.load = 1
      vi.advanceTimersByTime(IDLE_CONNECTION_TTL_MS * 2)
      expect(idleA.dispose).toHaveBeenCalled()
      expect(idleB.dispose).toHaveBeenCalled()
      expect(busy.dispose).not.toHaveBeenCalled()
      expect(registry.openConnections).toBe(1)

      // The last connection is kept for the process lifetime, and the sweep
      // stops with it — a steady low load never pays a reconnect.
      busy.load = 0
      vi.advanceTimersByTime(IDLE_CONNECTION_TTL_MS * 2)
      expect(busy.dispose).not.toHaveBeenCalled()
      expect(registry.tryAcquire()).toBe(busy)
      expect(vi.getTimerCount()).toBe(0)
    } finally {
      vi.useRealTimers()
    }
  })

  test('a burst opens one connection per run cap, not one per caller', async () => {
    const settle: Array<(c: RuntimeIpcClient) => void> = []
    const connect = vi.fn(() => new Promise<RuntimeIpcClient>((r) => {
      settle.push(r)
    }))
    const registry = new ConnectionRegistry(connect)

    // Every caller finds the set full (it is empty) in the same tick.
    const callers = Array.from({ length: 8 }, () => registry.openOrWait())
    expect(connect).toHaveBeenCalledTimes(Math.ceil(8 / RUNS_PER_CONNECTION))

    const opened = settle.map(() => fakeClient())
    settle.forEach((r, i) => r(opened[i]!))
    const seated = await Promise.all(callers)

    // Each connection seats its opener plus the waiters that claimed a place.
    for (const client of opened)
      expect(seated.filter((c) => c === client)).toHaveLength(RUNS_PER_CONNECTION)
  })

  test('a failed open sends the callers waiting on it back to decide', async () => {
    const fresh = fakeClient()
    const connect = vi.fn()
      .mockRejectedValueOnce(new Error('child is gone'))
      .mockResolvedValueOnce(fresh)
    const registry = new ConnectionRegistry(connect)

    const opener = registry.openOrWait()
    const waiter = registry.openOrWait()

    await expect(opener).rejects.toThrow(/child is gone/)
    // The waiter was not failed with it: nothing was in flight any more, so
    // it opened its own.
    await expect(waiter).resolves.toBe(fresh)
    expect(connect).toHaveBeenCalledTimes(2)
  })

  test('dispose releases callers waiting on an open', async () => {
    const registry = new ConnectionRegistry(vi.fn(() => new Promise<RuntimeIpcClient>(() => {})))
    const opener = registry.openOrWait()
    const waiter = registry.openOrWait()

    await registry.dispose()
    await expect(waiter).rejects.toThrow(/runtime is disposed/)
    opener.catch(() => {}) // still hanging on the connect that never settles
  })

  test('dispose closes tracked connections and refuses new callers', async () => {
    const open = fakeClient()
    const registry = new ConnectionRegistry(vi.fn().mockResolvedValue(open))
    await registry.open()

    await registry.dispose()
    expect(open.dispose).toHaveBeenCalled()
    expect(() => registry.tryAcquire()).toThrow(/runtime is disposed/)
    await expect(registry.open()).rejects.toThrow(/runtime is disposed/)
  })

  test('a connect resolving after dispose is closed, not tracked', async () => {
    let settle: (c: RuntimeIpcClient) => void = () => {}
    const late = fakeClient()
    const registry = new ConnectionRegistry(vi.fn().mockImplementation(
      () => new Promise<RuntimeIpcClient>((r) => {
        settle = r
      }),
    ))

    const opening = registry.open()
    await registry.dispose()
    settle(late)
    await expect(opening).rejects.toThrow(/runtime is disposed/)
    expect(late.dispose).toHaveBeenCalled()
  })
})

describe('RunPool', () => {
  test('runs every caller at once: no gate, no queue', async () => {
    const pool = new RunPool(async () => fakeClient())

    let peak = 0
    let open = 0
    await Promise.all(Array.from({ length: 8 }, () => pool.withClient(async () => {
      open++
      peak = Math.max(peak, open)
      await new Promise((r) => {
        setTimeout(r, 5)
      })
      open--
    })))

    expect(peak).toBe(8)
  })

  test('an already-aborted signal never takes a connection', async () => {
    const connect = vi.fn(async () => fakeClient())
    const pool = new RunPool(connect)
    const controller = new AbortController()
    controller.abort(new Error('expired before the send'))

    await expect(pool.withClient(async (c) => c, controller.signal)).rejects.toBeInstanceOf(RunAbortedError)
    await expect(pool.withClient(async (c) => c, undefined, controller.signal)).rejects.toBeInstanceOf(RunAbortedError)
    expect(connect).not.toHaveBeenCalled()
  })

  test('concurrent runs below the cap share one connection', async () => {
    // The fakes never report load, so every run packs onto the first
    // connection — multiplexing, not one socket per run.
    const connect = vi.fn(async () => fakeClient())
    const pool = new RunPool(connect)
    expect(pool.openConnections).toBe(0)

    const first = hold(pool)
    await first.started
    const second = hold(pool)
    await second.started
    expect(pool.openConnections).toBe(1)

    first.release()
    second.release()
    await first.done
    await second.done

    // Kept for the process lifetime; a later run reuses it.
    await pool.withClient(async () => {})
    expect(connect).toHaveBeenCalledTimes(1)
    expect(pool.openConnections).toBe(1)
  })

  test('a connection at the run cap sends the next run to a fresh one', async () => {
    const full = fakeClient()
    const fresh = fakeClient()
    const connect = vi.fn()
      .mockResolvedValueOnce(full)
      .mockResolvedValueOnce(fresh)
    const pool = new RunPool(connect)

    const seen: RuntimeIpcClient[] = []
    await pool.withClient(async (c) => {
      seen.push(c)
      // The first connection reports itself at the cap from now on.
      full.load = RUNS_PER_CONNECTION
    })
    await pool.withClient(async (c) => {
      seen.push(c)
    })

    expect(seen).toEqual([full, fresh])
    expect(pool.openConnections).toBe(2)
  })

  test('a connect failure fails that run only; the next opens a fresh connection', async () => {
    const fresh = fakeClient()
    const connect = vi.fn()
      .mockRejectedValueOnce(new Error('child is gone'))
      .mockResolvedValueOnce(fresh)
    const pool = new RunPool(connect)

    await expect(pool.withClient(async (c) => c)).rejects.toThrow(/child is gone/)
    await expect(pool.withClient(async (c) => c)).resolves.toBe(fresh)
  })

  test('the next caller gets a fresh connection when the previous one broke mid-run', async () => {
    const dying = fakeClient(true)
    const fresh = fakeClient()
    const connect = vi.fn()
      .mockResolvedValueOnce(dying)
      .mockResolvedValueOnce(fresh)
    const pool = new RunPool(connect)

    const held = hold(pool, () => {
      dying.usable = false
    })
    await held.started
    held.release()
    await held.done

    await expect(pool.withClient(async (c) => c)).resolves.toBe(fresh)
    expect(dying.dispose).toHaveBeenCalled()
  })

  test('dispose refuses new callers', async () => {
    const pool = new RunPool(async () => fakeClient())
    await pool.dispose()
    await expect(pool.withClient(async (c) => c)).rejects.toThrow(/runtime is disposed/)
  })
})
