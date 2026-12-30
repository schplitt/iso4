/**
 * Run admission and connection sharing, as two separate concerns:
 *
 * - `SlotPool` caps runs executing at once and queues the rest FIFO —
 *   capacity is an admission number, never a set of objects. The slot frees
 *   at the run's Result; waitUntil grace work holds none.
 * - `ConnectionRegistry` shares connections up to `RUNS_PER_CONNECTION`
 *   concurrent runs each, opens another lazily when all are full, and drops
 *   broken ones so the next caller opens a replacement — a transient connect
 *   failure fails one run instead of permanently costing capacity. Surplus
 *   connections are closed once idle past the TTL.
 * - `RunPool` composes them: a slot plus a shared connection per run.
 */

import { describe, expect, test, vi } from 'vitest'

import { ConnectionRegistry, IDLE_CONNECTION_TTL_MS, QueueFullError, RUNS_PER_CONNECTION, RunPool, SlotPool } from '../src/pool'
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
 * Hold one of the pool's run slots until `release()` is called. `started`
 * resolves once the callback is genuinely running — `withClient` awaits the
 * slot and the connection, so that is microtasks later than this call.
 * @param pool the pool to hold a slot of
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

describe('SlotPool admission', () => {
  test('admits up to capacity and queues the rest FIFO', async () => {
    const slots = new SlotPool(2, 1000)
    await slots.acquire()
    await slots.acquire()
    expect(slots.queueDepth).toBe(0)

    const order: number[] = []
    const third = slots.acquire().then(() => order.push(3))
    const fourth = slots.acquire().then(() => order.push(4))
    expect(slots.queueDepth).toBe(2)

    slots.release()
    await third
    slots.release()
    await fourth
    // FIFO: the longest-queued caller got the first freed slot.
    expect(order).toEqual([3, 4])
    expect(slots.queueDepth).toBe(0)
  })

  test('reports the wait to a caller that queued, nothing to one that did not', async () => {
    const slots = new SlotPool(1, 1000)
    // A free slot is handed over without reading a clock.
    await expect(slots.acquire()).resolves.toBeUndefined()

    const queued = slots.acquire()
    await new Promise((resolve) => {
      setTimeout(resolve, 20)
    })
    slots.release()

    const waited = await queued
    expect(waited).toBeGreaterThanOrEqual(15)
  })

  test('an already-aborted signal is rejected before admission or queueing', async () => {
    // `addEventListener` never fires for a signal that already aborted, so
    // without the entry check a pre-aborted caller (its AbortSignal.timeout
    // expired during argument serialization, say) would sit queued until an
    // unrelated run freed a slot.
    const slots = new SlotPool(1, 1000)
    const controller = new AbortController()
    controller.abort(new Error('expired before admission'))

    // Rejected even though capacity is free — the run must not be admitted.
    await expect(slots.acquire(controller.signal)).rejects.toBeInstanceOf(RunAbortedError)

    // The free slot was not consumed by the rejected caller.
    await expect(slots.acquire()).resolves.toBeUndefined()
  })

  test('a queued caller is released by its AbortSignal', async () => {
    const slots = new SlotPool(1, 1000)
    await slots.acquire()
    const controller = new AbortController()

    const queued = slots.acquire(controller.signal)
    controller.abort(new Error('caller went away'))

    await expect(queued).rejects.toBeInstanceOf(RunAbortedError)
  })

  test('an aborted waiter leaves the queue, so the slot goes to the next caller', async () => {
    const slots = new SlotPool(1, 1000)
    await slots.acquire()
    const controller = new AbortController()

    const abandoned = slots.acquire(controller.signal)
    const waiting = slots.acquire()

    controller.abort()
    await expect(abandoned).rejects.toBeInstanceOf(RunAbortedError)

    slots.release()
    // Admitted from the queue, so it resolves with its wait, not `undefined`.
    await expect(waiting).resolves.toBeTypeOf('number')
  })

  test('queueDepth counts only callers still waiting', async () => {
    const slots = new SlotPool(1, 1000)
    await slots.acquire()
    const controller = new AbortController()

    const queued = slots.acquire(controller.signal)
    expect(slots.queueDepth).toBe(1)

    controller.abort()
    await expect(queued).rejects.toBeInstanceOf(RunAbortedError)
    expect(slots.queueDepth).toBe(0)
  })

  test('dispose rejects queued callers and refuses new ones', async () => {
    const slots = new SlotPool(1, 1000)
    await slots.acquire()
    const queued = slots.acquire()

    slots.dispose()
    await expect(queued).rejects.toThrow(/runtime disposed/)
    await expect(slots.acquire()).rejects.toThrow(/runtime is disposed/)
  })

  test('sheds callers past the queue bound with a QueueFullError', async () => {
    const slots = new SlotPool(1, 2)
    await slots.acquire()
    const q1 = slots.acquire()
    const q2 = slots.acquire()
    expect(slots.queueDepth).toBe(2)

    // The bound: the third waiter is shed immediately, queue untouched.
    await expect(slots.acquire()).rejects.toBeInstanceOf(QueueFullError)
    await expect(slots.acquire()).rejects.toThrow(/maxQueuedRuns: 2/)
    expect(slots.queueDepth).toBe(2)

    // Shedding is depth-based, not permanent: a freed slot drains the
    // queue and admission resumes.
    slots.release()
    await q1
    expect(slots.queueDepth).toBe(1)
    const q3 = slots.acquire()
    expect(slots.queueDepth).toBe(2)
    slots.release()
    await q2
    slots.release()
    await q3
  })

  test('a zero queue bound fails every caller past the slots immediately', async () => {
    const slots = new SlotPool(1, 0)
    await slots.acquire()
    await expect(slots.acquire()).rejects.toBeInstanceOf(QueueFullError)
    slots.release()
    await slots.acquire() // free slot: admitted without queueing
  })

  test('growing the capacity admits queued callers at once', async () => {
    const slots = new SlotPool(1, 10)
    await slots.acquire()
    let second = false
    const queued = slots.acquire().then(() => {
      second = true
    })
    await Promise.resolve()
    expect(second).toBe(false)

    slots.setCapacity(3)
    await queued
    expect(second).toBe(true)
    expect(slots.limit).toBe(3)
    // The third slot the new capacity opened is genuinely free.
    await slots.acquire()
  })

  test('shrinking never interrupts a run: the count walks down as they finish', async () => {
    const slots = new SlotPool(4, 10)
    for (let i = 0; i < 4; i++)
      await slots.acquire()

    let admitted = false
    const queued = slots.acquire().then(() => {
      admitted = true
    })
    slots.setCapacity(2)

    // Two completions only bring the four in flight down to the new number;
    // neither may be handed to the caller waiting behind them.
    slots.release()
    slots.release()
    await Promise.resolve()
    expect(admitted).toBe(false)

    // The third frees a slot under the new capacity.
    slots.release()
    await queued
    expect(admitted).toBe(true)
  })

  test('a capacity below one is ignored rather than deadlocking the pool', async () => {
    const slots = new SlotPool(2, 10)
    slots.setCapacity(0)
    expect(slots.limit).toBe(2)
    await slots.acquire()
  })
})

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

