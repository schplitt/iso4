/**
 * A sandbox goes on when its process dies: runs in it fail, the others get the
 * next process, and nothing that may have run is run again.
 */

import { Buffer } from 'node:buffer'
import { existsSync } from 'node:fs'
import { mkdtemp, rm, writeFile } from 'node:fs/promises'
import { createConnection } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import process from 'node:process'
import { Worker } from 'node:worker_threads'
import { afterAll, afterEach, beforeAll, describe, expect, test, vi } from 'vitest'
import { resolveRuntimeBinary } from '../src/binary.js'
import { RuntimeIpcClient } from '../src/client.js'
import { createSandbox } from '../src/index.js'
import type { CallResult, RunResult, Sandbox, SandboxOptions } from '../src/index.js'
import { FrameReader, PeerRole, TsToRustMessageTypes, VERSION, encodeAuthenticatePayload, encodeTsToRustFrame } from '../src/ipc.js'
import { RUNS_PER_CONNECTION } from '../src/pool.js'
import { serializationProbe } from '../src/v8-codec.js'
import { DESCRIPTOR_TOKEN_LEN } from '../src/web-codec.js'
import { clientsOf, paused, processOf, socketPathOf, supervisorPid } from './internals.js'

let dir: string

beforeAll(async () => {
  dir = await mkdtemp(join(tmpdir(), 'iso4-crash-test-'))
})

afterAll(async () => {
  await rm(dir, { recursive: true, force: true })
})

afterEach(() => {
  vi.restoreAllMocks()
})

async function sleep(ms: number): Promise<void> {
  await new Promise((resolve) => {
    setTimeout(resolve, ms)
  })
}

async function withSandbox(options: SandboxOptions, fn: (sandbox: Sandbox) => Promise<void>): Promise<void> {
  const sandbox = await createSandbox(options)
  try {
    await fn(sandbox)
  } finally {
    await sandbox.dispose()
  }
}

/**
 * Kill the process and wait for the next one.
 * @param sandbox
 */
async function crash(sandbox: Sandbox): Promise<void> {
  const { pid, kill } = processOf(sandbox)
  kill('SIGKILL')
  await vi.waitFor(() => expect(processOf(sandbox).pid).not.toBe(pid), { timeout: 10_000, interval: 5 })
}

/**
 * Kill processes until the next start has to wait, and return while there is none.
 * @param sandbox
 */
async function crashIntoWait(sandbox: Sandbox): Promise<void> {
  await crash(sandbox)
  await crash(sandbox)
  const { kill } = processOf(sandbox)
  kill('SIGKILL')
  await vi.waitFor(() => expect(() => processOf(sandbox)).toThrow(), { timeout: 5_000, interval: 1 })
}

const COUNTER = 'let n = 0; export const count = () => ++n; export const spin = async () => { await mark(); await new Promise(() => {}) }'

