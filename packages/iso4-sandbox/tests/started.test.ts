/**
 * `started` on every failed and aborted result, and what a lost connection
 * or a dead sandbox process turns into.
 *
 * `started: false` promises that no sandbox code ran. A bridge call from the
 * code's first line is the proof these tests use that it did.
 */

import { Buffer } from 'node:buffer'
import type { ChildProcess } from 'node:child_process'
import { once } from 'node:events'
import { chmod, mkdtemp, rename, rm, writeFile } from 'node:fs/promises'
import { createServer } from 'node:net'
import type { Socket } from 'node:net'
import { tmpdir, totalmem } from 'node:os'
import { join } from 'node:path'
import process from 'node:process'
import v8 from 'node:v8'
import { afterAll, beforeAll, describe, expect, test, vi } from 'vitest'
import { resolveRuntimeBinary } from '../src/binary.js'
import { HandshakeError, RuntimeIpcClient } from '../src/client.js'
import { createSandbox } from '../src/index.js'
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
import { DESCRIPTOR_TOKEN_LEN, TAG_RESPONSE } from '../src/web-codec.js'
import { paused } from './paused.js'

type AnyResult = RunResult | CallResult

const SPIN = 'await mark(); while (true) {}'
const SPIN_LIMITS = { cpuTimeMs: 60_000, wallTimeMs: 60_000 }

let dir: string
let oneCore: string

beforeAll(async () => {
  dir = await mkdtemp(join(tmpdir(), 'iso4-started-test-'))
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
  return { passed, open }
}

async function withSandbox<T>(options: SandboxOptions, fn: (sandbox: Sandbox) => Promise<T>): Promise<T> {
  const sandbox = await createSandbox(options)
  try {
    return await fn(sandbox)
  } finally {
    // A stopped process would never see the kill.
    internals(sandbox).proc.kill('SIGCONT')
    await sandbox.dispose()
  }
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
 * Point the sandbox's next run connections at a stand-in runtime that
 * completes the handshake and then does what `handler` says. The real
 * process stays alive.
 * @param sandbox
 * @param handler
 */
async function reroute(
  sandbox: Sandbox,
  handler: (socket: Socket, reader: FrameReader) => Promise<void>,
): Promise<{ restore: () => void, close: () => void }> {
  const { pool: { connections } } = internals(sandbox)
  const real = connections.connect
  const sockets: Socket[] = []
  const socketPath = join(dir, `${crypto.randomUUID().slice(0, 8)}.sock`)
  // Once paused, a stand-in reads at most one chunk more, whatever the socket holds.
  const server = createServer({ highWaterMark: 1 }, (socket) => {
    sockets.push(socket)
    socket.on('error', () => {})
    const reader = new FrameReader()
    socket.on('data', (chunk) => reader.push(chunk));
    (async () => {
      await reader.readFrame() // Authenticate
      socket.write(encodeRustToTsFrame(
        RustToTsMessageTypes.Hello,
        encodeHelloPayload({ status: HelloStatus.Ok, version: VERSION, childId: 1n, kind: 0, probe: serializationProbe(), message: '' }),
      ))
      await handler(socket, reader)
    })().catch(() => {})
  })
  await new Promise<void>((resolve) => {
    server.listen(socketPath, resolve)
  })
  connections.connect = () => RuntimeIpcClient.connect({
    socketPath,
    descriptorToken: new Uint8Array(DESCRIPTOR_TOKEN_LEN),
  })
  return {
    restore: () => {
      connections.connect = real
    },
    close: () => {
      for (const socket of sockets)
        socket.destroy()
      server.close()
    },
  }
}

/**
 * The run id a `Run` or `PrefixRun` frame leads with.
 * @param reader
 */
async function readRun(reader: FrameReader): Promise<Buffer> {
  const { messageType, payload } = await reader.readFrame()
  expect(messageType).toBe(TsToRustMessageTypes.Run)
  return Buffer.from(payload.buffer, payload.byteOffset, 4)
}

function sendStarted(socket: Socket, runId: Buffer): void {
  socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Started, runId))
}

/**
 * A `Result` whose exports are `{ default: Response }` with a body that streams.
 * @param runId
 * @param status
 */
