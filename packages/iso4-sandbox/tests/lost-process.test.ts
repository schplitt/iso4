/**
 * What a lost connection or a dead sandbox process turns into.
 */

import { Buffer } from 'node:buffer'
import { execFileSync } from 'node:child_process'
import type { ChildProcess } from 'node:child_process'
import { EventEmitter, once } from 'node:events'
import { existsSync } from 'node:fs'
import { chmod, mkdtemp, rename, rm, writeFile } from 'node:fs/promises'
import { createServer } from 'node:net'
import type { Socket } from 'node:net'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import process from 'node:process'
import { afterAll, beforeAll, describe, expect, onTestFinished, test, vi } from 'vitest'
import { resolveRuntimeBinary } from '../src/binary.js'
import { ConnectionLostError, HandshakeError, HandshakeTimeoutError, RuntimeIpcClient } from '../src/client.js'
import type { RunAttempt } from '../src/client.js'
import type { CallResult, RunResult, Sandbox, SandboxOptions } from '../src/index.js'
import {
  FrameReader,
  HelloStatus,
  RustToTsMessageTypes,
  TsToRustMessageTypes,
  VERSION,
  encodeHelloPayload,
  encodeRustToTsFrame,
} from '../src/ipc.js'
import { serializationProbe } from '../src/v8-codec.js'
import { DESCRIPTOR_TOKEN_LEN } from '../src/web-codec.js'
import { startSandbox } from './start-sandbox.js'

type AnyResult = RunResult | CallResult

// Starting a process takes a slow machine many seconds: the limit is only for a hang.
vi.setConfig({ testTimeout: 60_000 })

const SPIN = 'await mark(); while (true) {}'
// Its second call comes from the turn of the loop: nothing of this run waits for a core any more.
const SPIN_ALONE = 'await mark(); looping(); while (true) {}'
const SPIN_LIMITS = { cpuTimeMs: 60_000, wallTimeMs: 60_000 }

let dir: string
let oneCore: string

beforeAll(async () => {
  dir = await mkdtemp(join(tmpdir(), 'iso4-lost-process-test-'))
  // One core, so a spinning run keeps every other run waiting for its first turn.
  oneCore = join(dir, 'one-core.sh')
  await writeFile(oneCore, `#!/bin/sh\nexec '${resolveRuntimeBinary()}' "$@" --cores 1\n`)
  await chmod(oneCore, 0o755)
})

afterAll(async () => {
  await rm(dir, { recursive: true, force: true })
})

async function sleep(ms: number): Promise<void> {
  await new Promise((resolve) => {
    setTimeout(resolve, ms)
  })
}

interface Internals {
  proc: ChildProcess
  exit: { exitedAfterLoss: (connection: object) => Promise<boolean>, pending: Set<unknown> }
  exitHook: () => void
  socketPath: string
  pool: { connections: { connect: () => Promise<RuntimeIpcClient> } }
}

function internals(sandbox: Sandbox): Internals {
  return sandbox as unknown as Internals
}

function gate(): { passed: Promise<void>, open: () => void } {
  let open!: () => void
  const passed = new Promise<void>((resolve) => {
    open = resolve
  })
  // A failed test leaves nobody waiting.
  onTestFinished(open)
  return { passed, open }
}

/**
 * `passed`, or an error once `run` ends before it.
 * @param passed
 * @param run
 */
async function reached(passed: Promise<void>, run: Promise<unknown>): Promise<void> {
  let timer: ReturnType<typeof setTimeout> | undefined
  const late = new Promise<never>((_resolve, reject) => {
    timer = setTimeout(() => reject(new Error('neither the gate nor the run in 30 s')), 30_000)
  })
  try {
    await Promise.race([passed, late, run.then((result) => {
      throw new Error(`the run ended first: ${JSON.stringify(result)}`)
    })])
  } finally {
    clearTimeout(timer)
  }
}

/**
 * For the rest of the test the wait for an exit does not run out; every other
 * timer goes on.
 */
function holdExitWait(): void {
  const set = globalThis.setTimeout
  const spy = vi.spyOn(globalThis, 'setTimeout').mockImplementation(
    ((run: () => void, ms?: number) => set(ms === 500 ? () => {} : run, ms)) as typeof setTimeout,
  )
  onTestFinished(() => spy.mockRestore())
}

/**
 * Wait until `holds`, without a timer.
 * @param holds
 */
async function until(holds: () => boolean): Promise<void> {
  const giveUp = performance.now() + 30_000
  while (!holds()) {
    if (performance.now() > giveUp)
      throw new Error(`never: ${holds}`)
    await new Promise((resolve) => {
      setImmediate(resolve)
    })
  }
}

/**
 * Wait until the process has taken so many runs, those waiting for a core included.
 * @param sandbox
 * @param runs
 */
async function activeRuns(sandbox: Sandbox, runs: number): Promise<void> {
  await vi.waitFor(async () => expect((await sandbox.stats()).activeRuns).toBe(runs), { timeout: 10_000, interval: 5 })
}

async function endSandbox(sandbox: Sandbox): Promise<void> {
  // A stopped process would never see the kill.
  internals(sandbox).proc.kill('SIGCONT')
  await sandbox.dispose()
}

/**
 * A sandbox the test disposes of itself; ended after the test in any case.
 * @param options
 */