describe('a crash', () => {
  test('ends what runs; what waits, the next call and prepared code go on', async () => {
    await withSandbox({ maxConcurrentRuns: 2 }, async (sb) => {
      let marks = 0
      const both = Promise.withResolvers<void>()
      const mark = async (): Promise<void> => {
        if (++marks === 2)
          both.resolve()
      }
      const prefix = await sb.prepare({ id: 'p', code: COUNTER, globals: { mark } })
      expect(await prefix.call({ export: 'count' })).toMatchObject({ value: 1 })
      expect(await prefix.call({ export: 'count' })).toMatchObject({ value: 2 })
      const running = [
        sb.run({ code: 'await mark(); await new Promise(() => {})', globals: { mark } }),
        prefix.call({ export: 'spin' }),
      ]
      await both.promise
      // Both slots are taken.
      const waiting = [sb.run({ code: 'export default 1' }), prefix.call({ export: 'count' })]
      const { pid, kill } = processOf(sb)
      kill('SIGKILL')
      for (const run of running) {
        expect(await run).toMatchObject({
          status: 'failed',
          started: true,
          error: { code: 'ERR_CHILD_CRASHED', message: expect.stringContaining('SIGKILL') },
        })
      }
      for (const run of waiting)
        expect((await run).ok).toBe(true)
      // Prepared code starts fresh, and keeps its state again from there.
      expect(await prefix.call({ export: 'count' })).toMatchObject({ value: 2 })
      expect((await sb.run({ code: 'export default 1' })).ok).toBe(true)
      expect(sb.alive).toBe(true)
      expect(prefix.status).toBe('ready')
      expect(processOf(sb).pid).not.toBe(pid)
      expect((await sb.stats()).prefixes).toHaveProperty('p')
      expect(marks).toBe(2)
    })
  })

  test('at many moments: no run has an effect twice, and `started: false` means none', async () => {
    const ROUNDS = 20
    const RUNS = 24
    const seen = { completed: 0, crashed: 0, unstarted: 0 }
    const oneRound = async (sb: Sandbox): Promise<void> => {
      const effects = new Map<string, number>()
      const effect = (arg: unknown): void => {
        const id = String(arg)
        effects.set(id, (effects.get(id) ?? 0) + 1)
      }
      const prefix = await sb.prepare({
        id: 'p',
        code: 'export default async (id) => { await effect(id); return id }',
        globals: { effect },
      })
      const runs = Array.from({ length: RUNS }, (_, n) => {
        const id = String(n)
        const result: Promise<RunResult | CallResult> = n % 2 === 0
          ? prefix.call({ export: 'default', args: [id] })
          : sb.run({ code: `await effect('${id}')`, globals: { effect } })
        return { id, result }
      })
      await sleep(Math.random() * 12)
      processOf(sb).kill('SIGKILL')
      for (const { id, result: pending } of runs) {
        const result = await pending
        const count = effects.get(id) ?? 0
        if (result.status === 'completed') {
          seen.completed++
          expect(count).toBe(1)
          continue
        }
        expect(result.status).toBe('failed')
        // On a busy machine a run can wait too long for a core.
        expect(['ERR_CHILD_CRASHED', 'ERR_CAPACITY_CPU']).toContain(result.error.code)
        if (result.error.code === 'ERR_CHILD_CRASHED')
          seen.crashed++
        expect(count).toBeLessThanOrEqual(1)
        if (result.status === 'failed' && !result.started) {
          seen.unstarted++
          expect(count).toBe(0)
        }
      }
    }
    // A new sandbox each: the wait after a crash doubles with every further one.
    for (let round = 0; round < ROUNDS; round++)
      await withSandbox({ maxConcurrentRuns: 8 }, oneRound)
    expect(seen.completed).toBeGreaterThan(0)
    expect(seen.crashed).toBeGreaterThan(0)
  }, 120_000)

  test('prepared code goes to the next process once, however many calls need it', async () => {
    await withSandbox({ maxConcurrentRuns: 16 }, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default async () => { await new Promise((done) => setTimeout(done, 50)); return 1 }' })
      await crash(sb)
      const again = vi.spyOn(RuntimeIpcClient.prototype, 'precompileAgain')
      const calls = Array.from({ length: 16 }, () => prefix.call({ export: 'default' }))
      await vi.waitFor(() => expect(clientsOf(sb)).toHaveLength(16 / RUNS_PER_CONNECTION), { timeout: 5_000, interval: 1 })
      for (const call of calls)
        expect(await call).toMatchObject({ value: 1 })
      expect(again).toHaveBeenCalledTimes(1)
      expect(clientsOf(sb)).toHaveLength(16 / RUNS_PER_CONNECTION)
    })
  })

  test('broken prepared code stays broken, for a handle that never saw it too', async () => {
    await withSandbox({}, async (sb) => {
      const works = Date.now() + 1_000
      const options = { id: 'p', code: `if (Date.now() < ${works}) throw new Error("no"); export default () => 1` }
      const [first, second] = [await sb.prepare(options), await sb.prepare(options)]
      const failed = await first.call({ export: 'default' })
      expect(failed).toMatchObject({ ok: false, error: { stage: 'prefix' } })
      await crash(sb)
      const sent = vi.spyOn(RuntimeIpcClient.prototype, 'prefixRun')
      await expect(first.call({ export: 'default' })).rejects.toMatchObject({ code: 'ERR_PREFIX_BROKEN' })
      await expect(second.call({ export: 'default' })).rejects.toMatchObject({ code: 'ERR_PREFIX_BROKEN', cause: { stage: 'prefix' } })
      expect(second.status).toBe('broken')
      await expect(sb.prepare({ id: 'p', code: 'export default () => 1' })).rejects.toMatchObject({ code: 'ERR_PREFIX_ID_TAKEN' })
      expect(sent).not.toHaveBeenCalled()
      // Only a new prepare() tries again.
      await sleep(works - Date.now() + 5)
      const third = await sb.prepare(options)
      expect(await third.call({ export: 'default' })).toMatchObject({ value: 1 })
      await expect(first.call({ export: 'default' })).rejects.toMatchObject({ code: 'ERR_PREFIX_BROKEN' })
    })
  })

  test('an id stays taken while a handle holds it, and is free after dispose()', async () => {
    await withSandbox({}, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      await crash(sb)
      await expect(sb.prepare({ id: 'p', code: 'export default () => 2' })).rejects.toMatchObject({ code: 'ERR_PREFIX_ID_TAKEN' })
      expect(await prefix.call({ export: 'default' })).toMatchObject({ value: 1 })
      await crash(sb)
      await prefix.dispose()
      const other = await sb.prepare({ id: 'p', code: 'export default () => 2' })
      expect(await other.call({ export: 'default' })).toMatchObject({ value: 2 })
      expect(Object.keys((await sb.stats()).prefixes)).toEqual(['p'])
    })
  })

  test('takes back what the old process allowed to run at once', async () => {
    await withSandbox({}, async (sb) => {
      const initial = (await sb.stats()).slotLimit
      const pool = (sb as unknown as { pool: { setSlotLimit: (n: number) => void } }).pool
      pool.setSlotLimit(initial + 7)
      expect((await sb.stats()).slotLimit).toBe(initial + 7)
      await crash(sb)
      expect((await sb.stats()).slotLimit).toBe(initial)
    })
  })

  test('several stats() at once open one connection to the next process', async () => {
    await withSandbox({}, async (sb) => {
      await crash(sb)
      const connect = vi.spyOn(RuntimeIpcClient, 'connect')
      await Promise.all(Array.from({ length: 5 }, () => sb.stats()))
      expect(connect).toHaveBeenCalledTimes(1)
    })
  })

  test('a process that is stopped is ended after some seconds', async () => {
    await withSandbox({}, async (sb) => {
      expect((await sb.run({ code: 'export default 1' })).ok).toBe(true)
      await paused(processOf(sb))
      expect(await sb.run({ code: 'export default 1' })).toMatchObject({ status: 'failed', started: false, error: { code: 'ERR_CHILD_CRASHED' } })
      expect((await sb.run({ code: 'export default 1' })).ok).toBe(true)
    })
  }, 30_000)
})

