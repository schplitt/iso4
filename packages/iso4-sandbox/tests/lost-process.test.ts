/**
 * `started` on every failed and aborted result, and what a lost connection
 * or a dead sandbox process turns into.
 *
 * `started: false` promises that no sandbox code ran. A bridge call from the
 * code's first line is the proof these tests use that it did.
 */

import { Buffer } from 'node:buffer'
import { execFileSync } from 'node:child_process'
import type { ChildProcess } from 'node:child_process'
import { EventEmitter, once } from 'node:events'
import { chmod, mkdtemp, rename, rm, writeFile } from 'node:fs/promises'
import { createServer } from 'node:net'
import type { Socket } from 'node:net'
import { tmpdir, totalmem } from 'node:os'
import { dirname, join } from 'node:path'
import process from 'node:process'
import { afterAll, beforeAll, describe, expect, onTestFinished, test, vi } from 'vitest'
import { resolveRuntimeBinary } from '../src/binary.js'
import { ConnectionLostError, HandshakeError, HandshakeTimeoutError, RuntimeIpcClient } from '../src/client.js'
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
  const { proc, exitHook, socketPath } = internals(sandbox)
  // A stopped process would never see the kill.
  proc.kill('SIGCONT')
  await sandbox.dispose()
  // `dispose()` does nothing once the process is dead.
  process.removeListener('exit', exitHook)
  await rm(dirname(socketPath), { recursive: true, force: true })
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

function sendStarted(socket: Socket, runId: Buffer): void {
  socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Started, runId))
}

// The admission line lands far below what one more isolate needs.
function noMemoryLeft(): SandboxOptions {
  const limit = Math.min(process.constrainedMemory?.() || Number.POSITIVE_INFINITY, totalmem())
  return { hostReserveMb: Math.floor(limit / (1024 * 1024)) - 50, memoryBudgetMb: 4096 }
}

/**
 * Every place that builds a failed or aborted result, and what it says.
 */