async function ownSandbox(options?: SandboxOptions): Promise<Sandbox> {
  const sandbox = await startSandbox(options)
  onTestFinished(() => endSandbox(sandbox))
  return sandbox
}

async function withSandbox<T>(options: SandboxOptions, fn: (sandbox: Sandbox) => Promise<T>): Promise<T> {
  const sandbox = await startSandbox(options)
  try {
    return await fn(sandbox)
  } finally {
    await endSandbox(sandbox)
  }
}

/**
 * Stop the process and wait until it no longer runs: the signal takes a
 * moment, and until then it still answers.
 * @param proc
 */
async function paused(proc: ChildProcess): Promise<void> {
  proc.kill('SIGSTOP')
  await vi.waitFor(() => {
    expect(execFileSync('ps', ['-o', 'state=', '-p', String(proc.pid)], { encoding: 'utf8' })).toMatch(/^T/)
  }, { timeout: 5_000, interval: 5 })
  await sleep(20)
}

/**
 * A new run works. What ended runs left behind may still wait for a core on a
 * busy machine, and the runtime refuses new runs until it is done.
 * @param sandbox
 */
async function expectNextRun(sandbox: Sandbox): Promise<void> {
  const giveUp = performance.now() + 10_000
  let next = await sandbox.run({ code: 'export default 1' })
  while (next.status === 'failed' && next.error.code === 'ERR_CAPACITY_CPU' && performance.now() < giveUp) {
    await sleep(5)
    next = await sandbox.run({ code: 'export default 1' })
  }
  expect(next).toMatchObject({ ok: true })
}

async function killed(sandbox: Sandbox): Promise<void> {
  const { proc } = internals(sandbox)
  const exit = new Promise((resolve) => {
    proc.once('exit', resolve)
  })
  proc.kill('SIGKILL')
  await exit
}

/**
 * The next run opens a new connection.
 * @param sandbox
 */
async function dropConnections(sandbox: Sandbox): Promise<void> {
  for (const { client } of openConnections(sandbox).splice(0))
    await client.dispose()
}

function openConnections(sandbox: Sandbox): { client: RuntimeIpcClient & { socket: Socket } }[] {
  return (internals(sandbox).pool.connections as unknown as { connections: { client: RuntimeIpcClient & { socket: Socket } }[] }).connections
}

/**
 * Point the sandbox's next run connections at a stand-in runtime that
 * completes the handshake and then does what `handler` says. The real
 * process stays alive. A handler that fails ends its connection, and `close`
 * throws its error.
 * @param sandbox
 * @param handler
 */
async function reroute(
  sandbox: Sandbox,
  handler: (socket: Socket, reader: FrameReader) => Promise<void>,
): Promise<{ restore: () => void, close: () => Promise<void> }> {
  const { pool: { connections } } = internals(sandbox)
  const real = connections.connect
  const sockets: Socket[] = []
  const handlers: Promise<void>[] = []
  const failures: unknown[] = []
  const gone = new Error('the host closed the connection')
  const socketPath = join(dir, `${crypto.randomUUID().slice(0, 8)}.sock`)
  // Once paused, a stand-in reads at most one chunk more, whatever the socket holds.
  const server = createServer({ highWaterMark: 1 }, (socket) => {
    sockets.push(socket)
    socket.on('error', () => {})
    const reader = new FrameReader()
    socket.on('data', (chunk) => reader.push(chunk))
    socket.on('close', () => reader.close(gone))
    handlers.push((async () => {
      await reader.readFrame() // Authenticate
      socket.write(encodeRustToTsFrame(
        RustToTsMessageTypes.Hello,
        encodeHelloPayload({ status: HelloStatus.Ok, version: VERSION, childId: 1n, kind: 0, probe: serializationProbe(), message: '' }),
      ))
      await handler(socket, reader)
    })().catch((error) => {
      if (error !== gone)
        failures.push(error)
      socket.destroy()
    }))
  })
  await new Promise<void>((resolve) => {
    server.listen(socketPath, resolve)
  })
  let ended: Promise<void> | undefined
  const end = async (): Promise<void> => {
    ended ??= new Promise((resolve) => {
      server.close(() => resolve())
      for (const socket of sockets)
        socket.destroy()
    })
    await ended
  }
  // Also when the test fails before it closes this.
  onTestFinished(end)
  connections.connect = () => RuntimeIpcClient.connect({
    socketPath,
    descriptorToken: new Uint8Array(DESCRIPTOR_TOKEN_LEN),
  })
  return {
    restore: () => {
      connections.connect = real
    },
    close: async () => {
      await end()
      // A handler still at a gate of its test would hang here: open it first.
      await Promise.all(handlers)
      if (failures.length > 0)
        throw failures[0]
    },
  }
}

/**
 * The run id a `Run` frame leads with.
 * @param reader
 */
async function readRun(reader: FrameReader): Promise<Buffer> {
  const { messageType, payload } = await reader.readFrame()
  expect(messageType).toBe(TsToRustMessageTypes.Run)
  return Buffer.from(payload.buffer, payload.byteOffset, 4)
}

/**
 * A readable `Result` of a run that failed.
 * @param runId
 */