describe('while the next process waits for its start', () => {
  test('calls wait for it, and an abort ends the wait', async () => {
    await withSandbox({}, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      await crashIntoWait(sb)
      const abort = new AbortController()
      const aborted = [
        sb.run({ code: 'export default 1', signal: abort.signal }),
        prefix.call({ export: 'default', hardAbortSignal: abort.signal }),
      ]
      const waiting = [sb.run({ code: 'export default 1' }), prefix.call({ export: 'default' })]
      await sleep(5)
      expect(() => processOf(sb)).toThrow()
      abort.abort('enough')
      for (const run of aborted)
        expect(await run).toMatchObject({ status: 'aborted', started: false, reason: 'enough' })
      expect(() => processOf(sb)).toThrow()
      for (const run of waiting)
        expect((await run).ok).toBe(true)
    })
  })

  test('disposing a handle ends its waiting call, and dispose() the others', async () => {
    const sb = await createSandbox()
    const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
    await crashIntoWait(sb)
    const call = prefix.call({ export: 'default' })
    const run = sb.run({ code: 'export default 1' })
    const stats = sb.stats()
    call.catch(() => {})
    run.catch(() => {})
    stats.catch(() => {})
    await sleep(5)
    await prefix.dispose()
    await expect(call).rejects.toMatchObject({ code: 'ERR_PREFIX_DISPOSED' })
    const start = performance.now()
    await sb.dispose()
    expect(performance.now() - start).toBeLessThan(1_000)
    await expect(run).rejects.toThrow('disposed')
    await expect(stats).rejects.toThrow('disposed')
    expect(sb.alive).toBe(false)
  })
})