const outcomes: Record<string, { status: 'failed' | 'aborted', code: string, started: boolean, result: () => Promise<AnyResult> }> = {
  'run(): a signal aborted at entry': {
    status: 'aborted',
    code: 'ERR_ABORTED',
    started: false,
    result: () => withSandbox({}, (sb) => sb.run({ code: 'export default 1', signal: AbortSignal.abort() })),
  },
  'run(): a hard abort signal aborted at entry': {
    status: 'aborted',
    code: 'ERR_ABORTED',
    started: false,
    result: () => withSandbox({}, (sb) => sb.run({ code: 'export default 1', hardAbortSignal: AbortSignal.abort() })),
  },
  'call(): a signal aborted at entry': {
    status: 'aborted',
    code: 'ERR_ABORTED',
    started: false,
    result: () => withSandbox({}, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      return prefix.call({ export: 'default', signal: AbortSignal.abort() })
    }),
  },
  'call(): a hard abort signal aborted at entry': {
    status: 'aborted',
    code: 'ERR_ABORTED',
    started: false,
    result: () => withSandbox({}, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      return prefix.call({ export: 'default', hardAbortSignal: AbortSignal.abort() })
    }),
  },
  'an abort while the run waits for a slot': {
    status: 'aborted',
    code: 'ERR_ABORTED',
    started: false,
    result: () => withSandbox({ maxConcurrentRuns: 1 }, async (sb) => {
      const { passed, open } = gate()
      const busy = sb.run({ code: 'await hold()', globals: { hold: () => passed } })
      const controller = new AbortController()
      const waiting = sb.run({ code: 'export default 1', signal: controller.signal })
      const queued = (runs: number) => vi.waitFor(async () => {
        expect((await sb.stats()).queueDepth).toBe(runs)
      }, { timeout: 10_000, interval: 5 })
      await queued(1)
      controller.abort()
      const result = await waiting
      await queued(0)
      open()
      await busy
      return result
    }),
  },
  'a full queue': {
    status: 'failed',
    code: 'ERR_QUEUE_FULL',
    started: false,
    result: () => withSandbox({ maxConcurrentRuns: 1, maxQueuedRuns: 0 }, async (sb) => {
      const { passed, open } = gate()
      const busy = sb.run({ code: 'await hold()', globals: { hold: () => passed } })
      const result = await sb.run({ code: 'export default 1' })
      open()
      await busy
      return result
    }),
  },
  'run(): memory full': {
    status: 'failed',
    code: 'ERR_CAPACITY_MEMORY',
    started: false,
    result: () => withSandbox(noMemoryLeft(), (sb) => sb.run({ code: 'export default 1' })),
  },
  'call(): memory full': {
    status: 'failed',
    code: 'ERR_CAPACITY_MEMORY',
    started: false,
    result: () => withSandbox(noMemoryLeft(), async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      return prefix.call({ export: 'default' })
    }),
  },
  'CPU full': {
    status: 'failed',
    code: 'ERR_CAPACITY_CPU',
    started: false,
    result: () => withSandbox({ binaryPath: oneCore, maxConcurrentRuns: 4 }, async (sb) => {
      const { passed, open } = gate()
      const hard = new AbortController()
      const spinning = sb.run({ code: SPIN_ALONE, globals: { mark: () => {}, looping: open }, limits: SPIN_LIMITS, hardAbortSignal: hard.signal })
      await reached(passed, spinning)
      const waiting = sb.run({ code: 'export default 1' })
      // Taken after all: end what it waits for.
      const giveUp = setTimeout(() => hard.abort(), 20_000)
      try {
        await activeRuns(sb, 2)
        // Now it waits longer than the runtime allows before it refuses another.
        await sleep(200)
        return await sb.run({ code: 'export default 1' })
      } finally {
        clearTimeout(giveUp)
        hard.abort()
        await Promise.all([spinning, waiting])
      }
    }),
  },
  'an unknown prefix': {
    status: 'failed',
    code: 'ERR_PREFIX_UNKNOWN',
    started: false,
    result: () => withSandbox({}, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' });
      (prefix as unknown as { hash: Uint8Array }).hash = new Uint8Array(16)
      return prefix.call({ export: 'default' })
    }),
  },
  'code that does not compile': {
    status: 'failed',
    code: 'ERR_USER_CODE',
    started: false,
    result: () => withSandbox({}, (sb) => sb.run({ code: 'export default (' })),
  },
  'run(): a thrown error': {
    status: 'failed',
    code: 'ERR_USER_CODE',
    started: true,
    result: () => withSandbox({}, (sb) => sb.run({ code: 'throw new Error("no")' })),
  },
  'call(): a thrown error on a warm instance': {
    status: 'failed',
    code: 'ERR_USER_CODE',
    started: true,
    result: () => withSandbox({}, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'let n = 0; export const ok = () => ++n; export const no = () => { throw new Error("after " + n) }' })
      expect((await prefix.call({ export: 'ok' })).ok).toBe(true)
      const result = await prefix.call({ export: 'no' })
      expect(result).toMatchObject({ error: { message: 'after 1' } })
      return result
    }),
  },
  'a prefix that throws during the cold start': {
    status: 'failed',
    code: 'ERR_USER_CODE',
    started: true,
    result: () => withSandbox({}, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'throw new Error("no"); export default () => 1' })
      const result = await prefix.call({ export: 'default' })
      expect(result).toMatchObject({ error: { stage: 'prefix' } })
      return result
    }),
  },
  'the CPU limit': {
    status: 'failed',
    code: 'ERR_CPU_TIMEOUT',
    started: true,
    result: () => withSandbox({}, (sb) => sb.run({ code: 'while (true) {}', limits: { cpuTimeMs: 50 } })),
  },
  'run(): an abort in the middle': {
    status: 'aborted',
    code: 'ERR_ABORTED',
    started: true,
    result: () => withSandbox({}, (sb) => {
      const controller = new AbortController()
      return sb.run({
        code: 'await mark(); await new Promise(() => {})',
        globals: { mark: () => controller.abort() },
        signal: controller.signal,
      })
    }),
  },
  'call(): a hard abort in the middle': {
    status: 'aborted',
    code: 'ERR_ABORTED',
    started: true,
    result: () => withSandbox({}, async (sb) => {
      const { passed, open } = gate()
      const controller = new AbortController()
      const prefix = await sb.prepare({ id: 'p', code: `export default async () => { ${SPIN} }`, globals: { mark: open } })
      const result = prefix.call({ export: 'default', hardAbortSignal: controller.signal, limits: SPIN_LIMITS })
      await passed
      controller.abort()
      return result
    }),
  },
  'a frame nobody asked for': {
    status: 'failed',
    code: 'ERR_PROTOCOL_DESYNC',
    started: true,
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
    status: 'failed',
    code: 'ERR_PROTOCOL_DESYNC',
    started: true,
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
  'a connection the living process closed before Started': {
    status: 'failed',
    code: 'ERR_CHILD_UNREACHABLE',
    started: false,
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
  'a connection the living process closed after Started': {
    status: 'failed',
    code: 'ERR_CHILD_UNREACHABLE',
    started: true,
    result: () => withSandbox({}, async (sb) => {
      const stand = await reroute(sb, async (socket, reader) => {
        sendStarted(socket, await readRun(reader))
        socket.end()
      })
      const result = await sb.run({ code: 'export default 1' })
      await stand.close()
      return result
    }),
  },
  'run(): a dead process': {
    status: 'failed',
    code: 'ERR_CHILD_CRASHED',
    started: false,
    result: () => withSandbox({}, async (sb) => {
      expect((await sb.run({ code: 'export default 1' })).ok).toBe(true)
      await killed(sb)
      return sb.run({ code: 'export default 1' })
    }),
  },
  'call(): a dead process': {
    status: 'failed',
    code: 'ERR_CHILD_CRASHED',
    started: false,
    result: () => withSandbox({}, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      await killed(sb)
      return prefix.call({ export: 'default' })
    }),
  },
}