function failedResult(runId: Uint8Array): Buffer {
  const text = (value: string): Buffer => Buffer.concat([Buffer.from([0, 0, 0, value.length]), Buffer.from(value)])
  return encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.concat([
    runId,
    Buffer.from([0, 0, 0, 0, 0, 0, 1]), // no allowance, a failure
    text('ERR_SYNTAX'),
    text('SyntaxError'),
    text('no'),
    Buffer.alloc(42), // no stack, no fields, no logs, no times
  ]))
}

/**
 * Runs that lose their process or its messages, and the code they get.
 */
const outcomes: Record<string, { code: string, result: () => Promise<AnyResult> }> = {
  'a frame nobody asked for': {
    code: 'ERR_PROTOCOL_DESYNC',
    result: () => withSandbox({}, async (sb) => {
      const stand = await reroute(sb, async (socket, reader) => {
        await readRun(reader)
        socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.from([0, 0, 0, 99, 0, 0, 0, 0])))
      })
      const result = await sb.run({ code: 'export default 1' })
      await stand.close()
      return result
    }),
  },
  'bytes the host cannot read': {
    code: 'ERR_PROTOCOL_DESYNC',
    result: () => withSandbox({}, async (sb) => {
      const stand = await reroute(sb, async (socket, reader) => {
        await readRun(reader)
        socket.write(Buffer.alloc(4)) // a frame of length zero
      })
      const result = await sb.run({ code: 'export default 1' })
      await stand.close()
      return result
    }),
  },
  'a connection the living process closed': {
    code: 'ERR_CHILD_UNREACHABLE',
    result: () => withSandbox({}, async (sb) => {
      const stand = await reroute(sb, async (socket, reader) => {
        await readRun(reader)
        socket.end()
      })
      const result = await sb.run({ code: 'export default 1' })
      expect(internals(sb).proc.exitCode).toBeNull()
      await stand.close()
      return result
    }),
  },
  'run(): a dead process': {
    code: 'ERR_CHILD_CRASHED',
    result: () => withSandbox({}, async (sb) => {
      expect((await sb.run({ code: 'export default 1' })).ok).toBe(true)
      await killed(sb)
      return sb.run({ code: 'export default 1' })
    }),
  },
  'call(): a dead process': {
    code: 'ERR_CHILD_CRASHED',
    result: () => withSandbox({}, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      await killed(sb)
      return prefix.call({ export: 'default' })
    }),
  },
}

describe('a run that loses its process or its messages', () => {
  test.each(Object.entries(outcomes))('%s', async (_name, { code, result }) => {
    expect(await result()).toMatchObject({ status: 'failed', ok: false, error: { code } })
  })
})

describe('a sandbox process that dies', () => {
  const ROUNDS = 5

  test('fails the run it was in and one still waiting', async () => {
    for (let round = 0; round < ROUNDS; round++) {
      await withSandbox({ binaryPath: oneCore, maxConcurrentRuns: 4 }, async (sb) => {
        const { passed, open } = gate()
        const running = sb.run({
          code: SPIN,
          globals: {
            mark: async () => {
              open()
              await new Promise(() => {})
            },
          },
          limits: SPIN_LIMITS,
        })
        await reached(passed, running)
        internals(sb).proc.kill('SIGKILL')
        expect(await running).toMatchObject({ status: 'failed', error: { code: 'ERR_CHILD_CRASHED' } })
      })
      await withSandbox({ binaryPath: oneCore, maxConcurrentRuns: 4 }, async (sb) => {
        const { passed, open } = gate()
        const running = sb.run({ code: SPIN_ALONE, globals: { mark: () => {}, looping: open }, limits: SPIN_LIMITS })
        await reached(passed, running)
        const waiting = sb.run({ code: 'export default 1' })
        waiting.catch(() => {})
        await activeRuns(sb, 2)
        await sleep(round % 5)
        internals(sb).proc.kill('SIGKILL')
        expect(await running).toMatchObject({ status: 'failed', error: { code: 'ERR_CHILD_CRASHED' } })
        expect(await waiting).toMatchObject({ status: 'failed', error: { code: 'ERR_CHILD_CRASHED' } })
      })
    }
  }, 120_000)

  test('prefix.call(): the same', async () => {
    for (let round = 0; round < ROUNDS; round++) {
      await withSandbox({ binaryPath: oneCore, maxConcurrentRuns: 4 }, async (sb) => {
        const { passed, open } = gate()
        const spin = await sb.prepare({ id: 'spin', code: `export default async () => { ${SPIN_ALONE} }`, globals: { mark: () => {}, looping: open } })
        const other = await sb.prepare({ id: 'other', code: 'export default () => 1' })
        const running = spin.call({ export: 'default', limits: SPIN_LIMITS })
        await reached(passed, running)
        const waiting = other.call({ export: 'default' })
        waiting.catch(() => {})
        await activeRuns(sb, 2)
        await sleep(round % 5)
        internals(sb).proc.kill('SIGKILL')
        expect(await running).toMatchObject({ status: 'failed', error: { code: 'ERR_CHILD_CRASHED' } })
        expect(await waiting).toMatchObject({ status: 'failed', error: { code: 'ERR_CHILD_CRASHED' } })
      })
    }
  }, 120_000)

  test('before it read the runs: the same', async () => {
    for (let round = 0; round < ROUNDS; round++) {
      await withSandbox({}, async (sb) => {
        const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
        // Open the connection first; a stopped process reads nothing from it.
        expect((await prefix.call({ export: 'default' })).ok).toBe(true)
        const { proc } = internals(sb)
        await paused(proc)
        const runs = [sb.run({ code: 'export default 1' }), prefix.call({ export: 'default' })]
        // Both are in the socket.
        const { client } = openConnections(sb)[0]!
        await until(() => client.load === 2 && client.socket.writableLength === 0)
        proc.kill('SIGKILL')
        for (const run of runs)
          expect(await run).toMatchObject({ status: 'failed', error: { code: 'ERR_CHILD_CRASHED' } })
      })
    }
  }, 120_000)

  test('dispose() after the process died cleans up like any other', async () => {
    const sb = await ownSandbox()
    const { exitHook, socketPath } = internals(sb)
    await killed(sb)
    expect(sb.alive).toBe(false)
    expect(process.listeners('exit')).toContain(exitHook)
    expect(existsSync(dirname(socketPath))).toBe(true)
    await sb.dispose()
    expect(process.listeners('exit')).not.toContain(exitHook)
    expect(existsSync(dirname(socketPath))).toBe(false)
    await expect(sb.run({ code: 'export default 1' })).rejects.toThrow(/disposed/)
  })

  test('prepare() and readExports() still throw', async () => {
    await withSandbox({}, async (sb) => {
      await killed(sb)
      await expect(sb.prepare({ id: 'p', code: 'export default 1' })).rejects.toThrow()
      await expect(sb.readExports({ code: 'export default 1' })).rejects.toThrow()
    })
  })
})