describe('a next process that cannot be started', () => {
  test('fails calls at once, and is tried again without one', async () => {
    // Not a link: the supervisor would go on with what it leads to.
    const path = join(dir, `iso4-v8-${crypto.randomUUID()}`)
    const write = (): Promise<void> => writeFile(path, `#!/bin/sh\nexec '${resolveRuntimeBinary()}' "$@"\n`, { mode: 0o755 })
    await write()
    await withSandbox({ binaryPath: path }, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      await rm(path)
      processOf(sb).kill('SIGKILL')
      // Until the first try has failed calls wait for it.
      await vi.waitFor(async () => {
        expect(await sb.run({ code: 'export default 1' })).toMatchObject({ error: { code: 'ERR_CHILD_UNREACHABLE' } })
      }, { timeout: 5_000 })
      const start = performance.now()
      const unreachable = { code: 'ERR_CHILD_UNREACHABLE', message: expect.stringContaining('No such file') }
      expect(await sb.run({ code: 'export default 1' })).toMatchObject({ status: 'failed', started: false, error: unreachable })
      expect(await prefix.call({ export: 'default' })).toMatchObject({ status: 'failed', started: false, error: unreachable })
      await expect(sb.prepare({ id: 'q', code: 'export default 1' })).rejects.toMatchObject(unreachable)
      await expect(sb.readExports({ code: 'export default 1' })).rejects.toMatchObject(unreachable)
      expect(performance.now() - start).toBeLessThan(100)
      expect(sb.alive).toBe(true)

      await write()
      await vi.waitFor(() => expect(processOf(sb).running()).toBe(true), { timeout: 10_000, interval: 10 })
      expect(await prefix.call({ export: 'default' })).toMatchObject({ value: 1 })
    })
  })
})

describe('a supervisor killed with its process', () => {
  test.each([0, 1, 5, 20])('%i ms before it: the runs fail and the next ones go on', async (gap) => {
    await withSandbox({}, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'let n = 0; export default () => ++n' })
      expect(await prefix.call({ export: 'default' })).toMatchObject({ value: 1 })
      let effects = 0
      const marked = Promise.withResolvers<void>()
      const running = sb.run({
        code: 'await mark(); await new Promise(() => {})',
        globals: {
          mark: () => {
            effects++
            marked.resolve()
          },
        },
      })
      await marked.promise
      const proc = processOf(sb)
      process.kill(supervisorPid(sb), 'SIGKILL')
      await sleep(gap)
      proc.kill('SIGKILL')
      expect(await running).toMatchObject({ status: 'failed', started: true, error: { code: 'ERR_CHILD_CRASHED' } })
      expect(await prefix.call({ export: 'default' })).toMatchObject({ value: 1 })
      expect((await sb.run({ code: 'export default 1' })).ok).toBe(true)
      expect(effects).toBe(1)
      expect(sb.alive).toBe(true)
    })
  }, 20_000)
})

describe('two sandboxes', () => {
  test('one that crashes and is disposed never touches the other', async () => {
    await withSandbox({}, async (other) => {
      const prefix = await other.prepare({ id: 'p', code: 'let n = 0; export default () => ++n' })
      expect(await prefix.call({ export: 'default' })).toMatchObject({ value: 1 })
      const { pid } = processOf(other)
      const sb = await createSandbox()
      await sb.prepare({ id: 'p', code: 'export default () => "mine"' })
      await crash(sb)
      expect(await prefix.call({ export: 'default' })).toMatchObject({ value: 2 })
      await sb.dispose()
      expect(await prefix.call({ export: 'default' })).toMatchObject({ value: 3 })
      expect(processOf(other).pid).toBe(pid)
    })
  })

  test('the same in two threads', async () => {
    await withSandbox({}, async (other) => {
      const prefix = await other.prepare({ id: 'p', code: 'let n = 0; export default () => ++n' })
      expect(await prefix.call({ export: 'default' })).toMatchObject({ value: 1 })
      const { pid } = processOf(other)
      const worker = new Worker(`
        import { parentPort } from 'node:worker_threads'
        const { createSandbox } = await import(${JSON.stringify(join(import.meta.dirname, '../src/index.ts'))})
        const sandbox = await createSandbox()
        const prefix = await sandbox.prepare({ id: 'p', code: 'export default () => "mine"' })
        const { pid, socketPath } = sandbox.processes.process
        process.kill(pid, 'SIGKILL')
        while (sandbox.processes.process?.pid === pid)
          await new Promise((resolve) => setTimeout(resolve, 5))
        const { value } = await prefix.call({ export: 'default' })
        await sandbox.dispose()
        parentPort.postMessage({ value, socketPath })
      `, { eval: true, execArgv: ['--import', join(import.meta.dirname, 'ts-hooks.mjs'), '--input-type=module'] })
      const { value, socketPath } = await new Promise<{ value: string, socketPath: string }>((resolve, reject) => {
        worker.once('message', resolve)
        worker.once('error', reject)
      })
      expect(value).toBe('mine')
      expect(existsSync(socketPath.slice(0, -'/1.1/sock'.length))).toBe(false)
      expect(await prefix.call({ export: 'default' })).toMatchObject({ value: 2 })
      expect(processOf(other).pid).toBe(pid)
      await worker.terminate()
    })
  }, 20_000)
})