describe('RunPool composition', () => {
  test('never runs more than the slot capacity, even when acquires race', async () => {
    const pool = new RunPool(2, 1000, async () => fakeClient())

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

    expect(peak).toBeLessThanOrEqual(2)
  })

  test('hands the run its queue wait, undefined when it never queued', async () => {
    const pool = new RunPool(1, 1000, async () => fakeClient())
    const seen: Array<number | undefined> = []

    const first = pool.withClient(async (_client, queueWaitMs) => {
      seen.push(queueWaitMs)
      await new Promise((r) => {
        setTimeout(r, 20)
      })
    })
    const second = pool.withClient(async (_client, queueWaitMs) => {
      seen.push(queueWaitMs)
    })
    await Promise.all([first, second])

    expect(seen[0]).toBeUndefined()
    expect(seen[1]).toBeGreaterThanOrEqual(15)
  })

  test('an aborted run keeps its slot until the runtime has answered it', async () => {
    const pool = new RunPool(1, 1000, async () => fakeClient())
    let answer!: () => void
    const answered = new Promise<void>((resolve) => {
      answer = resolve
    })
    await expect(pool.withClient(async () => {
      throw new RunAbortedError('why', answered)
    })).rejects.toThrow(RunAbortedError)
    const next = [hold(pool), hold(pool)]
    const { slots } = pool as unknown as { slots: SlotPool }
    expect(slots.queueDepth).toBe(2)
    answer()
    // One place comes back, not two.
    await next[0]!.started
    expect(slots.queueDepth).toBe(1)
    next[0]!.release()
    await next[1]!.started
    expect(slots.queueDepth).toBe(0)
    next[1]!.release()
    await Promise.all(next.map((one) => one.done))
  })

  test('concurrent runs below the cap share one connection', async () => {
    // The fakes never report load, so every run packs onto the first
    // connection — multiplexing, not one socket per run.
    const connect = vi.fn(async () => fakeClient())
    const pool = new RunPool(2, 1000, connect)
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
    const pool = new RunPool(8, 1000, connect)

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

  test('a connect failure fails that run and frees its slot for the next', async () => {
    const fresh = fakeClient()
    const connect = vi.fn()
      .mockRejectedValueOnce(new Error('child is gone'))
      .mockResolvedValueOnce(fresh)
    const pool = new RunPool(1, 1000, connect)

    await expect(pool.withClient(async (c) => c)).rejects.toThrow(/child is gone/)
    // The slot was given back, so the next call is not stuck behind the failure.
    await expect(pool.withClient(async (c) => c)).resolves.toBe(fresh)
  })

  test('a queued caller gets a fresh connection when the previous one broke mid-run', async () => {
    const dying = fakeClient(true)
    const fresh = fakeClient()
    const connect = vi.fn()
      .mockResolvedValueOnce(dying)
      .mockResolvedValueOnce(fresh)
    const pool = new RunPool(1, 1000, connect)

    const held = hold(pool, () => {
      dying.usable = false
    })
    await held.started

    const queued = pool.withClient(async (c) => c)
    expect(pool.queueDepth).toBe(1)

    held.release()
    await held.done
    await expect(queued).resolves.toBe(fresh)
    expect(dying.dispose).toHaveBeenCalled()
  })

  test('the slot frees at the Result: grace-phase work admits the next caller', async () => {
    // A run whose Result reported pending waitUntil work settles its caller
    // (fn returns) while the run keeps going runtime-side. The slot must
    // free right there — admission caps foreground execution, and the grace
    // frames ride the shared connection without holding capacity.
    const client = fakeClient()
    const pool = new RunPool(1, 1000, vi.fn().mockResolvedValue(client))

    // Simulate the grace phase: the run is still routed on the connection
    // after its caller resolved.
    await pool.withClient(async () => {
      client.load = 1
    })
    const queued = pool.withClient(async (c) => c)
    await expect(queued).resolves.toBe(client)
    expect(pool.queueDepth).toBe(0)
  })

  test('dispose rejects queued callers', async () => {
    const pool = new RunPool(1, 1000, async () => fakeClient())
    const held = hold(pool)
    await held.started
    const queued = pool.withClient(async (c) => c)

    const disposed = pool.dispose()
    await expect(queued).rejects.toThrow(/runtime disposed/)

    held.release()
    await held.done
    await disposed
  })
})