describe('started on every failed and aborted result', () => {
  test.each(Object.entries(outcomes))('%s', async (_name, { status, code, started, result }) => {
    const ended = await result()
    expect(ended).toMatchObject({ status, ok: false, started, error: { code } })
    if (code === 'ERR_QUEUE_FULL')
      expect(ended).toMatchObject({ error: { name: 'Error' } })
  })

  test('a successful result has no started', async () => {
    await withSandbox({}, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      for (const result of [await sb.run({ code: 'export default 1' }), await prefix.call({ export: 'default' })]) {
        expect(result.ok).toBe(true)
        expect(result).not.toHaveProperty('started')
      }
    })
  })
})

describe('a sandbox process that dies', () => {
  // Any single wrong `false` fails the test, so every round counts.
  const ROUNDS = 25

  test('right after the first line ran: started is true, and false for a run still waiting', async () => {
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
        await passed
        internals(sb).proc.kill('SIGKILL')
        expect(await running).toMatchObject({ status: 'failed', started: true, error: { code: 'ERR_CHILD_CRASHED' } })
      })
      await withSandbox({ binaryPath: oneCore, maxConcurrentRuns: 4 }, async (sb) => {
        const { passed, open } = gate()
        const running = sb.run({ code: SPIN_ALONE, globals: { mark: () => {}, looping: open }, limits: SPIN_LIMITS })
        await passed
        const waiting = sb.run({ code: 'export default 1' })
        await activeRuns(sb, 2)
        await sleep(round % 5)
        internals(sb).proc.kill('SIGKILL')
        expect(await running).toMatchObject({ status: 'failed', started: true, error: { code: 'ERR_CHILD_CRASHED' } })
        expect(await waiting).toMatchObject({ status: 'failed', started: false, error: { code: 'ERR_CHILD_CRASHED' } })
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
        await passed
        const waiting = other.call({ export: 'default' })
        await activeRuns(sb, 2)
        await sleep(round % 5)
        internals(sb).proc.kill('SIGKILL')
        expect(await running).toMatchObject({ status: 'failed', started: true, error: { code: 'ERR_CHILD_CRASHED' } })
        expect(await waiting).toMatchObject({ status: 'failed', started: false, error: { code: 'ERR_CHILD_CRASHED' } })
      })
    }
  }, 120_000)

  test('before it read the run: started is false', async () => {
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
          expect(await run).toMatchObject({ status: 'failed', started: false, error: { code: 'ERR_CHILD_CRASHED' } })
      })
    }
  }, 120_000)

  test('at a random moment: a run whose first line was seen never says false', async () => {
    let repeated = 0
    let witnessed = 0
    for (let round = 0; round < ROUNDS * 2;) {
      const again = await withSandbox({}, async (sb) => {
        expect((await sb.run({ code: 'export default 1' })).ok).toBe(true)
        const seen = new Set<number>()
        const first = gate()
        const runs = [0, 1, 2, 3].map((n) => sb.run({
          code: 'await mark(); await new Promise(() => {})',
          globals: {
            mark: () => {
              seen.add(n)
              first.open()
            },
          },
        }))
        // Half of the rounds from the first line seen on, whatever the machine's speed.
        if (round % 2 === 1)
          await Promise.race([first.passed, Promise.all(runs)])
        await sleep(Math.random() * 8)
        internals(sb).proc.kill('SIGKILL')
        let refused = false
        for (const [n, run] of runs.entries()) {
          const result = await run
          if (result.status === 'failed' && result.error.code === 'ERR_CAPACITY_CPU') {
            expect(result.started).toBe(false)
            expect(seen.has(n)).toBe(false)
            refused = true
            continue
          }
          expect(result).toMatchObject({ status: 'failed', error: { code: 'ERR_CHILD_CRASHED' } })
          if (seen.has(n)) {
            witnessed++
            expect(result).toMatchObject({ started: true })
          }
        }
        return refused
      })
      // A busy machine may refuse a run before the kill: that round runs again.
      if (!again)
        round++
      else
        expect(++repeated).toBeLessThan(ROUNDS * 2)
    }
    expect(witnessed).toBeGreaterThan(0)
  }, 120_000)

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
    await writeFile(binaryPath, `#!/bin/sh\ntrap 'kill -KILL $!; exit 3' TERM\n'${resolveRuntimeBinary()}' "$@" &\nwait\n`)
    await chmod(binaryPath, 0o755)
    await withSandbox({ binaryPath }, async (sb) => {
      const { proc } = internals(sb)
      const exit = once(proc, 'exit')
      proc.kill('SIGTERM')
      await exit
      expect(await sb.run({ code: 'export default 1' })).toMatchObject({
        status: 'failed',
        started: false,
        error: { code: 'ERR_CHILD_CRASHED', name: 'Error', message: expect.stringContaining('exit code 3') },
      })
    })
  })
})