describe('a process that ends on purpose', () => {
  /**
   * What a supervisor asks of an idle process.
   * @param sandbox
   */
  async function drain(sandbox: Sandbox): Promise<void> {
    const socket = createConnection(socketPathOf(sandbox))
    socket.on('error', () => {})
    const reader = new FrameReader()
    socket.on('data', (chunk) => reader.push(chunk))
    const auth = encodeAuthenticatePayload({
      version: VERSION,
      role: PeerRole.Supervisor,
      probe: serializationProbe(),
      descriptorToken: new Uint8Array(DESCRIPTOR_TOKEN_LEN),
      member: undefined,
    })
    // With the incarnation of its supervisor, 1.
    const at = 4 + Buffer.byteLength(VERSION) + 1
    const incarnation = Buffer.from([1, 0, 0, 0, 0, 0, 0, 0, 1])
    const payload = Buffer.concat([auth.subarray(0, at), incarnation, auth.subarray(at + 1)])
    socket.write(encodeTsToRustFrame(TsToRustMessageTypes.Authenticate, payload))
    await reader.readFrame()
    socket.write(encodeTsToRustFrame(0x0F as never, Buffer.from([0, 0, 0, 1])))
    for (;;) {
      const { messageType, payload: answer } = await reader.readFrame()
      if (messageType === 0x0F) {
        expect([...answer]).toEqual([0, 0, 0, 1, 0])
        return
      }
    }
  }

  test('runs and calls that come just then are asked once more, on the next one', async () => {
    await withSandbox({ maxConcurrentRuns: 8 }, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'let n = 0; export default () => ++n' })
      expect(await prefix.call({ export: 'default' })).toMatchObject({ value: 1 })
      const { pid } = processOf(sb)
      await drain(sb)
      const sent = vi.spyOn(RuntimeIpcClient.prototype, 'runRawCode')
      const [run, call, other] = await Promise.all([
        sb.run({ code: 'export default 1' }),
        prefix.call({ export: 'default' }),
        sb.run({ code: 'export default 2' }),
      ])
      expect(run).toMatchObject({ exports: { default: 1 } })
      expect(call).toMatchObject({ value: 1 })
      expect(other).toMatchObject({ exports: { default: 2 } })
      expect(sent).toHaveBeenCalledTimes(4)
      expect(processOf(sb).pid).not.toBe(pid)
    })
  })

  test('without an open connection too', async () => {
    await withSandbox({}, async (sb) => {
      const { pid } = processOf(sb)
      await drain(sb)
      expect(await sb.run({ code: 'export default 1' })).toMatchObject({ exports: { default: 1 } })
      expect(processOf(sb).pid).not.toBe(pid)
    })
  }, 20_000)

  test('a second refusal stands', async () => {
    await withSandbox({}, async (sb) => {
      expect((await sb.run({ code: 'export default 1' })).ok).toBe(true)
      const real = RuntimeIpcClient.prototype.runRawCode
      const sent = vi.spyOn(RuntimeIpcClient.prototype, 'runRawCode').mockImplementation(async function (this: RuntimeIpcClient, ...args) {
        await drain(sb)
        return real.apply(this, args)
      })
      expect(await sb.run({ code: 'export default 1' })).toMatchObject({ status: 'failed', started: false, error: { code: 'ERR_CAPACITY_CPU' } })
      expect(sent).toHaveBeenCalledTimes(2)
    })
  }, 20_000)
})

