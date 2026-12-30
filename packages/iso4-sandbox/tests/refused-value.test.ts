/**
 * A call whose value Node cannot rebuild fails, but its background work goes
 * on. Its streamed bodies stay open for that work and are released once,
 * however the run ends.
 */
import type { Buffer } from 'node:buffer'
import type { Socket } from 'node:net'
import { afterAll, beforeAll, describe, expect, test, vi } from 'vitest'
import type { CallResult, RunResult, Sandbox } from '../src/index'
import { RuntimeIpcClient } from '../src/client'
import { TsToRustMessageTypes } from '../src/ipc'
import { startSandbox } from './start-sandbox'

// The sandbox accepts the same statuses as Node, so this side has to refuse one.
const REFUSED = 299
const RealResponse = globalThis.Response
class PickyResponse extends RealResponse {
  constructor(body?: ConstructorParameters<typeof Response>[0], init?: ConstructorParameters<typeof Response>[1]) {
    if (init?.status === REFUSED)
      throw new TypeError('this host refuses the value')
    super(body, init)
  }
}

let sandbox: Sandbox

beforeAll(async () => {
  vi.stubGlobal('Response', PickyResponse)
  sandbox = await startSandbox({})
}, 60_000)

afterAll(async () => {
  vi.unstubAllGlobals()
  await sandbox?.dispose()
})

interface Client {
  socket: Socket
  runs: Map<number, unknown>
  write: (frame: Buffer) => Promise<void>
}

/**
 * The open connections to the sandbox process.
 */
function clients(): Client[] {
  return (sandbox as unknown as { pool: { connections: { connections: { client: Client }[] } } })
    .pool
    .connections
    .connections
    .map(({ client }) => client)
}

/**
 * A body without end that counts what was read of it and notes when it was cancelled.
 */
function endless(): { stream: ReadableStream<Uint8Array>, read: () => number, cancel: ReturnType<typeof vi.fn>, cancelledAt: () => number } {
  let chunks = 0
  let at = 0
  const cancel = vi.fn(() => {
    at = performance.now()
  })
  const stream = new ReadableStream<Uint8Array>({
    pull(controller) {
      chunks++
      controller.enqueue(new Uint8Array(64 * 1024))
    },
    cancel,
  }, { highWaterMark: 0 })
  return { stream, read: () => chunks, cancel, cancelledAt: () => at }
}

/**
 * Asks again only when a busy machine refused the run before it started.
 * @param start
 */
async function admitted(start: () => Promise<RunResult | CallResult>): Promise<RunResult | CallResult> {
  const giveUp = performance.now() + 10_000
  for (;;) {
    const result = await start()
    if (result.status !== 'failed' || result.error.code !== 'ERR_CAPACITY_CPU' || performance.now() > giveUp)
      return result
    await new Promise((resolve) => {
      setTimeout(resolve, 5)
    })
  }
}

async function expectReleasedOnce(cancel: ReturnType<typeof vi.fn>): Promise<void> {
  await vi.waitFor(async () => {
    expect(cancel).toHaveBeenCalledTimes(1)
    expect((await sandbox.stats()).activeRuns).toBe(0)
  }, { timeout: 5_000, interval: 10 })
  expect(await admitted(() => sandbox.run({ code: 'export default 1' }))).toMatchObject({ ok: true })
  expect(cancel).toHaveBeenCalledTimes(1)
}

const ways = ['the work is done', 'the time for the work is up', 'a soft abort', 'a hard abort', 'a lost connection']