describe('a host that stops reading', () => {
  /**
   * Fills the only connection with output nobody reads, then lets `start` add runs behind it.
   * @param sandbox
   * @param start
   */
  async function behindUnreadOutput(sandbox: Sandbox, start: (resume: () => void) => Promise<void>): Promise<void> {
    const marked = gate()
    const go = gate()
    const talker = sandbox.run({
      code: `await mark(); for (let i = 0; i < 4; i++) say('x'.repeat(256 * 1024)); export default 1`,
      globals: {
        mark: async () => {
          marked.open()
          await go.passed
        },
        say: () => {},
      },
    })
    await marked.passed
    const open = (internals(sandbox).pool.connections as unknown as { connections: { client: { socket: Socket } }[] }).connections
    expect(open).toHaveLength(1)
    const { socket } = open[0]!.client
    socket.pause()
    go.open()
    // All its output is made; then it fills the socket.
    await activeRuns(sandbox, 0)
    await sleep(200)
    await start(() => socket.resume())
    expect((await talker).ok).toBe(true)
  }

  test('an abort ends a waiting run with started: false, and dispose({ mode: \'abort\' }) a waiting call', async () => {
    await withSandbox({ maxConcurrentRuns: 4 }, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      let ran = 0
      await behindUnreadOutput(sb, async (resume) => {
        const abort = new AbortController()
        const run = sb.run({ code: 'await mark()', globals: { mark: () => ran++ }, signal: abort.signal })
        const call = prefix.call({ export: 'default' })
        await activeRuns(sb, 2)
        await sleep(200)
        abort.abort()
        await activeRuns(sb, 1)
        // A hard abort without an answer closes the connection after 100 ms: that timer never fires here.
        vi.useFakeTimers({ toFake: ['setTimeout'] })
        let disposed: Promise<void>
        try {
          disposed = prefix.dispose({ mode: 'abort' })
        } finally {
          vi.useRealTimers()
        }
        await activeRuns(sb, 0)
        resume()
        expect(await run).toMatchObject({ status: 'aborted', started: false })
        expect(await call).toMatchObject({ status: 'aborted', started: false })
        await disposed
      })
      expect(ran).toBe(0)
      await expectNextRun(sb)
    })
  })

  test('a default dispose() lets a waiting call finish', async () => {
    await withSandbox({ maxConcurrentRuns: 4 }, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      await behindUnreadOutput(sb, async (resume) => {
        const call = prefix.call({ export: 'default' })
        await activeRuns(sb, 1)
        await sleep(200)
        const disposed = prefix.dispose()
        await sleep(200)
        // Nothing has ended it, with or without a result.
        expect((await sb.stats()).activeRuns).toBe(1)
        resume()
        expect(await call).toMatchObject({ ok: true, value: 1 })
        await disposed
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

      expect(await aborted).toMatchObject({ status: 'aborted', started: true, error: { code: 'ERR_ABORTED' } })
      expect(await other).toMatchObject({ status: 'failed', started: true, error: { code: 'ERR_CHILD_UNREACHABLE' } })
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
        started: true,
        error: { code: 'ERR_CHILD_UNREACHABLE', message: expect.stringContaining('an aborted run got no answer') },
      })
      expect(waited).not.toHaveBeenCalled()
      await stand.close()
    })
  })

  test.each([
    ['a teardown', 'ERR_CHILD_UNREACHABLE'],
    ['a desync', 'ERR_PROTOCOL_DESYNC'],
  ])('a run never sent before %s says false, one already sent says true', async (how, code) => {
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
      await sleep(50)
      if (how === 'a teardown')
        hard.abort()
      else
        lose.open()

      expect(await first).toMatchObject({ started: true, error: { code: how === 'a teardown' ? 'ERR_ABORTED' : code } })
      expect(await second).toMatchObject({ status: 'failed', started: true, error: { code } })
      // Partly sent; whether that counts as unsent depends on the Node version.
      expect(await large).toMatchObject({ status: 'failed', error: { code } })
      expect(await behind).toMatchObject({ status: 'failed', started: false, error: { code } })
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
        expect(result).toMatchObject({ status: 'failed', started: true, error: { code: 'ERR_PROTOCOL_DESYNC' } })
      stand.restore()
      expect((await start()).ok).toBe(true)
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
        expect(result).toMatchObject({ status: 'failed', started: true, error: { code: 'ERR_PROTOCOL_DESYNC' } })
      await stand.close()
    })
  })

  test('a peer that closes right after Started with input unread: the run may have started', async () => {
    await withSandbox({ maxConcurrentRuns: 4 }, async (sb) => {
      for (let round = 0; round < 20; round++) {
        await dropConnections(sb)
        const read = gate()
        const lose = gate()
        let peer!: Socket
        const stand = await reroute(sb, async (socket, reader) => {
          const runId = await readRun(reader)
          peer = socket
          socket.pause()
          read.open()
          await lose.passed
          socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Started, runId), () => socket.destroy())
        })
        const run = sb.run({ code: 'export default 1' })
        await read.passed
        // Still unread when the peer closes, which a system may report as a reset.
        // A paused socket still takes one piece. What comes after it stays unread;
        // it is small, so the system takes all of it.
        const { socket } = openConnections(sb)[0]!.client
        const behind = [sb.run({ code: 'export default 2' })]
        await vi.waitFor(() => expect(peer.readableLength).toBeGreaterThan(0), { timeout: 30_000, interval: 1 })
        const before = socket.bytesWritten
        behind.push(sb.run({ code: 'export default 3' }))
        await vi.waitFor(() => {
          expect(socket.bytesWritten).toBeGreaterThan(before)
          expect(socket.writableLength).toBe(0)
        }, { timeout: 30_000, interval: 1 })
        expect(peer.bytesRead).toBeLessThan(socket.bytesWritten)
        lose.open()
        expect(await run).toMatchObject({ status: 'failed', started: true, error: { code: 'ERR_CHILD_UNREACHABLE' } })
        for (const other of behind)
          expect(await other).toMatchObject({ status: 'failed', error: { code: 'ERR_CHILD_UNREACHABLE' } })
        stand.restore()
        await stand.close()
      }
    })
  }, 90_000)

  test('Started for a run nobody sent is a desync', async () => {
    await withSandbox({}, async (sb) => {
      const stand = await reroute(sb, async (socket, reader) => {
        await readRun(reader)
        sendStarted(socket, Buffer.from([0, 0, 0x27, 0x0F]))
      })
      expect(await sb.run({ code: 'export default 1' })).toMatchObject({
        status: 'failed',
        started: true,
        error: { code: 'ERR_PROTOCOL_DESYNC', message: expect.stringContaining('9999') },
      })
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
      throw new Error('no process')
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
          started: false,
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
        started: false,
        error: { code: 'ERR_CHILD_CRASHED' },
      })
    })
  })

  test.each([
    ['another version', new HandshakeError('version mismatch', 'ERR_VERSION_MISMATCH')],
    ['another value format', new HandshakeError('V8 serialization format mismatch')],
  ])('a run whose new connection meets %s throws, as createSandbox() does', async (_what, error) => {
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
      expect(await run).toMatchObject({ status: 'aborted', started: false, reason: 'enough' })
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
        const lost = (): Promise<never> => {
          const loss = Promise.reject<never>(new ConnectionLostError(new Error('gone')))
          controller.abort('too late')
          return loss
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
        started: false,
        error: { code: 'ERR_CHILD_UNREACHABLE', name: 'Error', message: expect.stringContaining('ENOENT') },
      })
      await expect(sb.prepare({ id: 'p', code: 'export default 1' })).rejects.toMatchObject({ code: 'ENOENT' })
      await rename(`${socketPath}.away`, socketPath)
      expect((await sb.run({ code: 'export default 1' })).ok).toBe(true)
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
    expect(await lost).toMatchObject({ started: false, error: { code: 'ERR_CHILD_UNREACHABLE' } })
    await stand.close()
  })

  test('dispose() during a run still throws, also with a host answer on its way', async () => {
    for (const answers of [false, true]) {
      const sb = await ownSandbox()
      const { passed, open } = gate()
      const run = sb.run({
        code: 'await mark(); await new Promise(() => {})',
        globals: {
          mark: async () => {
            if (answers) {
              // The answer is being written from here on.
              openConnections(sb)[0]!.client.socket._write = open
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
      await expect(run).rejects.toThrow(answers ? undefined : 'socket closed')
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
      watch.end()
      expect(await now(watch.exitedAfterLoss({}))).toBe(false)
      expect(vi.getTimerCount()).toBe(0)
    })
  })
})
