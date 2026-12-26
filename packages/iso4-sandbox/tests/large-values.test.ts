/**
 * Values too long for one frame, against the real runtime: they arrive
 * unchanged, let other runs of the same connection go in between, and leave
 * nothing behind when they are cut off. The frames themselves are pinned in
 * `client.test.ts` and `ipc.test.ts`.
 */

import { Buffer } from 'node:buffer'
import { chmod, mkdtemp, rm, writeFile } from 'node:fs/promises'
import { Socket } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, afterEach, beforeAll, describe, expect, onTestFinished, test, vi } from 'vitest'
import { resolveRuntimeBinary } from '../src/binary.js'
import { RuntimeIpcClient } from '../src/client.js'
import { createSandbox } from '../src/index.js'
import type { CallResult, PrecompiledPrefix, RunResult, Sandbox } from '../src/index.js'
import { PIECE_DATA_BYTES, RustToTsMessageTypes, TsToRustMessageTypes } from '../src/ipc.js'

const MiB = 1024 * 1024
const NO_CAPS = { maxExportBytes: 0, maxBridgeCallBytes: 0 }

interface Internals {
  pool: { connections: { connections: { client: RuntimeIpcClient }[] } }
}

interface Client {
  socket: Socket
  usable: boolean
  load: number
  dispose: () => Promise<void>
}

function clients(sandbox: Sandbox): Client[] {
  return (sandbox as unknown as Internals).pool.connections.connections.map(({ client }) => client as unknown as Client)
}

/**
 * Bytes that differ from place to place, so a lost or swapped piece shows.
 * @param length
 */
function bytes(length: number): Uint8Array {
  const out = Buffer.allocUnsafeSlow(length)
  for (let at = 0; at < length; at += 4099)
    out.fill((at / 4099) % 251, at, Math.min(length, at + 4099))
  return new Uint8Array(out.buffer)
}

function same(actual: unknown, expected: Uint8Array): boolean {
  return actual instanceof Uint8Array && Buffer.compare(actual, expected) === 0
}

function valueOf(result: CallResult | RunResult): unknown {
  if (!result.ok)
    throw new Error(`run failed: ${JSON.stringify(result.error)}`)
  return 'value' in result ? result.value : result.exports.default
}

/**
 * The type and run id of every frame a socket receives from now on.
 * @param socket
 */
function tap(socket: Socket): { type: number, runId: number }[] {
  const frames: { type: number, runId: number }[] = []
  let rest = Buffer.alloc(0)
  let skip = 0
  socket.on('data', (chunk: Buffer) => {
    let at = Math.min(skip, chunk.byteLength)
    skip -= at
    if (skip > 0)
      return
    const data = Buffer.concat([rest, chunk.subarray(at)])
    at = 0
    while (data.byteLength - at >= 9) {
      frames.push({ type: data[at + 4]!, runId: data.readUInt32BE(at + 5) })
      at += 4 + data.readUInt32BE(at)
    }
    skip = Math.max(0, at - data.byteLength)
    rest = data.subarray(Math.min(at, data.byteLength))
  })
  return frames
}

const reset = (): Error => Object.assign(new Error('read ECONNRESET'), { code: 'ECONNRESET', syscall: 'read' })

const socketWrite = Socket.prototype.write

/**
 * Records the pieces this process writes for the next value of 60 MB, by name.
 * `cut` runs in a microtask behind the first piece that leaves at most
 * `leftAtMost` bytes to send.
 * @param cut
 * @param leftAtMost
 */
function watchPieces(cut: () => void, leftAtMost = Infinity): ('piece' | 'last piece' | 'empty piece')[] {
  const pieces: ('piece' | 'last piece' | 'empty piece')[] = []
  let watched: number | undefined
  let isCut = false
  Socket.prototype.write = function (this: Socket, ...args: unknown[]): boolean {
    const [head] = args
    if (Buffer.isBuffer(head) && (head.byteLength === 13 || head.byteLength === 14) && head[4] === TsToRustMessageTypes.Piece) {
      const runId = head.readUInt32BE(5)
      const left = head.readUInt32BE(9)
      if (left >= 60_000_000)
        watched ??= runId
      if (runId === watched) {
        const size = head.readUInt32BE(0) - 9
        pieces.push(left === 0 ? 'empty piece' : left === size ? 'last piece' : 'piece')
        if (!isCut && left - size <= leftAtMost) {
          isCut = true
          queueMicrotask(cut)
        }
      }
    }
    return Reflect.apply(socketWrite, this, args) as boolean
  }
  return pieces
}

