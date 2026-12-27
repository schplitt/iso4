/**
 * How long a call waits for the next process while repeated crashes hold it up:
 * the keeper, the run pool and the sandbox on a clock of the test, without a
 * process.
 */

import { Buffer } from 'node:buffer'
import { getEventListeners } from 'node:events'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import { RuntimeIpcClient } from '../src/client.js'
import { createSandbox } from '../src/index.js'
import type { SupervisorEvent } from '../src/ipc.js'
import { QueueFullError, RunPool } from '../src/pool.js'
import { ProcessKeeper } from '../src/process-keeper.js'
import type { StartOptions, SupervisionListener } from '../src/supervisor.js'

const supervisor = vi.hoisted(() => ({
  tell: (_event: unknown): void => {},
  fail: (_error: Error, _final: boolean): void => {},
  /**
   * Another object is another directory.
   */
  dir: { at: (name: string) => name },
}))

vi.mock('../src/binary.js', () => ({
  resolveRuntimeBinary: () => '/none',
  resolveSupervisorBinary: () => '/none',
}))

vi.mock('../src/supervisor.js', async (original) => ({
  ...await original<typeof import('../src/supervisor.js')>(),
  Supervision: class {
    readonly secret = new Uint8Array(16)
    readonly running = { warmBudgetBytes: 2 ** 30, hostReserveBytes: 0 }

    constructor(_options: unknown, _share: boolean, listener: SupervisionListener) {
      supervisor.tell = listener.onEvent as (event: unknown) => void
      supervisor.fail = listener.onFailure
    }

    get dir(): unknown {
      return supervisor.dir
    }

    async start(): Promise<void> {
      supervisor.tell(ready(1n))
    }

    async stop(): Promise<void> {}
  },
}))

beforeEach(() => {
  vi.useFakeTimers()
})

afterEach(() => {
  vi.useRealTimers()
  vi.restoreAllMocks()
})

function ready(id: bigint): SupervisorEvent {
  return { type: 'ready', id, pid: Number(id), socket: `${id}/sock` }
}

function crashed(id: bigint, retryMs: number): SupervisorEvent {
  return { type: 'gone', id, wasReady: true, otherVersion: false, noMemory: false, containerFull: false, retryMs, text: 'signal: 9 (SIGKILL)' }
}

interface Setup {
  keeper: ProcessKeeper
  pool: RunPool
  /**
   * `work` is what it does once sent.
   */
  call: (name: string, signal?: AbortSignal, work?: Promise<void>) => Promise<string>
  sent: string[]
}

function setup(slots = 8): Setup {
  const connect = async (): Promise<RuntimeIpcClient> =>
    ({ usable: true, load: 0, quiescent: true, dispose: async () => {} }) as unknown as RuntimeIpcClient
  const keeper = new ProcessKeeper({} as StartOptions, false, connect, () => {})
  const pool = new RunPool(slots, 8, keeper)
  const sent: string[] = []
  const call = (name: string, signal?: AbortSignal, work?: Promise<void>): Promise<string> => {
    const result = keeper.withCallWait((wait) => pool.withClient(async () => {
      sent.push(name)
      await work
      return name
    }, signal, undefined, undefined, wait))
    // Looked at later.
    result.catch(() => {})
    return result
  }
  supervisor.tell(ready(1n))
  return { keeper, pool, call, sent }
}

const UNREACHABLE = {
  code: 'ERR_CHILD_UNREACHABLE',
  reason: 'the V8 process cannot be started: signal: 9 (SIGKILL)',
}

/**
 * Lets `ms` pass; returns whether the call is still waiting.
 * @param result
 * @param ms
 */
async function waitsFor(result: Promise<unknown>, ms: number): Promise<boolean> {
  let over = false
  result.then(() => (over = true), () => (over = true))
  await vi.advanceTimersByTimeAsync(ms)
  return !over
}

test('a call goes on if the next process comes within 10 s', async () => {
  const { call, sent } = setup()
  supervisor.tell(crashed(1n, 30_000))
  const waiting = call('a')
  expect(await waitsFor(waiting, 9_999)).toBe(true)
  supervisor.tell(ready(2n))
  expect(await waiting).toBe('a')
  expect(sent).toEqual(['a'])
  expect(vi.getTimerCount()).toBe(0)
})