describe('a sandbox process that exits with a code', () => {
  test('is ERR_CHILD_CRASHED and names the code', async () => {
    // The runtime itself only ends by a signal here, so a shell around it takes the signal,
    // ends the runtime and exits with 3.
    const binaryPath = join(dir, 'exits-with-3.sh')
    await writeFile(binaryPath, `#!/bin/sh\ntrap 'kill -KILL $!; wait $!; exit 3' TERM\n'${resolveRuntimeBinary()}' "$@" &\nwait\n`)
    await chmod(binaryPath, 0o755)
    await withSandbox({ binaryPath }, async (sb) => {
      const { proc } = internals(sb)
      const exit = once(proc, 'exit')
      proc.kill('SIGTERM')
      await exit
      expect(await sb.run({ code: 'export default 1' })).toMatchObject({
        status: 'failed',
        error: { code: 'ERR_CHILD_CRASHED', name: 'Error', message: expect.stringContaining('exit code 3') },
      })
    })
  })
})

describe('a connection lost while the process lives', () => {
  test('a hard abort nobody answers takes the other runs with it as ERR_CHILD_UNREACHABLE', async () => {
    await withSandbox({ maxConcurrentRuns: 4 }, async (sb) => {
      const spinning = gate()
      const parked = gate()
      const hard = new AbortController()
      // First, while no other run can hold its core.
      const other = sb.run({
        code: 'await mark(); await new Promise(() => {})',
        globals: { mark: parked.open },
      })
      await reached(parked.passed, other)
      const aborted = sb.run({
        code: SPIN_ALONE,
        globals: { mark: () => {}, looping: spinning.open },
        limits: SPIN_LIMITS,
        hardAbortSignal: hard.signal,
      })
      await reached(spinning.passed, aborted)
      const { proc } = internals(sb)
      await paused(proc)
      hard.abort()

      expect(await aborted).toMatchObject({ status: 'aborted', error: { code: 'ERR_ABORTED' } })
      expect(await other).toMatchObject({ status: 'failed', error: { code: 'ERR_CHILD_UNREACHABLE' } })
      expect(proc.exitCode).toBeNull()
      expect(proc.signalCode).toBeNull()

      proc.kill('SIGCONT')
      await expectNextRun(sb)
    })
  })

  test('a connection given up after a hard abort does not wait for the process to exit', async () => {
    await withSandbox({ maxConcurrentRuns: 4 }, async (sb) => {
      // Whoever waits for the exit sees the process gone.
      const { exit } = internals(sb)
      const waited = vi.spyOn(exit, 'exitedAfterLoss').mockResolvedValue(true)
      const sent = gate()
      const stand = await reroute(sb, async (_socket, reader) => {
        await readRun(reader)
        await readRun(reader)
        sent.open()
      })
      const hard = new AbortController()
      const aborted = sb.run({ code: 'export default 1', hardAbortSignal: hard.signal })
      const other = sb.run({ code: 'export default 1' })
      await sent.passed
      hard.abort()
      expect(await aborted).toMatchObject({ status: 'aborted' })
      expect(await other).toMatchObject({
        status: 'failed',
        error: { code: 'ERR_CHILD_UNREACHABLE', message: expect.stringContaining('an aborted run got no answer') },
      })
      expect(waited).not.toHaveBeenCalled()
      await stand.close()
    })
  })

  test.each([
    ['a teardown', 'ERR_CHILD_UNREACHABLE'],
    ['a desync', 'ERR_PROTOCOL_DESYNC'],
  ])('%s ends every run of the connection, also one never sent', async (how, code) => {
    await withSandbox({ maxConcurrentRuns: 4 }, async (sb) => {
      const sent = gate()
      const lose = gate()
      const stand = await reroute(sb, async (socket, reader) => {
        await readRun(reader)
        await readRun(reader)
        // What comes next stays in the socket, and then in the host.
        socket.pause()
        sent.open()
        await lose.passed
        socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.from([0, 0, 0, 99, 0, 0, 0, 0])))
      })
      const hard = new AbortController()
      const first = sb.run({ code: 'export default 1', hardAbortSignal: hard.signal })
      const second = sb.run({ code: 'export default 1' })
      await sent.passed
      const large = sb.run({ code: `export default 1 //${'x'.repeat(16 * 1024 * 1024)}` })
      const behind = sb.run({ code: 'export default 1' })
      // The large one is under way, and the last one lies behind it.
      const { client } = openConnections(sb)[0]!
      await until(() => client.load === 4 && client.socket.writableLength > 16 * 1024 * 1024 / 2)
      if (how === 'a teardown')
        hard.abort()
      else
        lose.open()

      expect(await first).toMatchObject({ error: { code: how === 'a teardown' ? 'ERR_ABORTED' : code } })
      expect(await second).toMatchObject({ status: 'failed', error: { code } })
      expect(await large).toMatchObject({ status: 'failed', error: { code } })
      expect(await behind).toMatchObject({ status: 'failed', error: { code } })
      lose.open()
      await stand.close()
    })
  })

  test.each([
    ['run()', 'nothing'],
    ['run()', 'the result of the other run'],
    ['call()', 'nothing'],
    ['call()', 'the result of the other run'],
  ])('%s: a result that cannot be read ends the connection and every run on it, with %s right behind it', async (how, behind) => {
    await withSandbox({ maxConcurrentRuns: 4 }, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      await dropConnections(sb)
      const stand = await reroute(sb, async (socket, reader) => {
        const first = await reader.readFrame()
        const second = await reader.readFrame()
        socket.write(Buffer.concat([
          encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.concat([first.payload.subarray(0, 4), Buffer.from('nonsense')])),
          behind === 'nothing' ? Buffer.alloc(0) : failedResult(second.payload.subarray(0, 4)),
        ]))
      })
      const start = () => how === 'run()' ? sb.run({ code: 'export default 1' }) : prefix.call({ export: 'default' })
      for (const result of await Promise.all([start(), start()]))
        expect(result).toMatchObject({ status: 'failed', error: { code: 'ERR_PROTOCOL_DESYNC', message: expect.stringContaining('unreadable result') } })
      stand.restore()
      expect((await start()).ok).toBe(true)
      await stand.close()
    })
  })

  test.each([
    ['run()', 'a lost connection', 'ERR_CHILD_UNREACHABLE'],
    ['call()', 'a lost connection', 'ERR_CHILD_UNREACHABLE'],
    ['run()', 'an unreadable result', 'ERR_PROTOCOL_DESYNC'],
    ['call()', 'an unreadable result', 'ERR_PROTOCOL_DESYNC'],
    ['run()', 'a connection that does not open', 'ERR_CHILD_UNREACHABLE'],
    ['call()', 'a connection that does not open', 'ERR_CHILD_UNREACHABLE'],
  ])('%s after %s: the result says how long the run had waited for its slot', async (how, what, code) => {
    await withSandbox({ maxConcurrentRuns: 1 }, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      await dropConnections(sb)
      const { pool } = internals(sb)
      const [reading, answer] = [gate(), gate()]
      let admitted = 0
      const { slots } = pool as unknown as { slots: { acquire: (...args: unknown[]) => Promise<number | undefined> } }
      const acquire = slots.acquire.bind(slots)
      slots.acquire = async (...args) => {
        const waited = await acquire(...args)
        admitted = performance.now()
        return waited
      }
      const unreadable = (runId: Uint8Array): Buffer =>
        encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.concat([runId, Buffer.from('nonsense')]))
      const readId = async (reader: FrameReader): Promise<Uint8Array> => (await reader.readFrame()).payload.subarray(0, 4)
      const stand = await reroute(sb, async (socket, reader) => {
        const first = await readId(reader)
        reading.open()
        await answer.passed
        if (what === 'a connection that does not open') {
          pool.connections.connect = async () => {
            await sleep(20)
            throw new ConnectionLostError(new Error('no process'))
          }
          // Ends this connection, so the next run opens one.
          socket.write(unreadable(first))
          return
        }
        socket.write(failedResult(first))
        const second = await readId(reader)
        await sleep(20)
        if (what === 'an unreadable result')
          socket.write(unreadable(second))
        else
          socket.destroy()
      })
      const start = () => how === 'run()' ? sb.run({ code: 'export default 1' }) : prefix.call({ export: 'default' })
      const first = start()
      await reading.passed
      const asked = performance.now()
      const second = start()
      await vi.waitFor(() => expect((pool as unknown as { queueDepth: number }).queueDepth).toBe(1))
      await sleep(20)
      answer.open()
      const ended = await first
      expect(ended).not.toHaveProperty('queueWaitMs')
      if (what !== 'a connection that does not open')
        expect(ended).toMatchObject({ error: { code: 'ERR_SYNTAX' } })
      const result = await second
      expect(result).toMatchObject({ status: 'failed', error: { code } })
      const { queueWaitMs } = result as { queueWaitMs?: number }
      expect(queueWaitMs).toBeGreaterThanOrEqual(15)
      // What came after it had its slot does not count.
      expect(queueWaitMs).toBeLessThanOrEqual(admitted - asked)
      await stand.close()
    })
  })

  test('a result that cannot be read ends the other run too before the host hears that its request went out', async () => {
    await withSandbox({ maxConcurrentRuns: 4 }, async (sb) => {
      await dropConnections(sb)
      const answered = gate()
      const written = gate()
      const stand = await reroute(sb, async (socket, reader) => {
        const [first, second] = [await readRun(reader), await readRun(reader)]
        socket.write(Buffer.concat([
          encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.concat([first, Buffer.from('nonsense')])),
          failedResult(second),
        ]), () => answered.open())
      })
      const { connections } = internals(sb).pool
      const connect = connections.connect
      connections.connect = async () => {
        const client = await connect()
        const { socket } = client as unknown as { socket: Socket }
        const write = socket.write.bind(socket)
        socket.write = ((frame: Buffer, done: (error?: Error | null) => void) => write(frame, (error) => {
          written.passed.then(() => done(error)).catch(done)
        })) as Socket['write']
        return client
      }
      const runs = [sb.run({ code: 'export default 1' }), sb.run({ code: 'export default 1' })]
      await answered.passed
      const { client } = openConnections(sb)[0]!
      await vi.waitFor(() => expect((client as unknown as { runs: Map<number, unknown> }).runs.size).toBe(0), { timeout: 30_000, interval: 1 })
      written.open()
      for (const result of await Promise.all(runs))
        expect(result).toMatchObject({ status: 'failed', error: { code: 'ERR_PROTOCOL_DESYNC', message: expect.stringContaining('unreadable result') } })
      await stand.close()
    })
  })

  test('a connection that fails to open because of dispose() throws with the cause', async () => {
    const sb = await ownSandbox()
    const { connections } = internals(sb).pool
    const connecting = gate()
    const fail = gate()
    connections.connect = async () => {
      connecting.open()
      await fail.passed
      throw new ConnectionLostError(new Error('no process'))
    }
    const run = sb.run({ code: 'export default 1' }).catch((error: unknown) => error)
    await connecting.passed
    const disposed = sb.dispose()
    fail.open()
    await disposed
    expect(await run).toMatchObject({ message: 'runtime is disposed', cause: { message: 'no process' } })
  })

  test('dispose() while a run opens its connection throws', async () => {
    const sb = await ownSandbox({ maxConcurrentRuns: 4 })
    const { proc, pool } = internals(sb)
    await dropConnections(sb)
    await paused(proc)
    const runs = [1, 2].map(() => sb.run({ code: 'export default 1' }))
    const settled = Promise.allSettled(runs)
    // One opens the connection, the other waits for a place on it.
    const { waiters } = pool.connections as unknown as { waiters: unknown[] }
    await until(() => waiters.length === 1)
    const disposed = sb.dispose()
    proc.kill('SIGCONT')
    await disposed
    for (const run of await settled)
      expect(run).toMatchObject({ status: 'rejected' })
  })

  test('an unanswered greeting is ERR_CHILD_UNREACHABLE for a run and throws from prepare()', async () => {
    await withSandbox({ maxConcurrentRuns: 4 }, async (sb) => {
      await paused(internals(sb).proc)
      const [run, prepared] = await Promise.allSettled([
        sb.run({ code: 'export default 1' }),
        sb.prepare({ id: 'p', code: 'export default 1' }),
      ])
      expect(run).toMatchObject({
        status: 'fulfilled',
        value: {
          status: 'failed',
          error: { code: 'ERR_CHILD_UNREACHABLE', message: expect.stringContaining('did not answer the handshake') },
        },
      })
      expect(prepared.status).toBe('rejected')
    })
  })

  test('a process that exits just after its greeting ran out is ERR_CHILD_CRASHED', async () => {
    await withSandbox({}, async (sb) => {
      const { pool: { connections }, exit } = internals(sb)
      await dropConnections(sb)
      connections.connect = () => Promise.reject(new HandshakeTimeoutError('did not answer'))
      // The exit comes first.
      holdExitWait()
      const run = sb.run({ code: 'export default 1' })
      await until(() => exit.pending.size === 1)
      await killed(sb)
      expect(await run).toMatchObject({
        status: 'failed',
        error: { code: 'ERR_CHILD_CRASHED' },
      })
    })
  })

  test.each([
    ['another version', new HandshakeError('version mismatch', 'ERR_VERSION_MISMATCH')],
    ['another value format', new HandshakeError('V8 serialization format mismatch')],
  ])('a run whose new connection meets %s throws', async (_what, error) => {
    await withSandbox({ maxConcurrentRuns: 4 }, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      const { connections } = internals(sb).pool
      await dropConnections(sb)
      connections.connect = () => Promise.reject(error)
      await expect(sb.run({ code: 'export default 1' })).rejects.toBe(error)
      await expect(prefix.call({ export: 'default' })).rejects.toBe(error)
    })
  })

  test.each([
    ['run()', 'signal', new HandshakeTimeoutError('did not answer')],
    ['run()', 'hardAbortSignal', new ConnectionLostError(new Error('no process'))],
    ['call()', 'signal', new ConnectionLostError(new Error('no process'))],
    ['call()', 'hardAbortSignal', new HandshakeTimeoutError('did not answer')],
  ] as const)('%s aborted by %s while its connection opens, which then fails, is aborted', async (how, by, error) => {
    await withSandbox({ maxConcurrentRuns: 4 }, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      const { connections } = internals(sb).pool
      await dropConnections(sb)
      const connecting = gate()
      const fail = gate()
      connections.connect = async () => {
        connecting.open()
        await fail.passed
        throw error
      }
      const controller = new AbortController()
      const options = { [by]: controller.signal }
      const run = how === 'run()'
        ? sb.run({ code: 'export default 1', ...options })
        : prefix.call({ export: 'default', ...options })
      await connecting.passed
      controller.abort('enough')
      fail.open()
      expect(await run).toMatchObject({ status: 'aborted', reason: 'enough' })
    })
  })

  test.each(['run()', 'call()'])('%s whose connection does not open stays failed when the cancel() of its own body aborts it', async (how) => {
    await withSandbox({}, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export const f = () => 1' })
      const { connections } = internals(sb).pool
      await dropConnections(sb)
      connections.connect = () => Promise.reject(new ConnectionLostError(new Error('no process')))
      const controller = new AbortController()
      const cancelled = vi.fn(() => controller.abort('mine'))
      // Longer than what is read ahead, so it crosses as a stream.
      const body = new ReadableStream({ pull: (c) => c.enqueue(new Uint8Array(64 * 1024)), cancel: cancelled })
      const call = { export: 'f', args: [new Response(body)] }
      const { signal } = controller
      const run = how === 'run()' ? sb.run({ code: 'export const f = () => 1', call, signal }) : prefix.call({ ...call, signal })
      expect(await run).toMatchObject({ status: 'failed', error: { code: 'ERR_CHILD_UNREACHABLE' } })
      expect(cancelled).toHaveBeenCalledOnce()
    })
  })

  test.each([
    ['run()', 'signal'],
    ['call()', 'hardAbortSignal'],
  ] as const)('%s aborted by %s only after its connection was lost is not aborted', async (how, by) => {
    await withSandbox({ maxConcurrentRuns: 4 }, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      const { connections } = internals(sb).pool
      await dropConnections(sb)
      const controller = new AbortController()
      const connect = connections.connect
      connections.connect = async () => {
        const client = await connect()
        const lost = async (...args: unknown[]): Promise<never> => {
          const { attempt } = args.at(-1) as { attempt: RunAttempt }
          attempt.lost = new ConnectionLostError(new Error('gone'))
          controller.abort('too late')
          throw attempt.lost
        }
        return Object.assign(client, { runRawCode: lost, prefixRun: lost })
      }
      const options = { [by]: controller.signal }
      const run = how === 'run()'
        ? sb.run({ code: 'export default 1', ...options })
        : prefix.call({ export: 'default', ...options })
      expect(await run).toMatchObject({ status: 'failed', error: { code: 'ERR_CHILD_UNREACHABLE' } })
      expect(controller.signal.aborted).toBe(true)
    })
  })

  test('a connection that cannot be opened names the cause', async () => {
    await withSandbox({}, async (sb) => {
      const { socketPath } = internals(sb)
      await rename(socketPath, `${socketPath}.away`)
      expect(await sb.run({ code: 'export default 1' })).toMatchObject({
        status: 'failed',
        error: { code: 'ERR_CHILD_UNREACHABLE', name: 'Error', message: expect.stringContaining('ENOENT') },
      })
      await expect(sb.prepare({ id: 'p', code: 'export default 1' })).rejects.toMatchObject({
        code: 'ENOENT',
        syscall: 'connect',
        address: socketPath,
        errno: expect.any(Number),
      })
      await rename(`${socketPath}.away`, socketPath)
      expect((await sb.run({ code: 'export default 1' })).ok).toBe(true)
    })
  })

  test.each(['run()', 'call()'])('%s: an argument that fails with the lost connection of another sandbox throws that error', async (how) => {
    await withSandbox({}, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      const lost = new ConnectionLostError(new Error('another sandbox'))
      const args = [new Response(new ReadableStream({ start: (c) => c.error(lost) }))]
      const failed = how === 'run()'
        ? sb.run({ code: 'export default () => 1', call: { export: 'default', args } })
        : prefix.call({ export: 'default', args })
      expect(await failed.then((result) => result, (error: unknown) => error)).toBe(lost)
      expect((await prefix.call({ export: 'default' })).ok).toBe(true)
    })
  })

  test.each(['run()', 'call()'])('%s: options that throw the lost connection of another sandbox throw that error', async (how) => {
    await withSandbox({}, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      const lost = new ConnectionLostError(new Error('another sandbox'))
      let reads = 0
      const failed = how === 'run()'
        ? sb.run({
            get code(): string {
              throw lost
            },
          })
        : prefix.call({
            export: 'default',
            // The checks read it twice, the last read is the one for the request.
            get limits(): Record<string, never> | undefined {
              reads++
              if (reads > 2)
                throw lost
              return undefined
            },
          } as Parameters<typeof prefix.call>[0])
      expect(await failed.then((result) => result, (error: unknown) => error)).toBe(lost)
    })
  })

  test('the wait for an exit does not hold up a new run, and dispose() ends it', async () => {
    const sb = await ownSandbox({ maxConcurrentRuns: 1 })
    const arrived = gate()
    const lose = gate()
    const stand = await reroute(sb, async (socket, reader) => {
      await readRun(reader)
      arrived.open()
      await lose.passed
      socket.end()
    })
    const order: string[] = []
    const lost = sb.run({ code: 'export default 1' }).then((result) => {
      order.push('lost')
      return result
    })
    // It gives its slot back before it waits.
    const next = sb.run({ code: 'export default 1' }).then((result) => {
      order.push('next')
      return result
    })
    await arrived.passed
    stand.restore()
    holdExitWait()
    lose.open()
    expect((await next).ok).toBe(true)
    await until(() => internals(sb).exit.pending.size === 1)
    expect(order).toEqual(['next'])
    await sb.dispose()
    expect(await lost).toMatchObject({ error: { code: 'ERR_CHILD_UNREACHABLE' } })
    await stand.close()
  })

  test('dispose() during a run still throws, also with a host answer on its way', async () => {
    for (const answers of [false, true]) {
      const sb = await ownSandbox()
      const { passed, open } = gate()
      let written: (() => void) | undefined
      const run = sb.run({
        code: 'await mark(); await new Promise(() => {})',
        globals: {
          mark: async () => {
            if (answers) {
              // The answer is being written from here on.
              openConnections(sb)[0]!.client.socket._write = (_chunk, _encoding, done) => {
                written = done
                open()
              }
              return
            }
            open()
            await new Promise(() => {})
          },
        },
      })
      run.catch(() => {})
      await reached(passed, run)
      await sb.dispose()
      await expect(run).rejects.toThrow('socket closed')
      written?.()
    }
  })
})