function streamedResult(runId: Buffer, status = 200): Buffer {
  class ResponseSerializer extends v8.Serializer {
    // Called for the one byte array in the value, which stands for the Response.
    _writeHostObject(): void {
      const extras = v8.serialize({ bodyStream: 1 })
      this.writeUint32(TAG_RESPONSE)
      this.writeUint32(status)
      this.writeUint32(0) // statusText
      this.writeValue([]) // headers
      this.writeValue(null) // inline body
      this.writeUint32(extras.byteLength)
      this.writeRawBytes(extras)
    }
  }
  const serializer = new ResponseSerializer();
  (serializer as unknown as { _setTreatArrayBufferViewsAsHostObjects: (on: boolean) => void })._setTreatArrayBufferViewsAsHostObjects(true)
  serializer.writeHeader()
  serializer.writeValue({ default: new Uint8Array(1) })
  const value = serializer.releaseBuffer()
  const length = Buffer.alloc(4)
  length.writeUInt32BE(value.byteLength)
  return encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.concat([
    runId,
    Buffer.from([0, 0, 0, 0, 1, 1]), // slotAllowance, ok, successPresent
    length,
    value,
    Buffer.alloc(4 * 3 + 8 * 3 + 4 + 1), // no lists, times, bridge calls or memory
    Buffer.from([2, 0]), // a body still streams, failurePresent
  ]))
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
      controller.abort()
      const result = await waiting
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
      const spinning = sb.run({ code: SPIN, globals: { mark: open }, limits: SPIN_LIMITS, hardAbortSignal: hard.signal })
      await passed
      await sleep(50)
      const waiting = sb.run({ code: 'export default 1' })
      await sleep(200)
      const result = await sb.run({ code: 'export default 1' })
      hard.abort()
      await Promise.all([spinning, waiting])
      return result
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
      const prefix = await sb.prepare({ id: 'p', code: 'export const ok = () => 1; export const no = () => { throw new Error("no") }' })
      expect((await prefix.call({ export: 'ok' })).ok).toBe(true)
      return prefix.call({ export: 'no' })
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
      stand.close()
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
      stand.close()
      return result
    }),
  },
  'a connection the living process closed before the code ran': {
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
      stand.close()
      return result
    }),
  },
  'a connection the living process closed after the code ran': {
    status: 'failed',
    code: 'ERR_CHILD_UNREACHABLE',
    started: true,
    result: () => withSandbox({}, async (sb) => {
      const stand = await reroute(sb, async (socket, reader) => {
        sendStarted(socket, await readRun(reader))
        socket.end()
      })
      const result = await sb.run({ code: 'export default 1' })
      stand.close()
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
    expect(await result()).toMatchObject({ status, ok: false, started, error: { code } })
  }, 20_000)

  test('a successful result has no started', async () => {
    await withSandbox({}, async (sb) => {
      expect(await sb.run({ code: 'export default 1' })).not.toHaveProperty('started')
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
        const running = sb.run({ code: SPIN, globals: { mark: open }, limits: SPIN_LIMITS })
        await passed
        // Long enough for the answer to reach the loop, short of a refusal.
        await sleep(10)
        const waiting = sb.run({ code: 'export default 1' })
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
        const spin = await sb.prepare({ id: 'spin', code: `export default async () => { ${SPIN} }`, globals: { mark: open } })
        const other = await sb.prepare({ id: 'other', code: 'export default () => 1' })
        const running = spin.call({ export: 'default', limits: SPIN_LIMITS })
        await passed
        await sleep(10)
        const waiting = other.call({ export: 'default' })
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
        await sleep(20)
        proc.kill('SIGKILL')
        for (const run of runs)
          expect(await run).toMatchObject({ status: 'failed', started: false, error: { code: 'ERR_CHILD_CRASHED' } })
      })
    }
  }, 120_000)

  test('at a random moment: a run whose first line was seen never says false', async () => {
    for (let round = 0; round < ROUNDS * 2; round++) {
      await withSandbox({}, async (sb) => {
        expect((await sb.run({ code: 'export default 1' })).ok).toBe(true)
        const seen = new Set<number>()
        const runs = [0, 1, 2, 3].map((n) => sb.run({
          code: 'await mark(); await new Promise(() => {})',
          globals: {
            mark: () => {
              seen.add(n)
            },
          },
        }))
        await sleep(Math.random() * 8)
        internals(sb).proc.kill('SIGKILL')
        for (const [n, run] of runs.entries()) {
          const result = await run
          expect(result).toMatchObject({ status: 'failed', error: { code: 'ERR_CHILD_CRASHED' } })
          if (seen.has(n))
            expect(result).toMatchObject({ started: true })
        }
      })
    }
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
        error: { code: 'ERR_CHILD_CRASHED', message: expect.stringContaining('exit code 3') },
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
        await sleep(200)
        abort.abort()
        await sleep(100)
        const disposed = prefix.dispose({ mode: 'abort' })
        // A hard abort without an answer closes the connection after 100 ms.
        await sleep(20)
        resume()
        expect(await run).toMatchObject({ status: 'aborted', started: false })
        expect(await call).toMatchObject({ status: 'aborted', started: false })
        await disposed
      })
      expect(ran).toBe(0)
      expect((await sb.run({ code: 'export default 1' })).ok).toBe(true)
    })
  })

  test('a default dispose() lets a waiting call finish', async () => {
    await withSandbox({ maxConcurrentRuns: 4 }, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      await behindUnreadOutput(sb, async (resume) => {
        const call = prefix.call({ export: 'default' })
        await sleep(200)
        const disposed = prefix.dispose()
        await sleep(200)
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
      const aborted = sb.run({ code: SPIN, globals: { mark: spinning.open }, limits: SPIN_LIMITS, hardAbortSignal: hard.signal })
      const other = sb.run({
        code: 'await mark(); await new Promise(() => {})',
        globals: { mark: parked.open },
      })
      await Promise.all([spinning.passed, parked.passed])
      const { proc } = internals(sb)
      await paused(proc)
      hard.abort()

      expect(await aborted).toMatchObject({ status: 'aborted', started: true, error: { code: 'ERR_ABORTED' } })
      expect(await other).toMatchObject({ status: 'failed', started: true, error: { code: 'ERR_CHILD_UNREACHABLE' } })
      expect(proc.exitCode).toBeNull()
      expect(proc.signalCode).toBeNull()

      proc.kill('SIGCONT')
      expect((await sb.run({ code: 'export default 1' })).ok).toBe(true)
    })
  })

  test('a connection given up after a hard abort does not wait for the process to exit', async () => {
    await withSandbox({ maxConcurrentRuns: 4 }, async (sb) => {
      // Whoever waits for the exit sees the process gone.
      const { exit } = sb as unknown as { exit: { exitedAfterLoss: () => Promise<boolean> } }
      const waited = vi.spyOn(exit, 'exitedAfterLoss').mockResolvedValue(true)
      const sent = gate()
      const stand = await reroute(sb, async (socket, reader) => {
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
      expect(await other).toMatchObject({ status: 'failed', started: true, error: { code: 'ERR_CHILD_UNREACHABLE' } })
      expect(waited).not.toHaveBeenCalled()
      stand.close()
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
      stand.close()
    })
  }, 20_000)

  test.each(['run()', 'call()'])('%s: a result that cannot be read ends the connection and every run on it', async (how) => {
    await withSandbox({ maxConcurrentRuns: 4 }, async (sb) => {
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1' })
      const { pool } = internals(sb)
      const open = (pool.connections as unknown as { connections: { client: RuntimeIpcClient }[] }).connections
      for (const { client } of open.splice(0))
        await client.dispose()
      const stand = await reroute(sb, async (socket, reader) => {
        const first = await reader.readFrame()
        await reader.readFrame()
        socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.concat([first.payload.subarray(0, 4), Buffer.from('nonsense')])))
      })
      const start = () => how === 'run()' ? sb.run({ code: 'export default 1' }) : prefix.call({ export: 'default' })
      for (const result of await Promise.all([start(), start()]))
        expect(result).toMatchObject({ status: 'failed', started: true, error: { code: 'ERR_PROTOCOL_DESYNC' } })
      stand.restore()
      expect((await start()).ok).toBe(true)
      stand.close()
    })
  })

  test.each([
    ['the connection ends', 'socket ended'],
    ['a frame cannot be read', 'unreadable frame'],
    ['the run completes', 'the run completed before its body stream terminated'],
  ])('a streamed body fails when %s before the caller has its result', async (how, message) => {
    await withSandbox({}, async (sb) => {
      const stand = await reroute(sb, async (socket, reader) => {
        const { messageType, payload } = await reader.readFrame()
        expect(messageType).toBe(TsToRustMessageTypes.Piece)
        // The rest of the request stays unread, so the caller still waits when the end comes.
        socket.pause()
        const runId = Buffer.from(payload.subarray(0, 4))
        socket.write(streamedResult(runId))
        if (how === 'the connection ends')
          socket.end()
        else if (how === 'a frame cannot be read')
          socket.write(Buffer.alloc(4))
        else
          socket.write(encodeRustToTsFrame(RustToTsMessageTypes.RunComplete, Buffer.concat([runId, Buffer.alloc(38)])))
      })
      const result = await sb.run({ code: `export default 1 //${'x'.repeat(4 * 1024 * 1024)}` })
      expect(result.status).toBe('completed')
      const body = (result as unknown as { exports: { default: Response } }).exports.default
      await expect(body.text()).rejects.toThrow(message)
      stand.close()
    })
  })

  test.each(['run()', 'call()'])('%s: background work goes on after a value this host refuses', async (how) => {
    await withSandbox({}, async (sb) => {
      const returned = gate()
      const received = gate()
      const globals = {
        body: async () => {
          await returned.passed
          return new Response(new Uint8Array(128 * 1024))
        },
      }
      const prefix = await sb.prepare({ id: 'p', code: 'export default () => 1', globals })
      const { pool } = internals(sb)
      const open = (pool.connections as unknown as { connections: { client: RuntimeIpcClient }[] }).connections
      for (const { client } of open.splice(0))
        await client.dispose()
      const stand = await reroute(sb, async (socket, reader) => {
        const runId = Buffer.from((await reader.readFrame()).payload.subarray(0, 4))
        // No Response has the status 600.
        socket.write(streamedResult(runId, 600))
        const name = Buffer.from('body')
        const args = v8.serialize([])
        const lengths = Buffer.alloc(8)
        lengths.writeUInt32BE(name.byteLength)
        lengths.writeUInt32BE(args.byteLength, 4)
        socket.write(encodeRustToTsFrame(RustToTsMessageTypes.BridgeCall, Buffer.concat([
          runId,
          Buffer.from([0, 0, 0, 1, 0, 0]), // callId, a global, no specifier
          lengths.subarray(0, 4),
          name,
          lengths.subarray(4),
          args,
        ])))
        while ((await reader.readFrame()).messageType !== TsToRustMessageTypes.StreamEnd);
        received.open()
      })
      const run = how === 'run()' ? sb.run({ code: 'export default 1', globals }) : prefix.call({ export: 'default' })
      await expect(run).rejects.toThrow(/status/)
      returned.open()
      await received.passed
      stand.close()
    })
  })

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
      stand.close()
    })
  })

  test('dispose() while a run opens its connection throws', async () => {
    const sb = await createSandbox({ maxConcurrentRuns: 4 })
    const { proc } = internals(sb)
    await paused(proc)
    const runs = [1, 2].map(() => sb.run({ code: 'export default 1' }))
    const settled = Promise.allSettled(runs)
    await sleep(100)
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
  }, 30_000)

  test('a process that exits just after its greeting ran out is ERR_CHILD_CRASHED', async () => {
    await withSandbox({}, async (sb) => {
      const { pool: { connections }, proc } = internals(sb)
      connections.connect = async () => {
        setTimeout(() => proc.kill('SIGKILL'), 50)
        throw new HandshakeError('did not answer')
      }
      expect(await sb.run({ code: 'export default 1' })).toMatchObject({
        status: 'failed',
        started: false,
        error: { code: 'ERR_CHILD_CRASHED' },
      })
    })
  })

  test('a connection that cannot be opened names the cause', async () => {
    await withSandbox({}, async (sb) => {
      const { socketPath } = internals(sb)
      await rename(socketPath, `${socketPath}.away`)
      expect(await sb.run({ code: 'export default 1' })).toMatchObject({
        status: 'failed',
        started: false,
        error: { code: 'ERR_CHILD_UNREACHABLE', message: expect.stringContaining('ENOENT') },
      })
      await expect(sb.prepare({ id: 'p', code: 'export default 1' })).rejects.toMatchObject({ code: 'ENOENT' })
      await rename(`${socketPath}.away`, socketPath)
      expect((await sb.run({ code: 'export default 1' })).ok).toBe(true)
    })
  })

  test('the wait for an exit does not hold up a new run, and dispose() ends it', async () => {
    const sb = await createSandbox({ maxConcurrentRuns: 1 })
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
    const start = performance.now()
    lose.open()
    expect((await next).ok).toBe(true)
    expect(order).toEqual(['next'])
    await sb.dispose()
    expect(await lost).toMatchObject({ started: false, error: { code: 'ERR_CHILD_UNREACHABLE' } })
    expect(performance.now() - start).toBeLessThan(450)
    stand.close()
  })

  test('dispose() during a run still throws, also with a host answer on its way', async () => {
    for (const answers of [false, true]) {
      const sb = await createSandbox()
      const { passed, open } = gate()
      const run = sb.run({
        code: 'await mark(); await new Promise(() => {})',
        globals: {
          mark: async () => {
            open()
            if (!answers)
              await new Promise(() => {})
          },
        },
      })
      run.catch(() => {})
      await passed
      await sb.dispose()
      await expect(run).rejects.toThrow(answers ? undefined : 'socket closed')
    }
  })
})