test('after 10 s of its own a call fails, and is not sent later', async () => {
  const { call, sent } = setup()
  supervisor.tell(crashed(1n, 30_000))
  const first = call('first')
  expect(await waitsFor(first, 4_000)).toBe(true)
  const second = call('second')
  expect(await waitsFor(first, 5_999)).toBe(true)
  expect(await waitsFor(first, 1)).toBe(false)
  await expect(first).rejects.toMatchObject(UNREACHABLE)
  expect(await waitsFor(second, 3_999)).toBe(true)
  supervisor.tell(ready(2n))
  expect(await second).toBe('second')
  await vi.advanceTimersByTimeAsync(60_000)
  expect(sent).toEqual(['second'])
})

test('the time in the queue behind calls that wait counts', async () => {
  const { call, sent } = setup(1)
  supervisor.tell(crashed(1n, 30_000))
  const [first, queued] = [call('first'), call('queued')]
  expect(await waitsFor(queued, 9_999)).toBe(true)
  expect(await waitsFor(queued, 1)).toBe(false)
  await expect(first).rejects.toMatchObject(UNREACHABLE)
  await expect(queued).rejects.toMatchObject(UNREACHABLE)
  expect(sent).toEqual([])
})

/**
 * Takes the one slot, and keeps it until `free` is called.
 * @param pool
 */
async function takeSlot(pool: RunPool): Promise<() => void> {
  const work = Promise.withResolvers<void>()
  pool.withClient(() => work.promise).catch(() => {})
  await vi.advanceTimersByTimeAsync(0)
  return work.resolve
}

test('a queued call fails after its 10 s though no slot gets free', async () => {
  const { pool, call, sent } = setup(1)
  const free = await takeSlot(pool)
  const signal = new AbortController().signal
  supervisor.tell(crashed(1n, 30_000))
  const queued = call('queued', signal)
  expect(await waitsFor(queued, 9_999)).toBe(true)
  expect(await waitsFor(queued, 1)).toBe(false)
  await expect(queued).rejects.toMatchObject(UNREACHABLE)
  expect(pool.queueDepth).toBe(0)
  expect(getEventListeners(signal, 'abort')).toEqual([])
  // Its place is not lost: the next one gets the slot.
  supervisor.tell(ready(2n))
  const next = call('next')
  free()
  expect(await next).toBe('next')
  expect(sent).toEqual(['next'])
  expect(vi.getTimerCount()).toBe(0)
})

test('a queued call is not sent to a process that comes after its 10 s, though the timer is late', async () => {
  const { pool, call, sent } = setup(1)
  const free = await takeSlot(pool)
  supervisor.tell(crashed(1n, 30_000))
  const queued = call('queued')
  await vi.advanceTimersByTimeAsync(0)
  const now = performance.now()
  vi.spyOn(performance, 'now').mockReturnValue(now + 10_001)
  supervisor.tell(ready(2n))
  free()
  await expect(queued).rejects.toMatchObject(UNREACHABLE)
  expect(sent).toEqual([])
})

test('a queued call keeps its first 10 s across the next process and its crash', async () => {
  const { pool, call, sent } = setup(1)
  await takeSlot(pool)
  const queued = call('queued')
  // Only the wait for a slot so far.
  expect(await waitsFor(queued, 60_000)).toBe(true)
  supervisor.tell(crashed(1n, 250))
  expect(await waitsFor(queued, 6_000)).toBe(true)
  supervisor.tell(ready(2n))
  expect(await waitsFor(queued, 1_000)).toBe(true)
  supervisor.tell(crashed(2n, 500))
  expect(await waitsFor(queued, 2_999)).toBe(true)
  expect(await waitsFor(queued, 1)).toBe(false)
  await expect(queued).rejects.toMatchObject(UNREACHABLE)
  expect(sent).toEqual([])
})