describe.each(['run()', 'call()'])('%s with a value this host refuses', (how) => {
  test.each(how === 'call()' ? [...ways, 'dispose() in abort mode'] : ways)('its work reads on until %s, then the body is released', async (end) => {
    const { stream, read, cancel, cancelledAt } = endless()
    let finish!: () => void
    const done = new Promise<void>((resolve) => {
      finish = resolve
    })
    const globals = { body: () => new Response(stream), done: () => done }
    const work = `
      const value = () => {
        waitUntil((async () => {
          let over = false
          done().then(() => { over = true })
          const reader = (await body()).body.getReader()
          while (!over) await reader.read()
        })())
        return new Response('x', { status: ${REFUSED} })
      }
    `
    const soft = new AbortController()
    const hard = new AbortController()
    const options = {
      signal: soft.signal,
      hardAbortSignal: hard.signal,
      limits: { cpuTimeMs: 30_000, graceMs: end === 'the time for the work is up' ? 1_000 : 30_000 },
    }
    const prefix = await sandbox.prepare({ id: `refused ${how} ${end}`, code: `${work}; export default value`, globals })
    let begin = 0
    const run = admitted(() => {
      begin = performance.now()
      return how === 'run()'
        ? sandbox.run({ code: `${work}; export default value()`, globals, ...options })
        : prefix.call({ export: 'default', ...options })
    })
    await expect(run).rejects.toThrow('this host refuses the value')

    // On a slow machine that second may be over before this looks.
    if (end !== 'the time for the work is up') {
      // More than the sandbox gets without reading.
      const before = read()
      await vi.waitFor(() => expect(read()).toBeGreaterThan(before + 8), { timeout: 5_000, interval: 5 })
      expect(cancel).not.toHaveBeenCalled()
    }

    if (end === 'the work is done')
      finish()
    else if (end === 'a soft abort')
      soft.abort()
    else if (end === 'a hard abort')
      hard.abort()
    else if (end === 'a lost connection')
      clients().forEach(({ socket }) => socket.destroy())
    if (end === 'dispose() in abort mode') {
      const [client, ...others] = clients().filter(({ runs }) => runs.size > 0)
      expect(others).toEqual([])
      const [runId] = client!.runs.keys()
      const write = vi.spyOn(client!, 'write')
      await prefix.dispose({ mode: 'abort' })
      const stops = write.mock.calls.map(([frame]) => frame).filter((frame) => frame[4] === TsToRustMessageTypes.Terminate)
      write.mockRestore()
      // The run id, then 1 for a hard stop.
      expect(stops.map((frame) => [frame.readUInt32BE(5), frame[9]])).toEqual([[runId, 1]])
    }
    await expectReleasedOnce(cancel)
    if (end === 'the time for the work is up')
      expect(cancelledAt() - begin).toBeGreaterThan(1_000)
    finish()
    await prefix.dispose()
  }, 40_000)

  test('a body its work asks for afterwards still arrives in full', async () => {
    const refused = Promise.withResolvers<void>()
    const arrived = Promise.withResolvers<number>()
    const globals = {
      refused: () => refused.promise,
      body: () => new Response(new Uint8Array(128 * 1024)),
      arrived: (bytes: unknown) => arrived.resolve(bytes as number),
    }
    const work = `
      const value = () => {
        waitUntil((async () => {
          await refused()
          try {
            await arrived((await (await body()).arrayBuffer()).byteLength)
          } catch {
            await arrived(-1)
          }
        })())
        return new Response('x', { status: ${REFUSED} })
      }
    `
    const options = { limits: { cpuTimeMs: 30_000, graceMs: 30_000 } }
    const prefix = await sandbox.prepare({ id: `late body ${how}`, code: `${work}; export default value`, globals })
    const run = admitted(() => how === 'run()'
      ? sandbox.run({ code: `${work}; export default value()`, globals, ...options })
      : prefix.call({ export: 'default', ...options }))
    await expect(run).rejects.toThrow('this host refuses the value')
    refused.resolve()
    expect(await arrived.promise).toBe(128 * 1024)
    await prefix.dispose()
  }, 40_000)

  // Nobody can read the body in the value. The runtime drops one that is not read for 10 seconds.
  test('a body in the value itself keeps the run only for those 10 seconds', async () => {
    const { stream, cancel, cancelledAt } = endless()
    const code = `const value = async () => new Response((await body()).body, { status: ${REFUSED} })`
    const globals = { body: () => new Response(stream) }
    const prefix = await sandbox.prepare({ id: `own body ${how}`, code: `${code}; export default value`, globals })
    let begin = 0
    const run = admitted(() => {
      begin = performance.now()
      return how === 'run()'
        ? sandbox.run({ code: `${code}; export default value`, globals, call: { export: 'default' } })
        : prefix.call({ export: 'default' })
    })
    await expect(run).rejects.toThrow('this host refuses the value')
    await vi.waitFor(() => expect(cancel).toHaveBeenCalledTimes(1), { timeout: 15_000, interval: 50 })
    expect(cancelledAt() - begin).toBeGreaterThan(9_000)
    await expectReleasedOnce(cancel)
    await prefix.dispose()
  }, 50_000)
})

test.each(['run()', 'call()'])('%s: a body among the arguments is cancelled when the run is given up before it is sent', async (how) => {
  const prefix = await sandbox.prepare({ id: `given up ${how}`, code: 'export default () => 1' })
  const cancel = vi.fn()
  // More than is read ahead, and never closed.
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(new Uint8Array(128 * 1024))
    },
    cancel,
  })
  const abort = new AbortController()
  const args = [new Response(body)]
  const sent = [vi.spyOn(RuntimeIpcClient.prototype, 'runRawCode'), vi.spyOn(RuntimeIpcClient.prototype, 'prefixRun')]
  const run = how === 'run()'
    ? sandbox.run({ code: 'export default () => 1', call: { export: 'default', args }, signal: abort.signal })
    : prefix.call({ export: 'default', args, signal: abort.signal })
  abort.abort()
  expect(await run).toMatchObject({ status: 'aborted' })
  expect(cancel).toHaveBeenCalledTimes(1)
  for (const send of sent) {
    expect(send).not.toHaveBeenCalled()
    send.mockRestore()
  }
  await prefix.dispose()
})