describe('the wait for the exit after a loss', () => {
  interface ExitWatch {
    exitedAfterLoss: (connection: object) => Promise<boolean>
    end: () => void
    pending: Set<unknown>
  }
  type FakeProcess = EventEmitter & { exitCode: number | null, signalCode: string | null }

  /**
   * The watch of a process that is not there, on timers that stand still.
   * @param fn
   */
  async function withWatch(fn: (watch: ExitWatch, proc: FakeProcess) => Promise<void>): Promise<void> {
    await withSandbox({}, async (sb) => {
      const { constructor: Watch } = (sb as unknown as { exit: { constructor: new (proc: FakeProcess) => ExitWatch } }).exit
      const proc: FakeProcess = Object.assign(new EventEmitter(), { exitCode: null, signalCode: null })
      vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
      try {
        await fn(new Watch(proc), proc)
      } finally {
        vi.useRealTimers()
      }
    })
  }

  /**
   * What `wait` came to; `undefined` while it still waits.
   * @param wait
   */
  async function now(wait: Promise<boolean>): Promise<boolean | undefined> {
    let value: boolean | undefined
    const settled = wait.then((v) => {
      value = v
    })
    await Promise.race([settled, new Promise((resolve) => {
      setImmediate(resolve)
    })])
    return value
  }

  test('the runs of one connection share one wait, which ends without an exit', async () => {
    await withWatch(async (watch) => {
      const [one, other] = [{}, {}]
      const waits = [watch.exitedAfterLoss(one), watch.exitedAfterLoss(one)]
      expect(vi.getTimerCount()).toBe(1)
      vi.advanceTimersByTime(400)
      const late = watch.exitedAfterLoss(other)
      expect(vi.getTimerCount()).toBe(2)
      vi.advanceTimersByTime(100)
      expect(await Promise.all(waits.map(now))).toEqual([false, false])
      expect(await now(late)).toBeUndefined()
      expect(watch.pending.size).toBe(1)
      vi.advanceTimersByTime(400)
      expect(await now(late)).toBe(false)
      expect(watch.pending.size).toBe(0)
    })
  })

  test('the exit ends every wait, and no other starts', async () => {
    await withWatch(async (watch, proc) => {
      const waits = [watch.exitedAfterLoss({}), watch.exitedAfterLoss({})]
      proc.exitCode = 3
      proc.emit('exit')
      expect(await Promise.all(waits.map(now))).toEqual([true, true])
      expect(vi.getTimerCount()).toBe(0)
      expect(watch.pending.size).toBe(0)
      expect(await now(watch.exitedAfterLoss({}))).toBe(true)
      expect(vi.getTimerCount()).toBe(0)
    })
  })

  test('an exit seen before it is reported needs no wait', async () => {
    await withWatch(async (watch, proc) => {
      proc.signalCode = 'SIGKILL'
      expect(await now(watch.exitedAfterLoss({}))).toBe(true)
      expect(vi.getTimerCount()).toBe(0)
    })
  })

  test('after end() without an exit nothing waits', async () => {
    await withWatch(async (watch) => {
      const waits = [watch.exitedAfterLoss({}), watch.exitedAfterLoss({})]
      watch.end()
      expect(await Promise.all(waits.map(now))).toEqual([false, false])
      expect(await now(watch.exitedAfterLoss({}))).toBe(false)
      expect(vi.getTimerCount()).toBe(0)
    })
  })
})