test('with a process there in time a queued call waits for its turn as ever', async () => {
  const { pool, call, sent } = setup(1)
  const free = await takeSlot(pool)
  supervisor.tell(crashed(1n, 250))
  const [queued, unlucky] = [call('queued'), call('unlucky')]
  expect(await waitsFor(queued, 250)).toBe(true)
  supervisor.tell(ready(2n))
  expect(vi.getTimerCount()).toBe(0)
  expect(await waitsFor(queued, 60_000)).toBe(true)
  free()
  expect(await queued).toBe('queued')
  expect(await unlucky).toBe('unlucky')
  // Its 10 s are over: another crash ends the wait of a call at once.
  await takeSlot(pool)
  supervisor.tell(crashed(2n, 500))
  const late = call('late')
  expect(await waitsFor(late, 500)).toBe(true)
  supervisor.tell(ready(3n))
  expect(await waitsFor(late, 60_000)).toBe(true)
  supervisor.tell(crashed(3n, 1_000))
  await expect(late).rejects.toMatchObject(UNREACHABLE)
  expect(sent).toEqual(['queued', 'unlucky'])
})

/**
 * A queued call whose 10 s ended while it waited for its turn on process 2,
 * which then ends on purpose.
 */
async function drainAfterTheLimit(): Promise<Setup & { queued: Promise<string>, free: () => void }> {
  const all = setup(1)
  const free = await takeSlot(all.pool)
  supervisor.tell(crashed(1n, 250))
  const queued = all.call('queued')
  expect(await waitsFor(queued, 250)).toBe(true)
  supervisor.tell(ready(2n))
  const connection = await all.keeper.openOrWait()
  expect(await waitsFor(queued, 60_000)).toBe(true)
  all.keeper.leave(connection)
  expect(await waitsFor(queued, 100)).toBe(true)
  return { ...all, queued, free }
}

test('the 10 s of an earlier crash do not end the wait after a process that ends on purpose', async () => {
  const { queued, free, sent } = await drainAfterTheLimit()
  supervisor.tell(crashed(2n, 0))
  expect(await waitsFor(queued, 60_000)).toBe(true)
  free()
  expect(await waitsFor(queued, 100)).toBe(true)
  supervisor.tell(ready(3n))
  expect(await queued).toBe('queued')
  expect(sent).toEqual(['queued'])
  expect(vi.getTimerCount()).toBe(0)
})

test('without memory after a process that ends on purpose a queued call keeps its place', async () => {
  const { queued, free, sent } = await drainAfterTheLimit()
  supervisor.tell(crashed(2n, 0))
  supervisor.tell({ type: 'unavailable', noMemory: true, text: 'no free memory' })
  expect(await waitsFor(queued, 60_000)).toBe(true)
  supervisor.tell(ready(3n))
  free()
  expect(await queued).toBe('queued')
  expect(sent).toEqual(['queued'])
})

test('a repeated crash while a process ends on purpose, or after it, ends the wait of a call whose 10 s are over', async () => {
  const during = await drainAfterTheLimit()
  supervisor.tell(crashed(2n, 500))
  await expect(during.queued).rejects.toMatchObject(UNREACHABLE)
  const after = await drainAfterTheLimit()
  supervisor.tell(crashed(2n, 0))
  supervisor.tell(ready(3n))
  expect(await waitsFor(after.queued, 1_000)).toBe(true)
  supervisor.tell(crashed(3n, 500))
  await expect(after.queued).rejects.toMatchObject(UNREACHABLE)
  expect([...during.sent, ...after.sent]).toEqual([])
})

test('an earlier abort and dispose() end the wait in the queue', async () => {
  const { pool, call, sent } = setup(1)
  await takeSlot(pool)
  supervisor.tell(crashed(1n, 30_000))
  const abort = new AbortController()
  const [aborted, disposed] = [call('a', abort.signal), call('b')]
  expect(await waitsFor(aborted, 9_999)).toBe(true)
  abort.abort('enough')
  await expect(aborted).rejects.toMatchObject({ reason: 'enough' })
  pool.dispose()
  await expect(disposed).rejects.toThrow('disposed')
  expect(vi.getTimerCount()).toBe(0)
  expect(sent).toEqual([])
})