/**
 * Pieces went out, then the value was dropped before its last one.
 * @param pieces
 */
function expectDropped(pieces: string[]): void {
  expect(pieces[0]).toBe('piece')
  expect(pieces.indexOf('empty piece')).toBe(pieces.length - 1)
  expect(pieces).not.toContain('last piece')
}

describe('large values', () => {
  let sandbox: Sandbox
  let prefix: PrecompiledPrefix
  /**
   * What the host function `through` got last, and what it gives back.
   */
  let got: unknown
  const through = (value: unknown): unknown => {
    got = value
    return value
  }

  beforeAll(async () => {
    sandbox = await createSandbox({ maxConcurrentRuns: 4 })
    prefix = await sandbox.prepare({
      id: 'large',
      memoryMb: 0,
      globals: { through, give: () => undefined },
      code: `
        export const echo = async (value) => await through(value)
        export const take = (value) => value.length
        export const make = (length) => new Uint8Array(length).fill(7)
        export const answered = async () => { const v = await give(); return [v.length, v[0], v[v.length - 1]] }
        export const small = (n) => n
      `,
    })
  })

  afterAll(async () => {
    await sandbox.dispose()
  })

  afterEach(() => {
    Socket.prototype.write = socketWrite
  })

  async function stillWorks(): Promise<void> {
    expect(valueOf(await prefix.call({ export: 'small', args: [5] }))).toBe(5)
  }

  test('every size around 64 KiB arrives unchanged: argument, host call argument and answer, result', async () => {
    // Each message has its own overhead; this range crosses the line for all of them.
    for (let length = 65_350; length <= 65_540; length++) {
      const value = bytes(length)
      const result = valueOf(await prefix.call({ export: 'echo', args: [value] }))
      expect([length, same(got, value), same(result, value)]).toEqual([length, true, true])
    }
  }, 60_000)

  test.each([
    2 * PIECE_DATA_BYTES,
    3 * MiB + 1,
    16 * MiB - 1024,
  ])('%i bytes arrive unchanged within the default limits', async (length) => {
    const value = bytes(length)
    const result = valueOf(await prefix.call({ export: 'echo', args: [value] }))
    expect([same(got, value), same(result, value)]).toEqual([true, true])
  }, 60_000)

  test('close to 64 MiB arrives unchanged on every leg', async () => {
    const value = bytes(64 * MiB - 1024)
    const result = valueOf(await prefix.call({ export: 'echo', args: [value], limits: NO_CAPS }))
    expect([same(got, value), same(result, value)]).toEqual([true, true])
  }, 120_000)

  test('a one-off run takes a large argument and a large source', async () => {
    const value = bytes(3 * MiB)
    expect(same(valueOf(await sandbox.run({
      code: `export default (value) => value //${'x'.repeat(2 * MiB)}`,
      call: { export: 'default', args: [value] },
    })), value)).toBe(true)
  }, 60_000)

  /**
   * A small call's frame lies between two pieces of the one large value.
   * @param frames
   * @param piece
   * @param small
   */
  function expectBetweenPieces(frames: { type: number, runId: number }[], piece: number, small: number): void {
    const first = frames.findIndex((f) => f.type === piece)
    const last = frames.findLastIndex((f) => f.type === piece)
    expect(first).not.toBe(-1)
    const largeRun = frames[first]!.runId
    expect(frames.filter((f) => f.type === piece && f.runId !== largeRun)).toEqual([])
    expect(frames.slice(first, last).some((f) => f.type === small && f.runId !== largeRun)).toBe(true)
  }

  test('a small call is sent while a 16 MB argument is under way', async () => {
    await stillWorks()
    const { Piece, PrefixRun } = TsToRustMessageTypes
    const frames: { type: number, runId: number }[] = []
    let small: Promise<void> | undefined
    Socket.prototype.write = function (this: Socket, ...args: unknown[]): boolean {
      const [head] = args
      if (Buffer.isBuffer(head) && head.byteLength >= 9) {
        const isPiece = (head.byteLength === 13 || head.byteLength === 14) && head[4] === Piece
        if (isPiece || (head[4] === PrefixRun && head.readUInt32BE(0) === head.byteLength - 4))
          frames.push({ type: head[4]!, runId: head.readUInt32BE(5) })
        if (isPiece)
          small ??= Promise.resolve().then(stillWorks)
      }
      return Reflect.apply(socketWrite, this, args) as boolean
    }
    expect(valueOf(await prefix.call({ export: 'take', args: [bytes(16_000_000)] }))).toBe(16_000_000)
    await small
    expectBetweenPieces(frames, Piece, PrefixRun)
    expect(clients(sandbox)).toHaveLength(1)
  }, 60_000)

  test('a small call is answered while a 16 MB result is under way', async () => {
    const { Piece, Result, Started } = RustToTsMessageTypes
    const other = await sandbox.prepare({ id: 'small', code: 'export default (n) => n' })
    const { socket } = clients(sandbox)[0]!
    const frames = tap(socket)
    function pauseAt(type: number, count: number): Promise<void> {
      return new Promise((resolve) => {
        function pause(): void {
          if (frames.filter((f) => f.type === type).length < count)
            return
          socket.off('data', pause)
          socket.pause()
          resolve()
        }
        socket.on('data', pause)
      })
    }
    async function smallIs(state: { idle: number, busy: number }): Promise<void> {
      await vi.waitFor(async () => expect((await sandbox.stats()).prefixes['small']).toEqual(state), { timeout: 4_000, interval: 10 })
    }
    try {
      const firstPiece = pauseAt(Piece, 1)
      const large = prefix.call({ export: 'make', args: [16_000_000] })
      await firstPiece
      // Node reads on until its own buffer is full; only then does the socket hold the runtime up.
      await vi.waitFor(() => expect(socket.readableLength).toBeGreaterThanOrEqual(socket.readableHighWaterMark), { timeout: 4_000, interval: 1 })
      const small = other.call({ export: 'default', args: [5] })
      await smallIs({ idle: 0, busy: 1 })
      // Its code runs only once its `Started` is out, the second one here.
      const started = pauseAt(Started, 2)
      socket.resume()
      await started
      await smallIs({ idle: 1, busy: 0 })
      // The instance is idle just before the Result goes to the queue.
      await new Promise((resolve) => {
        setTimeout(resolve, 500)
      })
      socket.resume()
      expect(valueOf(await small)).toBe(5)
      expect(same(valueOf(await large), new Uint8Array(16_000_000).fill(7))).toBe(true)
    } finally {
      socket.resume()
    }
    expectBetweenPieces(frames, Piece, Result)
    expect(clients(sandbox)).toHaveLength(1)
    await other.dispose()
  }, 60_000)

  test('several 60 MB values in both directions at once all finish', async () => {
    const value = bytes(60_000_000)
    const results = await Promise.all([
      prefix.call({ export: 'echo', args: [value], limits: NO_CAPS }),
      prefix.call({ export: 'echo', args: [value], limits: NO_CAPS }),
      prefix.call({ export: 'make', args: [60_000_000], limits: NO_CAPS }),
      prefix.call({ export: 'take', args: [value] }),
    ])
    expect(same(valueOf(results[0]), value)).toBe(true)
    expect(same(valueOf(results[1]), value)).toBe(true)
    expect(same(valueOf(results[2]), new Uint8Array(60_000_000).fill(7))).toBe(true)
    expect(valueOf(results[3])).toBe(60_000_000)
    expect(clients(sandbox)).toHaveLength(1)
  }, 120_000)

  test('a large prepare() and large arguments on one connection both arrive', async () => {
    const value = bytes(50_000_000)
    const { Piece, Precompile } = TsToRustMessageTypes
    const written: string[] = []
    Socket.prototype.write = function (this: Socket, ...args: unknown[]): boolean {
      const [head] = args
      if (Buffer.isBuffer(head) && head.byteLength > 4 && head.readUInt32BE(0) === head.byteLength - 4 && head[4] === Precompile)
        written.push(`prepare ${Math.round(head.byteLength / 1e6)} MB`)
      else if (Buffer.isBuffer(head) && (head.byteLength === 13 || head.byteLength === 14) && head[4] === Piece)
        written.push(head.readUInt32BE(9) === head.readUInt32BE(0) - 9 ? 'last piece' : 'piece')
      return Reflect.apply(socketWrite, this, args) as boolean
    }
    const prepare = (id: string, size: number): Promise<PrecompiledPrefix> =>
      sandbox.prepare({ id, memoryMb: 0, code: `export const size = () => ${size} //${'x'.repeat(size)}` })
    const first = prefix.call({ export: 'take', args: [value] })
    await vi.waitFor(() => expect(written).toContain('piece'), { interval: 1 })
    const prepared = [prepare('fits', 5_000_000), prepare('waits', 50_000_000)]
    const second = prefix.call({ export: 'take', args: [value] })
    expect(written).not.toContain('last piece')
    const [fits, waits] = await Promise.all(prepared)
    expect([valueOf(await first), valueOf(await second)]).toEqual([value.length, value.length])
    // One went out inside the first argument, the other between the two.
    expect(written.filter((what, at) => what !== written[at - 1])).toEqual([
      'piece',
      'prepare 5 MB',
      'piece',
      'last piece',
      'prepare 50 MB',
      'piece',
      'last piece',
    ])
    expect(valueOf(await fits!.call({ export: 'size', args: [] }))).toBe(5_000_000)
    expect(valueOf(await waits!.call({ export: 'size', args: [] }))).toBe(50_000_000)
    expect(clients(sandbox)).toHaveLength(1)
  }, 120_000)

  test('a small answer behind a large one, and work after a large result, keep their order', async () => {
    const notes: unknown[] = []
    const run = await sandbox.run({
      memoryMb: 0,
      globals: {
        large: () => bytes(8 * MiB),
        small: () => 1,
        note: (what: unknown) => {
          notes.push(what)
        },
      },
      code: `
        import { waitUntil } from 'iso4:runtime'
        const order = []
        await Promise.all([large().then(() => order.push('large')), small().then(() => order.push('small'))])
        waitUntil(note('after'))
        export default [order.join(), new Uint8Array(8 * 1024 * 1024).fill(3)]
      `,
    })
    const [order, value] = valueOf(run) as [string, Uint8Array]
    expect(order).toBe('large,small')
    expect(same(value, new Uint8Array(8 * MiB).fill(3))).toBe(true)
    expect(await (run as { waitUntil?: Promise<unknown> }).waitUntil).toMatchObject({ status: 'settled' })
    expect(notes).toEqual(['after'])
  }, 60_000)

  test('a large streamed body works beside large values', async () => {
    const value = bytes(16 * MiB - 1024)
    const body = bytes(4 * MiB)
    const [streamed, echoed] = await Promise.all([
      sandbox.run({
        globals: { load: () => new Response(new Blob([body as Uint8Array<ArrayBuffer>]).stream()) },
        code: 'export default async () => new Response((await load()).body)',
        call: { export: 'default' },
      }).then(async (result) => new Uint8Array(await (valueOf(result) as Response).arrayBuffer())),
      prefix.call({ export: 'echo', args: [value] }),
    ])
    expect(same(streamed, body)).toBe(true)
    expect(same(valueOf(echoed), value)).toBe(true)
  }, 60_000)

  test.each(['signal', 'hardAbortSignal'] as const)('an abort (%s) in the middle of an argument: not started, and other runs go on', async (kind) => {
    const abort = new AbortController()
    const pieces = watchPieces(() => abort.abort())
    const run = prefix.call({ export: 'take', args: [bytes(60_000_000)], [kind]: abort.signal })
    const other = prefix.call({ export: 'echo', args: [bytes(4 * MiB)] })
    expect(await run).toMatchObject({ status: 'aborted', started: false })
    expectDropped(pieces)
    expect((await other).ok).toBe(true)
    await stillWorks()
    expect(clients(sandbox)).toHaveLength(1)
  }, 60_000)

  test.each(['signal', 'hardAbortSignal'] as const)('an abort (%s) in the middle of an answer: aborted, and other runs go on', async (kind) => {
    const abort = new AbortController()
    const pieces = watchPieces(() => abort.abort())
    const other = prefix.call({ export: 'echo', args: [bytes(4 * MiB)] })
    const run = prefix.call({
      export: 'answered',
      globals: {
        give: () => bytes(60_000_000),
      },
      [kind]: abort.signal,
    })
    expect(await run).toMatchObject({ status: 'aborted', started: true })
    expectDropped(pieces)
    expect((await other).ok).toBe(true)
    await stillWorks()
    expect(clients(sandbox)).toHaveLength(1)
  }, 60_000)

  test('aborted arguments leave no memory behind in the runtime', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'iso4-large-values-test-'))
    onTestFinished(() => rm(dir, { recursive: true, force: true }))
    // Apple's malloc keeps freed large blocks, which `rssBytes` still counts; this turns that off.
    const binaryPath = join(dir, 'no-large-cache.sh')
    const quoted = `'${resolveRuntimeBinary().replaceAll('\'', '\'\\\'\'')}'`
    await writeFile(binaryPath, `#!/bin/sh\nMallocLargeCache=0 exec ${quoted} "$@"\n`)
    await chmod(binaryPath, 0o755)
    const sb = await createSandbox({ binaryPath, maxConcurrentRuns: 4 })
    try {
      const own = await sb.prepare({
        id: 'aborted',
        memoryMb: 0,
        code: 'export const take = (value) => value.length; export const small = (n) => n',
      })
      const value = bytes(60_000_000)
      async function cutOff(times: number): Promise<number> {
        for (let i = 0; i < times; i++) {
          const abort = new AbortController()
          // The runtime has about 50 MB of it by then.
          const pieces = watchPieces(() => abort.abort(), 10_000_000)
          const run = own.call({ export: 'take', args: [value], signal: abort.signal })
          expect(await run).toMatchObject({ status: 'aborted', started: false })
          expectDropped(pieces)
          expect(pieces.length).toBeGreaterThan(50_000_000 / PIECE_DATA_BYTES)
        }
        expect(valueOf(await own.call({ export: 'small', args: [5] }))).toBe(5)
        return (await sb.stats()).rssBytes
      }
      const before = await cutOff(3)
      const after = await cutOff(10)
      // Kept, these 10 would be about 480 MiB.
      expect(after - before).toBeLessThan(100 * MiB)
    } finally {
      await sb.dispose()
    }
  }, 120_000)

  test('a run that times out while its answer is still going out leaves the connection usable', async () => {
    await stillWorks()
    const [client] = clients(sandbox)
    // Holds the rest of the answer back until the time is over.
    const pieces = watchPieces(() => client!.socket.cork())
    onTestFinished(() => client!.socket.uncork())
    const run = prefix.call({
      export: 'answered',
      limits: { wallTimeMs: 1000 },
      globals: {
        give: () => bytes(60_000_000),
      },
    })
    const result = await run
    client!.socket.uncork()
    expect(result).toMatchObject({ status: 'failed', started: true, error: { code: 'ERR_WALL_TIMEOUT' } })
    expectDropped(pieces)
    await stillWorks()
    const value = bytes(4 * MiB)
    expect(same(valueOf(await prefix.call({ export: 'echo', args: [value] })), value)).toBe(true)
    expect(clients(sandbox)).toHaveLength(1)
  }, 60_000)

  test('a connection lost in the middle of an argument: not started, and the next run works', async () => {
    await stillWorks()
    const [client] = clients(sandbox)
    const pieces = watchPieces(() => client!.socket.destroy(reset()))
    const run = prefix.call({ export: 'take', args: [bytes(60_000_000)] })
    expect(await run).toMatchObject({ status: 'failed', started: false, error: { code: 'ERR_CHILD_UNREACHABLE' } })
    expect(pieces[0]).toBe('piece')
    expect(pieces).not.toContain('last piece')
    await stillWorks()
  }, 60_000)

  test('a connection lost in the middle of a result: the run fails as started, and the next one works', async () => {
    await stillWorks()
    const [client] = clients(sandbox)
    const frames = tap(client!.socket)
    client!.socket.on('data', () => {
      if (frames.some((f) => f.type === RustToTsMessageTypes.Piece))
        client!.socket.destroy(reset())
    })
    const run = prefix.call({ export: 'make', args: [60_000_000], limits: NO_CAPS })
    expect(await run).toMatchObject({ status: 'failed', started: true, error: { code: 'ERR_CHILD_UNREACHABLE' } })
    await stillWorks()
  }, 60_000)

  test('dispose() with half-sent values settles every run', async () => {
    const sb = await createSandbox({ maxConcurrentRuns: 4 })
    const value = bytes(60_000_000)
    let disposed: Promise<void> | undefined
    const pieces = watchPieces(() => {
      disposed = sb.dispose()
    })
    const settled = Promise.allSettled([1, 2, 3].map(() => sb.run({
      code: 'export default (value) => value.length',
      memoryMb: 0,
      call: { export: 'default', args: [value] },
    })))
    // Which one depends on whether a piece was still going out.
    const refused = { status: 'rejected', reason: { code: expect.stringMatching(/^(?:ERR_STREAM_WRITE_AFTER_END|ECANCELED)$/) } }
    expect(await settled).toMatchObject([refused, refused, refused])
    await disposed
    expect(pieces[0]).toBe('piece')
    expect(pieces).not.toContain('last piece')
  }, 60_000)
})