describe('connections that end while the process lives', () => {
  /**
   * Every connection opened from here on, and the options it was opened with.
   */
  function watchConnections(): { clients: RuntimeIpcClient[], members: Uint8Array[] } {
    const clients: RuntimeIpcClient[] = []
    const members: Uint8Array[] = []
    const real = RuntimeIpcClient.connect
    vi.spyOn(RuntimeIpcClient, 'connect').mockImplementation(async (options) => {
      members.push(options.member)
      const client = await real.call(RuntimeIpcClient, options)
      clients.push(client)
      return client
    })
    return { clients, members }
  }

  function destroy(client: RuntimeIpcClient): void {
    (client as unknown as { socket: { destroy: () => void } }).socket.destroy()
  }

  test('every connection of a sandbox sends its member number, and another sandbox another one', async () => {
    const { members } = watchConnections()
    await withSandbox({ maxConcurrentRuns: 2 * RUNS_PER_CONNECTION }, async (sb) => {
      await Promise.all(Array.from({ length: 2 * RUNS_PER_CONNECTION }, () => sb.run({ code: 'export default 1' })))
      // The one for `stats()` and two for the runs.
      expect(members.length).toBeGreaterThanOrEqual(3)
      expect(members[0]!.byteLength).toBe(16)
      expect(new Set(members.map((member) => Buffer.from(member).toString('hex'))).size).toBe(1)
      const before = members.length
      await withSandbox({}, async () => {})
      expect(Buffer.from(members[before]!)).not.toEqual(Buffer.from(members[0]!))
    })
  })

  test.each([
    ['cut', (client: RuntimeIpcClient) => destroy(client)],
    ['closed', (client: RuntimeIpcClient) => client.dispose()],
  ])('prepared code works again after all connections were %s', async (_, end) => {
    const { clients } = watchConnections()
    await withSandbox({}, async (sb) => {
      const { pid } = processOf(sb)
      const prefix = await sb.prepare({ id: 'p', code: 'let n = 0; export default () => ++n' })
      expect(await prefix.call({ export: 'default' })).toMatchObject({ value: 1 })
      const again = vi.spyOn(RuntimeIpcClient.prototype, 'precompileAgain')
      for (const client of clients)
        await end(client)
      // Time for the process to see it, and drop the prefix.
      await sleep(200)
      expect(await prefix.call({ export: 'default' })).toMatchObject({ ok: true, value: 1 })
      expect(await prefix.call({ export: 'default' })).toMatchObject({ ok: true, value: 2 })
      expect(again).toHaveBeenCalledTimes(1)
      for (const client of clients)
        await end(client)
      await sleep(200)
      // Dropped already: the dispose is answered, and the id is free.
      await prefix.dispose()
      const next = await sb.prepare({ id: 'p', code: 'export default () => 5' })
      expect(await next.call({ export: 'default' })).toMatchObject({ ok: true, value: 5 })
      expect(processOf(sb).pid).toBe(pid)
    })
  })

  test('a closed connection beside an open one costs no request', async () => {
    const { clients } = watchConnections()
    await withSandbox({}, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'let n = 0; export default () => ++n' })
      const again = vi.spyOn(RuntimeIpcClient.prototype, 'precompileAgain')
      // The first one is for `stats()` and stays.
      await clients[1]!.dispose()
      expect(await prefix.call({ export: 'default' })).toMatchObject({ value: 1 })
      expect(again).not.toHaveBeenCalled()
    })
  })

  test('a broken prefix is not evaluated again after all connections ended', async () => {
    const { clients } = watchConnections()
    await withSandbox({}, async (sb) => {
      const options = { id: 'p', code: 'throw new Error("boom"); export default () => 1' }
      const first = await sb.prepare(options)
      const second = await sb.prepare(options)
      expect(await first.call({ export: 'default' })).toMatchObject({ ok: false, error: { stage: 'prefix' } })
      const again = vi.spyOn(RuntimeIpcClient.prototype, 'precompileAgain')
      for (const client of clients)
        destroy(client)
      await sleep(200)
      await expect(second.call({ export: 'default' })).rejects.toMatchObject({ code: 'ERR_PREFIX_BROKEN' })
      expect(again).not.toHaveBeenCalled()
    })
  })
})