test('the 10 s also end what a call still does for its process before it is sent', async () => {
  const { keeper, pool, sent } = setup(1)
  supervisor.tell(crashed(1n, 250))
  const waiting = keeper.withCallWait((wait) => pool.withClient(async () => {
    sent.push('a')
  }, undefined, undefined, () => new Promise(() => {}), wait))
  waiting.catch(() => {})
  expect(await waitsFor(waiting, 1_000)).toBe(true)
  supervisor.tell(ready(2n))
  expect(await waitsFor(waiting, 1_000)).toBe(true)
  supervisor.tell(crashed(2n, 500))
  expect(await waitsFor(waiting, 7_999)).toBe(true)
  expect(await waitsFor(waiting, 1)).toBe(false)
  await expect(waiting).rejects.toMatchObject(UNREACHABLE)
  expect(sent).toEqual([])
})

test('a full queue refuses a call at once', async () => {
  const { pool, call } = setup(1)
  await takeSlot(pool)
  supervisor.tell(crashed(1n, 30_000))
  const queued = Array.from({ length: 8 }, (_, n) => call(`${n}`))
  await expect(call('one more')).rejects.toBeInstanceOf(QueueFullError)
  expect(await waitsFor(Promise.race(queued), 9_999)).toBe(true)
})

test('a queued call whose 10 s end while there is no memory says so', async () => {
  const { pool, call } = setup(1)
  await takeSlot(pool)
  supervisor.tell(crashed(1n, 250))
  const queued = call('queued')
  supervisor.tell({ type: 'unavailable', noMemory: true, text: 'no free memory' })
  expect(await waitsFor(queued, 9_999)).toBe(true)
  expect(await waitsFor(queued, 1)).toBe(false)
  await expect(queued).rejects.toMatchObject({ code: 'ERR_CAPACITY_MEMORY' })
})

test('the time before the crash does not count', async () => {
  const { call } = setup(1)
  supervisor.tell(crashed(1n, 0))
  const waiting = call('a')
  // A first crash sets no limit.
  expect(await waitsFor(waiting, 60_000)).toBe(true)
  supervisor.tell(ready(2n))
  supervisor.tell(crashed(2n, 250))
  const next = call('b')
  expect(await waitsFor(next, 9_999)).toBe(true)
  expect(await waitsFor(next, 1)).toBe(false)
  await expect(next).rejects.toMatchObject(UNREACHABLE)
})

test('another crash gives a call no new 10 s', async () => {
  const { call, sent } = setup()
  supervisor.tell(crashed(1n, 250))
  const waiting = call('a')
  expect(await waitsFor(waiting, 6_000)).toBe(true)
  // Both before the call gets its turn.
  supervisor.tell(ready(2n))
  supervisor.tell(crashed(2n, 500))
  expect(await waitsFor(waiting, 3_999)).toBe(true)
  expect(await waitsFor(waiting, 1)).toBe(false)
  await expect(waiting).rejects.toMatchObject(UNREACHABLE)
  expect(sent).toEqual([])
})

test('a process that comes after the 10 s is not used, though the timer is late', async () => {
  const { call, sent } = setup()
  supervisor.tell(crashed(1n, 30_000))
  const waiting = call('a')
  await vi.advanceTimersByTimeAsync(0)
  const now = performance.now()
  const late = vi.spyOn(performance, 'now').mockReturnValue(now + 10_001)
  supervisor.tell(ready(2n))
  await expect(waiting).rejects.toMatchObject(UNREACHABLE)
  late.mockRestore()
  expect(sent).toEqual([])
})

test('an abort and dispose() end the wait before that', async () => {
  const { keeper, call, sent } = setup()
  supervisor.tell(crashed(1n, 30_000))
  const abort = new AbortController()
  const [aborted, disposed] = [call('a', abort.signal), call('b')]
  expect(await waitsFor(aborted, 9_000)).toBe(true)
  abort.abort('enough')
  await expect(aborted).rejects.toMatchObject({ reason: 'enough' })
  await keeper.dispose()
  await expect(disposed).rejects.toThrow('disposed')
  expect(vi.getTimerCount()).toBe(0)
  expect(sent).toEqual([])
})