describe('dispose() while calls of the prefix are still being sent', () => {
  const size = 60_000_000
  const code = `
    export const take = (value) => value.length
    export const hosted = async () => await host()
  `
  let sandbox: Sandbox

  beforeAll(async () => {
    sandbox = await createSandbox({ maxConcurrentRuns: 8 })
  })

  afterAll(async () => {
    await sandbox.dispose()
  })

  afterEach(() => {
    Socket.prototype.write = socketWrite
    vi.restoreAllMocks()
  })

  /**
   * Resolves as soon as this many calls more are on a connection, before any
   * of them is answered.
   * @param count
   */
  function callsMade(count: number): Promise<void> {
    const { prefixRun } = RuntimeIpcClient.prototype
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`${count} calls were not made in 10 s`)), 10_000)
      vi.spyOn(RuntimeIpcClient.prototype, 'prefixRun').mockImplementation(function (this: RuntimeIpcClient, options) {
        const run = prefixRun.call(this, options)
        count--
        if (count === 0) {
          clearTimeout(timer)
          resolve()
        }
        return run
      })
    })
  }

  /**
   * Runs `cut` once the first piece of the call's argument is out.
   * @param prefix
   * @param cut
   */
  async function cutCall(prefix: PrecompiledPrefix, cut: () => void): Promise<CallResult> {
    const pieces = watchPieces(() => {
      expect(pieces).not.toContain('last piece')
      cut()
    })
    const result = await prefix.call({ export: 'take', args: [bytes(size)] })
    expect(pieces[0]).toBe('piece')
    return result
  }

  test('a half-sent call returns its value, and the id takes other code at once', async () => {
    const prefix = await sandbox.prepare({ id: 'half', memoryMb: 0, code })
    let disposed: Promise<void> | undefined
    let next: Promise<PrecompiledPrefix> | undefined
    const result = await cutCall(prefix, () => {
      disposed = prefix.dispose()
      next = sandbox.prepare({ id: 'half', code: 'export default () => 2' })
    })
    expect(valueOf(result)).toBe(size)
    await disposed
    expect(valueOf(await (await next!).call({ export: 'default' }))).toBe(2)
    await (await next!).dispose()
  }, 60_000)

  test('a call that waits for room returns its value', async () => {
    const first = await sandbox.prepare({ id: 'first', memoryMb: 0, code })
    const second = await sandbox.prepare({ id: 'second', memoryMb: 0, code })
    const pieces = watchPieces(() => {})
    const value = bytes(size)
    const made = callsMade(2)
    const calls = [first.call({ export: 'take', args: [value] }), second.call({ export: 'take', args: [value] })]
    await made
    const disposed = second.dispose()
    expect(pieces).not.toContain('last piece')
    expect((await Promise.all(calls)).map(valueOf)).toEqual([size, size])
    await disposed
    await first.dispose()
  }, 60_000)

  test('with two handles of the id both calls return their value', async () => {
    const a = await sandbox.prepare({ id: 'two', memoryMb: 0, code })
    const b = await sandbox.prepare({ id: 'two', memoryMb: 0, code })
    let small: Promise<CallResult> | undefined
    let disposed: Promise<unknown> | undefined
    const result = await cutCall(a, () => {
      const made = callsMade(1)
      small = b.call({ export: 'take', args: ['abc'] })
      disposed = made.then(() => Promise.all([a.dispose(), b.dispose()]))
    })
    expect(valueOf(result)).toBe(size)
    expect(valueOf(await small!)).toBe(3)
    await disposed
  }, 60_000)

  test.each([false, true])('dispose({ mode: \'abort\' }) ends the half-sent call (after a graceful one: %s)', async (graceful) => {
    const prefix = await sandbox.prepare({ id: 'abort', memoryMb: 0, code })
    let disposed: Promise<unknown> | undefined
    const result = await cutCall(prefix, () => {
      disposed = Promise.all([graceful && prefix.dispose(), prefix.dispose({ mode: 'abort' })])
    })
    expect(result).toMatchObject({ status: 'aborted', started: false, reason: { code: 'ERR_PREFIX_DISPOSED' } })
    await disposed
  }, 60_000)

  test('a connection lost meanwhile ends dispose(), and the id is free', async () => {
    const prefix = await sandbox.prepare({ id: 'lost', memoryMb: 0, code })
    const [client] = clients(sandbox)
    let disposed: Promise<void> | undefined
    const result = await cutCall(prefix, () => {
      disposed = prefix.dispose()
      setImmediate(() => client!.socket.destroy(reset()))
    })
    expect(result).toMatchObject({ status: 'failed', started: false, error: { code: 'ERR_CHILD_UNREACHABLE' } })
    await disposed
    const next = await sandbox.prepare({ id: 'lost', code: 'export default () => 2' })
    expect(valueOf(await next.call({ export: 'default' }))).toBe(2)
    await next.dispose()
  }, 60_000)

  test.each([1, 2])('four large calls fill a connection and the disposal takes another one (open before: %i)', async (open) => {
    const sb = await createSandbox({ maxConcurrentRuns: 8 })
    try {
      const prefix = await sb.prepare({ id: 'four', memoryMb: 0, code })
      if (open === 2)
        await Promise.all(Array.from({ length: 5 }, () => prefix.call({ export: 'take', args: ['abc'] })))
      expect(clients(sb)).toHaveLength(open)
      const value = bytes(15 * MiB)
      const made = callsMade(4)
      const calls = [1, 2, 3, 4].map(() => prefix.call({ export: 'take', args: [value] }))
      await made
      expect(clients(sb)[0]!.load).toBe(4)
      await prefix.dispose()
      expect(clients(sb)).toHaveLength(2)
      expect((await Promise.all(calls)).map(valueOf)).toEqual([1, 2, 3, 4].map(() => 15 * MiB))
    } finally {
      await sb.dispose()
    }
  }, 60_000)

  test.each(['lost', 'closed'])('a disposal whose own connection is %s while it waits goes out again, behind the calls', async (how) => {
    const sb = await createSandbox({ maxConcurrentRuns: 8 })
    try {
      const prefix = await sb.prepare({ id: 'again', memoryMb: 0, code })
      const [full] = clients(sb)
      // The calls start, but this side does not learn it.
      full!.socket.pause()
      const frames = tap(full!.socket)
      const made = callsMade(4)
      const calls = [1, 2, 3, 4].map(() => prefix.call({ export: 'take', args: ['abc'] }))
      await made
      const startedBefore: number[] = []
      Socket.prototype.write = function (this: Socket, ...args: unknown[]): boolean {
        const [head] = args
        if (Buffer.isBuffer(head) && head[4] === TsToRustMessageTypes.DisposePrefix)
          startedBefore.push(frames.filter((f) => f.type === RustToTsMessageTypes.Started).length)
        return Reflect.apply(socketWrite, this, args) as boolean
      }
      const disposed = prefix.dispose()
      await vi.waitFor(() => expect(clients(sb)[1]?.load).toBe(1))
      const own = clients(sb)[1]!
      if (how === 'lost')
        own.socket.destroy(reset())
      else
        await own.dispose()
      await vi.waitFor(() => {
        expect(clients(sb)[1]).not.toBe(own)
        expect(clients(sb)[1]?.load).toBe(1)
      })
      expect(startedBefore).toEqual([])
      full!.socket.resume()
      expect((await Promise.all(calls)).map(valueOf)).toEqual([3, 3, 3, 3])
      await disposed
      expect(startedBefore).toEqual([4])
    } finally {
      await sb.dispose()
    }
  }, 60_000)

  test('a host function can wait for dispose() while other calls of the prefix have yet to start', async () => {
    const sb = await createSandbox({ maxConcurrentRuns: 8 })
    try {
      const value = bytes(15 * MiB)
      let others: Promise<CallResult>[] = []
      const prefix = await sb.prepare({
        id: 'hosted',
        memoryMb: 0,
        globals: {
          host: async () => {
            const made = callsMade(4)
            others = [1, 2, 3, 4].map(() => prefix.call({ export: 'take', args: [value] }))
            await made
            await prefix.dispose()
            return 'disposed'
          },
        },
        code,
      }) as PrecompiledPrefix
      expect(valueOf(await prefix.call({ export: 'hosted' }))).toBe('disposed')
      expect((await Promise.all(others)).map(valueOf)).toEqual([1, 2, 3, 4].map(() => 15 * MiB))
    } finally {
      await sb.dispose()
    }
  }, 60_000)
})