test('without memory for the next process calls fail at once, as ever', async () => {
  const { call } = setup()
  supervisor.tell({ ...crashed(1n, 250), containerFull: true } as SupervisorEvent)
  const waiting = call('a')
  expect(await waitsFor(waiting, 100)).toBe(true)
  supervisor.tell({ type: 'unavailable', noMemory: true, text: 'no free memory' })
  await expect(waiting).rejects.toMatchObject({ code: 'ERR_CAPACITY_MEMORY' })
  await expect(call('b')).rejects.toMatchObject({ code: 'ERR_CAPACITY_MEMORY' })
})

test('a failed start in a new directory is no crash, though its id is the same', async () => {
  const { pool, call } = setup(1)
  await takeSlot(pool)
  const queued = call('queued')
  await vi.advanceTimersByTimeAsync(0)
  supervisor.dir = { at: (name) => name }
  supervisor.tell({ ...crashed(1n, 250), wasReady: false } as SupervisorEvent)
  // Only the wait for a slot, as ever.
  expect(await waitsFor(queued, 60_000)).toBe(true)
  pool.setSlotLimit(2)
  await expect(queued).rejects.toMatchObject(UNREACHABLE)
})

test('a queued call held up when the main process ends says so after its 10 s', async () => {
  const { pool, call, sent } = setup(1)
  await takeSlot(pool)
  supervisor.tell(crashed(1n, 30_000))
  const queued = call('queued')
  expect(await waitsFor(queued, 4_000)).toBe(true)
  const ended = new Error('the main process has ended')
  supervisor.fail(ended, true)
  expect(await waitsFor(queued, 5_999)).toBe(true)
  await vi.advanceTimersByTimeAsync(1)
  await expect(queued).rejects.toBe(ended)
  expect(sent).toEqual([])
})

/**
 * The payload of a `Result`: the runtime refuses the run, by default because
 * the process ends on purpose.
 * @param code
 */
function refusedResult(code = 'ERR_CAPACITY_CPU'): Buffer {
  const text = (value: string): Buffer => {
    const length = Buffer.alloc(4)
    length.writeUInt32BE(Buffer.byteLength(value))
    return Buffer.concat([length, Buffer.from(value)])
  }
  return Buffer.concat([
    Buffer.alloc(8), // run id, slot allowance
    Buffer.from([0, 0, 1]), // not ok, no success, a failure
    text(code),
    text('Error'),
    text('this child is draining and takes no new runs'),
    Buffer.alloc(5), // no stack, fields, reset, prefix stage, cause
    Buffer.alloc(8 + 24 + 4 + 1), // no output, times, bridge calls, memory
  ])
}

test('run() and call() have the 10 s, prepare() waits for the process', async () => {
  const runRawCode = vi.fn(async () => ({ result: refusedResult(), graceWork: false }))
  const prefixRun = vi.fn(runRawCode)
  const client = {
    usable: true,
    load: 0,
    quiescent: true,
    dispose: async () => {},
    precompile: async () => ({ reply: Buffer.from([0, 0, 0, 0, 1, 0]), hash: Buffer.alloc(32), payload: Buffer.alloc(8) }),
    disposePrefix: async () => true,
    runRawCode,
    prefixRun,
  }
  vi.spyOn(RuntimeIpcClient, 'connect').mockImplementation(async () => ({ ...client }) as unknown as RuntimeIpcClient)
  const sandbox = await createSandbox({ maxConcurrentRuns: 1 })
  const prefix = await sandbox.prepare({ id: 'a', code: '' })
  const failed = { status: 'failed', started: false, error: { code: 'ERR_CHILD_UNREACHABLE', message: UNREACHABLE.reason } }

  supervisor.tell(crashed(1n, 30_000))
  // It holds the one slot.
  const prepared = sandbox.prepare({ id: 'b', code: '' })
  await vi.advanceTimersByTimeAsync(0)
  const calls = [sandbox.run({ code: '' }), prefix.call({ export: 'f' })]
  expect(await waitsFor(Promise.race(calls), 9_999)).toBe(true)
  await vi.advanceTimersByTimeAsync(1)
  for (const call of calls)
    expect(await call).toMatchObject(failed)
  expect(await waitsFor(prepared, 20_000)).toBe(true)
  supervisor.tell(ready(2n))
  expect((await prepared).id).toBe('b')
  expect(runRawCode).not.toHaveBeenCalled()
  expect(prefixRun).not.toHaveBeenCalled()

  // A dispose() of the prefix ends the wait of its calls before that.
  supervisor.tell(crashed(2n, 30_000))
  const cut = prefix.call({ export: 'f' })
  expect(await waitsFor(cut, 9_999)).toBe(true)
  const disposed = prefix.dispose()
  await expect(cut).rejects.toMatchObject({ code: 'ERR_PREFIX_DISPOSED' })
  await disposed
  supervisor.tell(ready(3n))

  // Asked again after a refusal it is still the same call.
  supervisor.tell(crashed(3n, 250))
  const again = sandbox.run({ code: '' })
  expect(await waitsFor(again, 6_000)).toBe(true)
  supervisor.tell(ready(4n))
  await vi.advanceTimersByTimeAsync(0)
  expect(runRawCode).toHaveBeenCalledTimes(1)
  supervisor.tell(crashed(4n, 30_000))
  expect(await waitsFor(again, 3_999)).toBe(true)
  await vi.advanceTimersByTimeAsync(1)
  expect(await again).toMatchObject(failed)
  expect(runRawCode).toHaveBeenCalledTimes(1)

  // The refusal comes after its 10 s: the next process is asked all the same.
  const refusal = Promise.withResolvers<void>()
  runRawCode.mockImplementationOnce(async () => {
    await refusal.promise
    return { result: refusedResult(), graceWork: false }
  })
  const late = sandbox.run({ code: '' })
  expect(await waitsFor(late, 250)).toBe(true)
  supervisor.tell(ready(5n))
  expect(await waitsFor(late, 20_000)).toBe(true)
  expect(runRawCode).toHaveBeenCalledTimes(2)
  refusal.resolve()
  expect(await waitsFor(late, 100)).toBe(true)
  supervisor.tell(crashed(5n, 0))
  supervisor.tell(ready(6n))
  expect(await late).toMatchObject({ error: { code: 'ERR_CAPACITY_CPU' } })
  expect(runRawCode).toHaveBeenCalledTimes(3)

  await sandbox.dispose()
  expect(vi.getTimerCount()).toBe(0)
})

test('a call that is asked again for a forgotten prefix gets no new 10 s', async () => {
  const reply = Buffer.from([0, 0, 0, 0, 1, 0])
  const refusal = Promise.withResolvers<void>()
  const prefixRun = vi.fn(async (_run: unknown) => {
    await refusal.promise
    return { result: refusedResult('ERR_PREFIX_UNKNOWN'), graceWork: false }
  })
  const clients: { usable: boolean }[] = []
  vi.spyOn(RuntimeIpcClient, 'connect').mockImplementation(async () => {
    const client = {
      usable: true,
      load: 0,
      quiescent: true,
      dispose: async () => {},
      precompile: async () => ({ reply, hash: Buffer.alloc(16), payload: Buffer.alloc(24) }),
      stampedPrecompile: (payload: Buffer) => payload,
      precompileAgain: async () => reply,
      prefixRun,
    }
    clients.push(client)
    return client as unknown as RuntimeIpcClient
  })
  const sandbox = await createSandbox({ maxConcurrentRuns: 1 })
  const prefix = await sandbox.prepare({ id: 'a', code: '' })
  supervisor.tell(crashed(1n, 250))
  const again = prefix.call({ export: 'f' })
  expect(await waitsFor(again, 6_000)).toBe(true)
  supervisor.tell(ready(2n))
  await vi.advanceTimersByTimeAsync(0)
  expect(prefixRun).toHaveBeenCalledTimes(1)
  // The refusal comes on a connection that is lost with the process.
  for (const client of clients)
    client.usable = false
  supervisor.tell(crashed(2n, 30_000))
  refusal.resolve()
  expect(await waitsFor(again, 3_999)).toBe(true)
  await vi.advanceTimersByTimeAsync(1)
  expect(await again).toMatchObject({ status: 'failed', started: false, error: { code: 'ERR_CHILD_UNREACHABLE' } })
  expect(prefixRun).toHaveBeenCalledTimes(1)
  await sandbox.dispose()
  expect(vi.getTimerCount()).toBe(0)
})
