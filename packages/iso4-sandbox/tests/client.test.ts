import { link, mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createServer } from 'node:net'
import type { Server, Socket } from 'node:net'
import { afterEach, describe, expect, test, vi } from 'vitest'
import { ConnectionLostError, HandshakeError, ProtocolDesyncError, RunAbortedError, RuntimeIpcClient } from '../src/client'
import {
  FrameReader,
  HelloStatus,
  VERSION,
  RustToTsMessageTypes,
  TsToRustMessageTypes,
  decodeAuthenticatePayload,
  decodePrecompileResultPayload,
  encodeHelloPayload,
  encodeRustToTsFrame,
} from '../src/ipc'
import { serializationProbe, serializeValue } from '../src/v8-codec'
import { DESCRIPTOR_TOKEN_LEN, StreamSourceRegistry } from '../src/web-codec'
import { Buffer } from 'node:buffer'

// Longer than what a test waits for on a busy machine.
vi.setConfig({ testTimeout: 40_000 })

let server: Server | undefined
let dir: string | undefined
const handled: Promise<void>[] = []
const accepted: Socket[] = []

async function cleanupServer(): Promise<void> {
  await new Promise<void>((resolve) => {
    if (!server) {
      resolve()
      return
    }
    server.close(() => resolve())
    // A test that failed early left its client connected.
    for (const socket of accepted.splice(0))
      socket.destroy()
  })
  server = undefined
}

async function cleanup(): Promise<void> {
  await cleanupServer()

  if (dir) {
    await rm(dir, { force: true, recursive: true })
    dir = undefined
  }

  await Promise.all(handled.splice(0))
}

afterEach(async () => {
  await cleanup()
})

async function listen(
  handler: (socket: Socket) => void | Promise<void>,
): Promise<string> {
  dir = await mkdtemp(join(tmpdir(), 'iso4-client-test-'))
  const socketPath = join(dir, 'runtime.sock')
  server = createServer((socket) => {
    accepted.push(socket)
    handled.push((async () => handler(socket))())
  })

  await new Promise<void>((resolve, reject) => {
    server?.once('error', reject)
    server?.listen(socketPath, () => {
      server?.off('error', reject)
      resolve()
    })
  })

  return socketPath
}

/**
 * Answer the v2 handshake the way the runtime does: an accepting `Hello`
 * carrying this process's own serialization probe (which the client
 * deserializes to prove the format is mutually readable).
 * @param socket
 */
function writeHello(socket: Socket): void {
  socket.write(
    encodeRustToTsFrame(
      RustToTsMessageTypes.Hello,
      encodeHelloPayload({ status: HelloStatus.Ok, version: VERSION, childId: 1n, kind: 0, probe: serializationProbe(), message: '' }),
    ),
  )
}

/**
 * A `Result` frame payload stub: the `runId` being answered followed by
 * arbitrary body bytes. The runId is not decoration — the client rejects any
 * `Result` whose runId is not the one it sent, so a fake runtime has to echo it
 * the way `session.rs` does.
 * @param runId
 * @param body
 */
function resultPayload(runId: number, body: string): Buffer {
  const head = Buffer.allocUnsafe(8)
  head.writeUInt32BE(runId, 0)
  head.writeUInt32BE(0, 4) // slotAllowance — no opinion
  return Buffer.concat([head, Buffer.from(body, 'utf8')])
}

/**
 * A `BridgeCall` frame payload targeting a global: the run and call ids the
 * router routes by, followed by the export name and the serialized args array.
 * @param runId
 * @param callId
 * @param exportName
 * @param args
 */
function bridgeCallPayload(runId: number, callId: number, exportName: string, args: unknown[] = []): Buffer {
  const name = Buffer.from(exportName, 'utf8')
  const nameLen = Buffer.allocUnsafe(4)
  nameLen.writeUInt32BE(name.byteLength, 0)
  const argsBlob = serializeValue(args)
  const argsLen = Buffer.allocUnsafe(4)
  argsLen.writeUInt32BE(argsBlob.byteLength, 0)
  const head = Buffer.allocUnsafe(10)
  head.writeUInt32BE(runId, 0)
  head.writeUInt32BE(callId, 4)
  head.writeUInt8(0, 8) // targetKind = global
  head.writeUInt8(0, 9) // specifier absent
  return Buffer.concat([head, nameLen, name, argsLen, argsBlob])
}

/**
 * A `Result` stub whose `backgroundPending` flag is set: `ok = 1`, the
 * second-to-last byte carries the flag, the last is `failurePresent = 0` —
 * the exact bytes `peekRunCompletionBackgroundPending` inspects.
 * @param runId
 */
function backgroundResultPayload(runId: number): Buffer {
  const buf = Buffer.alloc(11)
  buf.writeUInt32BE(runId, 0)
  buf.writeUInt32BE(0, 4) // slotAllowance — no opinion
  buf.writeUInt8(1, 8) // ok
  buf.writeUInt8(1, 9) // backgroundPending
  buf.writeUInt8(0, 10) // failurePresent
  return buf
}

/**
 * A minimal settled `RunComplete` payload: empty logs, no bridge records,
 * no error — decodable by `decodeRunCompletePayload`.
 * @param runId
 */
function runCompletePayload(runId: number): Buffer {
  const buf = Buffer.alloc(42)
  buf.writeUInt32BE(runId, 0)
  buf.writeUInt8(0, 4) // status = settled
  buf.writeDoubleBE(5, 5) // durationMs
  buf.writeDoubleBE(3, 13) // wallTimeMs
  buf.writeDoubleBE(1, 21) // cpuTimeMs
  // stdout/stderr/bridgeCalls counts (u32 × 3) and errorPresent stay zero
  return buf
}

const descriptorToken = new Uint8Array(DESCRIPTOR_TOKEN_LEN).fill(0xAB)

/**
 * Every frame type the client sends until it ends the socket.
 * @param socket
 * @param reader
 */
async function framesUntilEnd(socket: Socket, reader: FrameReader): Promise<number[]> {
  socket.once('end', () => reader.close())
  socket.once('close', () => reader.close())
  const types: number[] = []
  try {
    for (;;)
      types.push((await reader.readFrame()).messageType)
  } catch {
    return types
  }
}

/**
 * Calls `on` with every frame the client sends, until the socket ends.
 * @param socket
 * @param reader
 * @param on
 */
async function eachFrame(socket: Socket, reader: FrameReader, on: (frame: Awaited<ReturnType<FrameReader['readFrame']>>) => void): Promise<void> {
  let ended = false
  const end = () => {
    ended = true
    reader.close()
  }
  socket.once('end', end)
  socket.once('close', end)
  for (;;) {
    const frame = await reader.readFrame().catch((error: unknown) => {
      if (!ended)
        throw error
    })
    if (frame === undefined)
      return
    on(frame)
  }
}

describe('RuntimeIpcClient', () => {
  test('connects, authenticates, sends Run, and receives Result', async () => {
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))

      const authFrame = await reader.readFrame()
      expect(authFrame.messageType).toBe(TsToRustMessageTypes.Authenticate)
      const auth = decodeAuthenticatePayload(authFrame.payload)
      expect(auth.version).toBe(VERSION)
      expect(auth.role).toBe(0) // node
      // The probe is a serialized `null`; byte 1 is Node's format version.
      expect(Buffer.from(auth.probe)).toEqual(serializationProbe())
      expect(Buffer.from(auth.descriptorToken)).toEqual(Buffer.from(descriptorToken))
      writeHello(socket)

      const runFrame = await reader.readFrame()
      expect(runFrame.messageType).toBe(TsToRustMessageTypes.Run)
      // RunPayload: u32 runId + key (absent) + u32 codeLen + code + ...
      const view = Buffer.from(runFrame.payload.buffer, runFrame.payload.byteOffset, runFrame.payload.byteLength)
      expect(view[4]).toBe(0)
      const codeLen = view.readUInt32BE(5)
      const code = view.subarray(9, 9 + codeLen).toString('utf8')
      expect(code).toBe('export default 42')

      // Result frame carries the full RunCompletionPayload (no StdioChunk
      // in the real protocol — logs are inside the Result payload). Its first
      // field is the runId being answered, which the client matches against
      // the one it sent before accepting the frame.
      socket.write(
        encodeRustToTsFrame(
          RustToTsMessageTypes.Result,
          resultPayload(view.readUInt32BE(0), 'payload'),
        ),
      )
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const result = await client.runRawCode('export default 42')

    expect(Buffer.from(result.result).subarray(8).toString('utf8')).toBe('payload')

    await client.dispose()
  })

  test('two connections sharing a run id counter never send the same run id', async () => {
    const seen: number[] = []
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      for (;;) {
        const frame = await reader.readFrame().catch(() => undefined)
        if (frame?.messageType !== TsToRustMessageTypes.Run)
          return
        const runId = Buffer.from(frame.payload.buffer, frame.payload.byteOffset, 4).readUInt32BE(0)
        seen.push(runId)
        socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Result, resultPayload(runId, 'ok')))
      }
    })

    const runIds = { last: 0 }
    const a = await RuntimeIpcClient.connect({ socketPath, descriptorToken, runIds })
    const b = await RuntimeIpcClient.connect({ socketPath, descriptorToken, runIds })
    await a.runRawCode('export default 1')
    await b.runRawCode('export default 2')
    await a.runRawCode('export default 3')
    await b.runRawCode('export default 4')

    expect(seen).toEqual([1, 2, 3, 4])
    await a.dispose()
    await b.dispose()
  })

  test('dispose() sends Close before ending the socket', async () => {
    let sent!: Promise<number[]>
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      sent = framesUntilEnd(socket, reader)
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    await client.dispose()

    expect(await sent).toEqual([TsToRustMessageTypes.Close])
  })

  test('a first frame that cannot be read is a lost connection', async () => {
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      socket.write(Buffer.alloc(4)) // no frame is 0 bytes long
    })
    const error = await RuntimeIpcClient.connect({ socketPath, descriptorToken }).catch((e: unknown) => e)
    expect(error).toBeInstanceOf(ConnectionLostError)
    expect((error as Error).message).toMatch(/frame length/)
  })

  test('a connection torn down after an unanswered hard abort ends without Close', async () => {
    let sent!: Promise<number[]>
    let runArrived!: () => void
    const arrived = new Promise<void>((resolve) => {
      runArrived = resolve
    })
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      await reader.readFrame() // Run
      // Never answer: the Terminate goes unacknowledged and the grace timer tears down.
      sent = framesUntilEnd(socket, reader)
      runArrived()
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const controller = new AbortController()
    const run = client.runRawCode('export default 1', { hardAbortSignal: controller.signal })
    run.catch(() => {})
    await arrived
    controller.abort()
    await expect(run).rejects.toThrow('run was aborted')
    expect(client.usable).toBe(false)
    await client.dispose()

    expect(await sent).toEqual([TsToRustMessageTypes.Terminate])
  })

  test('stats() decodes a StatsResult and rejects unexpected frame types', async () => {
    // StatsPayload: all-zero counters, a 7-byte budget mark, zero
    // RSS/hard-line, latch off, no prefixes (§5.9 layout).
    const statsPayload = Buffer.alloc(4 * 4 + 8 * 4 + 1 + 4)
    statsPayload.writeBigUInt64BE(7n, 4 * 4 + 8)
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)

      // First Stats request: answered correctly, with a Log frame in front
      // (legal on any connection, must be skipped).
      await reader.readFrame()
      socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Log, Buffer.from([0, 0, 0, 0, 0])))
      socket.write(encodeRustToTsFrame(RustToTsMessageTypes.StatsResult, statsPayload))

      // Second Stats request: answered with a frame that is illegal on the
      // control connection — the client must fail loudly, not wait forever.
      await reader.readFrame()
      socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.from('nonsense')))
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const stats = await client.stats()
    expect(stats.warmBudgetBytes).toBe(7)
    expect(stats.prefixes).toEqual([])

    await expect(client.stats()).rejects.toThrow(/Result frame carries runId/)
    await client.dispose()
  })

  test('precompile() rejects unexpected frame types (aligned with stats())', async () => {
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)

      // Precompile is bridge-less: a Result frame here is protocol desync.
      await reader.readFrame()
      socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.from('nonsense')))
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    await expect(client.precompile({ id: crypto.randomUUID(), code: 'export const x = 1' }))
      .rejects
      .toThrow(/Result frame carries runId/)
    await client.dispose()
  })

  test('concurrent precompiles match replies by requestId, not arrival order', async () => {
    // Precompiles are answered on runtime worker threads, so replies can
    // return out of request order on a shared connection. The router must
    // match by the echoed requestId — FIFO matching would hand caller A
    // caller B's reply.
    const successPayload = (requestId: number): Buffer => {
      const head = Buffer.alloc(6)
      head.writeUInt32BE(requestId, 0)
      head[4] = 1 // ok
      head[5] = 0 // no error
      return head
    }
    let first = 0
    let second = 0
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      const idOf = (frame: { payload: Uint8Array }): number =>
        Buffer.from(frame.payload.buffer, frame.payload.byteOffset, 4).readUInt32BE(0)
      first = idOf(await reader.readFrame())
      second = idOf(await reader.readFrame())

      // Answer the SECOND request first.
      socket.write(encodeRustToTsFrame(
        RustToTsMessageTypes.PrecompileResult,
        successPayload(second),
      ))
      socket.write(encodeRustToTsFrame(
        RustToTsMessageTypes.PrecompileResult,
        successPayload(first),
      ))
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const [a, b] = await Promise.all([
      client.precompile({ id: crypto.randomUUID(), code: 'export const a = 1' }),
      client.precompile({ id: crypto.randomUUID(), code: 'export const b = 2' }),
    ])
    expect(first).not.toBe(second)
    expect(decodePrecompileResultPayload(a.reply)).toEqual({ ok: true, requestId: first })
    expect(decodePrecompileResultPayload(b.reply)).toEqual({ ok: true, requestId: second })
    await client.dispose()
  })

  test('disposePrefix resolves on the DisposePrefixResult that echoes its requestId', async () => {
    let answer!: () => void
    let sent!: { messageType: number, requestId: number }
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      const frame = await reader.readFrame()
      const payload = Buffer.from(frame.payload.buffer, frame.payload.byteOffset, frame.payload.byteLength)
      sent = { messageType: frame.messageType, requestId: payload.readUInt32BE(0) }
      answer = () => {
        const reply = Buffer.alloc(4)
        reply.writeUInt32BE(sent.requestId, 0)
        socket.write(encodeRustToTsFrame(RustToTsMessageTypes.DisposePrefixResult, reply))
      }
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    let settled = false
    const disposed = client.disposePrefix('p').then((answered) => {
      settled = true
      return answered
    })
    await vi.waitFor(() => expect(answer).toBeTypeOf('function'))
    expect(sent.messageType).toBe(TsToRustMessageTypes.DisposePrefix)
    await new Promise((resolve) => {
      setTimeout(resolve, 20)
    })
    expect(settled).toBe(false)
    answer()
    expect(await disposed).toBe(true)
    expect(settled).toBe(true)
    await client.dispose()
  })

  test('a pending disposePrefix resolves false when the connection goes away', async () => {
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      await reader.readFrame() // DisposePrefix, never answered
      socket.destroy()
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    expect(await client.disposePrefix('p')).toBe(false)
    await client.dispose()
  })

  test('rejects when the runtime reports a handshake error status', async () => {
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      socket.write(
        encodeRustToTsFrame(
          RustToTsMessageTypes.Hello,
          encodeHelloPayload({
            status: HelloStatus.V8FormatMismatch,
            version: VERSION,
            childId: 1n,
            kind: 0,
            probe: serializationProbe(),
            message: 'V8 serialization format mismatch between Node 99 and iso4-v8',
          }),
        ),
      )
    })

    await expect(
      RuntimeIpcClient.connect({ socketPath, descriptorToken }),
    ).rejects.toThrow(/V8 serialization format mismatch/)
  })

  test('a version mismatch rejects with ERR_VERSION_MISMATCH naming both versions', async () => {
    // Only the front is valid: past the version, another version's layout may differ.
    const front = Buffer.concat([
      Buffer.from([HelloStatus.VersionMismatch]),
      Buffer.from([0, 0, 0, 5]),
      Buffer.from('9.9.9'),
      Buffer.from([0xEE]),
    ])
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Hello, front))
    })

    const error = await RuntimeIpcClient.connect({ socketPath, descriptorToken }).catch((e: unknown) => e)
    expect(error).toBeInstanceOf(HandshakeError)
    expect((error as HandshakeError).code).toBe('ERR_VERSION_MISMATCH')
    expect((error as Error).message).toContain(`@iso4/sandbox is ${VERSION}`)
    expect((error as Error).message).toContain('the iso4-v8 binary is 9.9.9')
  })

  test('rejects when the runtime probe cannot be deserialized here', async () => {
    // A probe claiming a serialization format this Node cannot read. The
    // version byte alone would not catch a corrupt blob, so the client
    // deserializes the probe empirically.
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      socket.write(
        encodeRustToTsFrame(
          RustToTsMessageTypes.Hello,
          encodeHelloPayload({
            status: HelloStatus.Ok,
            version: VERSION,
            childId: 1n,
            kind: 0,
            probe: Buffer.from([0xFF, 0x63, 0x30]),
            message: '',
          }),
        ),
      )
    })

    await expect(
      RuntimeIpcClient.connect({ socketPath, descriptorToken }),
    ).rejects.toThrow(/V8 serialization format mismatch/)
  })

  test('a Hello in the pre-facts layout rejects as a HandshakeError naming the remedy', async () => {
    // An older binary: status, probe, message — no child id, kind or key.
    const probe = serializationProbe()
    const oldHello = Buffer.concat([
      Buffer.from([HelloStatus.Ok]),
      Buffer.from([0, 0, 0, probe.byteLength]),
      probe,
      Buffer.from([0, 0, 0, 0]),
    ])
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Hello, oldHello))
    })

    const error = await RuntimeIpcClient.connect({ socketPath, descriptorToken }).catch((e: unknown) => e)
    expect(error).toBeInstanceOf(HandshakeError)
    expect((error as Error).message).toMatch(/does not match this host's layout \(.+\)/)
    expect((error as Error).message).toMatch(/Update @iso4\/sandbox and @iso4\/v8-\* together/)
  })

  test('rejects when the first runtime frame is not a Hello', async () => {
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.from('nope')),
      )
    })

    await expect(
      RuntimeIpcClient.connect({ socketPath, descriptorToken }),
    ).rejects.toThrow(/expected a Hello frame/)
  })

  test('a failed handshake ends the connection without Close', async () => {
    let sent!: Promise<number[]>
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      sent = framesUntilEnd(socket, reader)
      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.from('nope')),
      )
    })

    await expect(
      RuntimeIpcClient.connect({ socketPath, descriptorToken }),
    ).rejects.toThrow(/expected a Hello frame/)
    expect(await sent).toEqual([])
  })

  test('handles BridgeCall: dispatches to handler, sends BridgeResponse, awaits Result', async () => {
    // Simulate Rust sending a BridgeCall mid-run, then sending a Result.
    // Build the BridgeCall payload manually:
    //   u32 runId=1, u32 callId=0, u8 targetKind=0, u8 specifierPresent=0,
    //   String "greet" (u32 len + bytes),
    //   value slot: u32 blobLen + one blob holding the whole args array
    const enc = (s: string) => {
      const b = Buffer.from(s, 'utf8')
      const h = Buffer.allocUnsafe(4)
      h.writeUInt32BE(b.byteLength, 0)
      return Buffer.concat([h, b])
    }
    const argsBlob = serializeValue(['world'])
    const argsLen = Buffer.allocUnsafe(4)
    argsLen.writeUInt32BE(argsBlob.byteLength, 0)
    const bridgeCallPayload = Buffer.concat([
      Buffer.from([0, 0, 0, 1]), // runId = 1 (the client's first run)
      Buffer.from([0, 0, 0, 0]), // callId = 0
      Buffer.from([0]), // targetKind = global
      Buffer.from([0]), // specifier absent
      enc('greet'), // exportName
      argsLen,
      argsBlob,
    ])

    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      const runFrame = await reader.readFrame() // Run
      const runId = Buffer.from(
        runFrame.payload.buffer,
        runFrame.payload.byteOffset,
        runFrame.payload.byteLength,
      ).readUInt32BE(0)

      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.BridgeCall, bridgeCallPayload),
      )

      // Read the BridgeResponse the client sends back
      const responseFrame = await reader.readFrame()
      // BridgeResponse is TS→Rust type byte 0x06
      expect(responseFrame.messageType).toBe(TsToRustMessageTypes.BridgeResponse)

      // Send a Result frame to complete the run, echoing the runId it answers.
      socket.write(
        encodeRustToTsFrame(
          RustToTsMessageTypes.Result,
          resultPayload(runId, 'payload'),
        ),
      )
    })

    const dispatched: unknown[] = []
    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const raw = await client.runRawCode('export default 1', {
      globals: [{ kind: 'bridge', name: 'greet' }],
      dispatch: {
        greet: (...args: unknown[]) => {
          dispatched.push(args[0])
          return 'hello'
        },
      },
    })
    expect(Buffer.from(raw.result).subarray(8).toString('utf8')).toBe('payload')
    expect(dispatched).toEqual(['world'])
    await client.dispose()
  })

  test('a BridgeCall for a run not in flight is discarded, not dispatched', async () => {
    // The router owns attribution: a BridgeCall is delivered to the run its
    // leading runId names, and one whose run completed while the frame was in
    // flight is dropped — the mirror of the runtime discarding late
    // BridgeResponses. Dispatching it to whichever run happens to be draining
    // would hand one run's call to another run's handler.
    const foreignRunCall = bridgeCallPayload(9, 2, 'greet')

    let strayFrameType: number | undefined
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      const runFrame = await reader.readFrame()
      const runId = Buffer.from(
        runFrame.payload.buffer,
        runFrame.payload.byteOffset,
        runFrame.payload.byteLength,
      ).readUInt32BE(0)

      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.BridgeCall, foreignRunCall),
      )
      socket.write(
        encodeRustToTsFrame(
          RustToTsMessageTypes.Result,
          resultPayload(runId, 'payload'),
        ),
      )
      // Anything arriving after this point would be a response to the
      // discarded call — record it so the test can prove there was none.
      const stray = await reader.readFrame()
      strayFrameType = stray.messageType
    })

    const dispatched: unknown[] = []
    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const raw = await client.runRawCode('export default 1', {
      globals: [{ kind: 'bridge', name: 'greet' }],
      dispatch: {
        greet: (...args: unknown[]) => {
          dispatched.push(args[0])
          return 'hello'
        },
      },
    })

    expect(Buffer.from(raw.result).subarray(8).toString('utf8')).toBe('payload')
    await new Promise((r) => {
      setTimeout(r, 20)
    })
    expect(dispatched).toEqual([])
    expect(strayFrameType).toBeUndefined()
    expect(client.usable).toBe(true)
    await client.dispose()
  })

  test('a bridge response too large to encode is answered as an error, not swallowed', async () => {
    // The success arm caught serializeHostValue but not the encode+write that
    // follows, and the trailing .catch discarded it — so no BridgeResponse was
    // ever written and the sandbox's awaited promise never settled. The run then
    // hung to the wall deadline.
    const enc = (s: string): Buffer => {
      const b = Buffer.from(s, 'utf8')
      const h = Buffer.allocUnsafe(4)
      h.writeUInt32BE(b.byteLength, 0)
      return Buffer.concat([h, b])
    }
    const argsBlob = serializeValue([])
    const argsLen = Buffer.allocUnsafe(4)
    argsLen.writeUInt32BE(argsBlob.byteLength, 0)
    const bridgeCallPayload = Buffer.concat([
      Buffer.from([0, 0, 0, 1]), // runId = 1 (the client's first run)
      Buffer.from([0, 0, 0, 3]), // callId = 3
      Buffer.from([0]), // targetKind = global
      Buffer.from([0]), // specifier absent
      enc('big'),
      argsLen,
      argsBlob,
    ])

    let responseOk: number | undefined
    let responseCallId: number | undefined
    let responseMessage: string | undefined
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      const runFrame = await reader.readFrame()
      const runId = Buffer.from(
        runFrame.payload.buffer,
        runFrame.payload.byteOffset,
        runFrame.payload.byteLength,
      ).readUInt32BE(0)

      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.BridgeCall, bridgeCallPayload),
      )

      const responseFrame = await reader.readFrame()
      const view = Buffer.from(
        responseFrame.payload.buffer,
        responseFrame.payload.byteOffset,
        responseFrame.payload.byteLength,
      )
      responseCallId = view.readUInt32BE(4) // after the echoed runId
      responseOk = view.readUInt8(8)
      // Failure layout: u32 runId, u32 callId, u8 ok, String code,
      // String name, String message. Walk to the message.
      let at = 9
      for (let i = 0; i < 2; i++) at += 4 + view.readUInt32BE(at)
      responseMessage = view.subarray(at + 4, at + 4 + view.readUInt32BE(at)).toString('utf8')

      socket.write(
        encodeRustToTsFrame(
          RustToTsMessageTypes.Result,
          resultPayload(runId, 'payload'),
        ),
      )
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const raw = await client.runRawCode('export default 1', {
      globals: [{ kind: 'bridge', name: 'big' }],
      dispatch: {
        // Serializes fine, but the framed payload exceeds the 64 MiB ceiling.
        big: () => new Uint8Array(65 * 1024 * 1024),
      },
    })

    expect(responseCallId).toBe(3)
    expect(responseOk).toBe(0)
    // Pin the path: this must be the framing ceiling, not the
    // serializeHostValue catch that already worked before this fix.
    expect(responseMessage).toMatch(/exceeds max frame length/)
    expect(Buffer.from(raw.result).subarray(8).toString('utf8')).toBe('payload')
    expect(client.usable).toBe(true)

    await client.dispose()
  })

  test('runId wraps past 2³¹ as an unsigned value', async () => {
    // `& 0xffffffff` coerces through ToInt32, so the counter used to go
    // negative at 2³¹ and every later run died in writeU32 with
    // ERR_OUT_OF_RANGE before a byte reached the wire. Seeded at the boundary
    // rather than incremented 2³¹ times.
    let sentRunId: number | undefined
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      const runFrame = await reader.readFrame()
      sentRunId = Buffer.from(
        runFrame.payload.buffer,
        runFrame.payload.byteOffset,
        runFrame.payload.byteLength,
      ).readUInt32BE(0)
      socket.write(
        encodeRustToTsFrame(
          RustToTsMessageTypes.Result,
          resultPayload(sentRunId, 'payload'),
        ),
      )
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    ;(client as unknown as { runIds: { last: number } }).runIds.last = 0x7FFFFFFF

    await expect(client.runRawCode('export default 42')).resolves.toBeDefined()
    expect(sentRunId).toBe(0x80000000)

    await client.dispose()
  })

  test('rejects a Result carrying another run\'s runId and tears the connection down', async () => {
    // The cross-run disclosure: a connection that went back to the pool while
    // the runtime was still mid-run answers the next run with the previous
    // run's Result. Simulated directly by answering with runId + 1 — the frame
    // is otherwise perfectly well-formed, which is exactly why nothing but the
    // runId can catch it.
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      const runFrame = await reader.readFrame()
      const sentRunId = Buffer.from(
        runFrame.payload.buffer,
        runFrame.payload.byteOffset,
        runFrame.payload.byteLength,
      ).readUInt32BE(0)

      socket.write(
        encodeRustToTsFrame(
          RustToTsMessageTypes.Result,
          resultPayload(sentRunId + 1, 'someone else\'s exports'),
        ),
      )
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })

    await expect(client.runRawCode('export default 42')).rejects.toThrow(
      /Result frame carries runId .* but no run with that id is awaiting a Result/,
    )
    // The pool must not get this connection back: the peer is answering runs
    // that are not ours, and the stream stays offset for every future run.
    expect(client.usable).toBe(false)

    await client.dispose()
  })

  test('answers an undecodable BridgeCall with an error response and keeps the connection', async () => {
    // Guest-controlled bytes the host cannot rebuild (the real trigger is a
    // host type the sandbox accepted and this Node rejects). The callId sits
    // ahead of the args blob, so the call is still answerable — the run must
    // complete normally and the connection must survive, rather than the
    // decode throw escaping and costing a pool slot.
    const enc = (s: string): Buffer => {
      const b = Buffer.from(s, 'utf8')
      const h = Buffer.allocUnsafe(4)
      h.writeUInt32BE(b.byteLength, 0)
      return Buffer.concat([h, b])
    }
    const garbageArgs = Buffer.from([0xFF, 0xFF, 0xFF, 0xFF])
    const argsLen = Buffer.allocUnsafe(4)
    argsLen.writeUInt32BE(garbageArgs.byteLength, 0)
    const undecodableCall = Buffer.concat([
      Buffer.from([0, 0, 0, 1]), // runId = 1 (the client's first run)
      Buffer.from([0, 0, 0, 7]), // callId = 7
      Buffer.from([0]), // targetKind = global
      Buffer.from([0]), // specifier absent
      enc('greet'),
      argsLen,
      garbageArgs, // not a valid V8 serialization blob
    ])

    let responseOk: number | undefined
    let responseCallId: number | undefined
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      const runFrame = await reader.readFrame()
      const runId = Buffer.from(
        runFrame.payload.buffer,
        runFrame.payload.byteOffset,
        runFrame.payload.byteLength,
      ).readUInt32BE(0)

      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.BridgeCall, undecodableCall),
      )

      // The client must still answer, so the runtime is never left parked.
      const responseFrame = await reader.readFrame()
      expect(responseFrame.messageType).toBe(TsToRustMessageTypes.BridgeResponse)
      const view = Buffer.from(
        responseFrame.payload.buffer,
        responseFrame.payload.byteOffset,
        responseFrame.payload.byteLength,
      )
      responseCallId = view.readUInt32BE(4) // after the echoed runId
      responseOk = view.readUInt8(8)

      socket.write(
        encodeRustToTsFrame(
          RustToTsMessageTypes.Result,
          resultPayload(runId, 'payload'),
        ),
      )
    })

    const dispatched: unknown[] = []
    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const raw = await client.runRawCode('export default 1', {
      globals: [{ kind: 'bridge', name: 'greet' }],
      dispatch: {
        greet: (...args: unknown[]) => {
          dispatched.push(args[0])
          return 'hello'
        },
      },
    })

    // Answered as a failure, against the right call, and the handler never ran.
    expect(responseCallId).toBe(7)
    expect(responseOk).toBe(0)
    expect(dispatched).toEqual([])
    // The run completed and the connection is still poolable.
    expect(Buffer.from(raw.result).subarray(8).toString('utf8')).toBe('payload')
    expect(client.usable).toBe(true)

    await client.dispose()
  })
})

describe('RuntimeIpcClient run router (multiplexed)', () => {
  // The shipped model: N concurrent runs over ONE connection,
  // with bridge traffic, aborts, and waitUntil epilogues interleaved —
  // every frame routed by the run id it leads with.

  /**
   * Read a frame and return its payload as a Buffer view.
   * @param frame
   * @param frame.payload
   */
  function payloadOf(frame: { payload: Uint8Array }): Buffer {
    return Buffer.from(frame.payload.buffer, frame.payload.byteOffset, frame.payload.byteLength)
  }

  test('routes concurrent runs over one connection, Results out of order', async () => {
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)

      const runIds: number[] = []
      for (let i = 0; i < 3; i++)
        runIds.push(payloadOf(await reader.readFrame()).readUInt32BE(0))

      // Answer in reverse arrival order — each Result must still land on the
      // run whose id it carries, not on whoever asked first.
      for (const id of [...runIds].reverse()) {
        socket.write(
          encodeRustToTsFrame(RustToTsMessageTypes.Result, resultPayload(id, `run-${id}`)),
        )
      }
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const runs = [
      client.runRawCode('export default 1'),
      client.runRawCode('export default 2'),
      client.runRawCode('export default 3'),
    ]
    const results = await Promise.all(runs)

    // Run ids are allocated 1..3 in call order; each caller got its own body.
    results.forEach((raw, at) => {
      const body = Buffer.from(raw.result)
      expect(body.readUInt32BE(0)).toBe(at + 1)
      expect(body.subarray(8).toString('utf8')).toBe(`run-${at + 1}`)
    })
    expect(client.usable).toBe(true)
    await client.dispose()
  })

  test('interleaves bridge traffic, an abort, and a waitUntil epilogue across runs', async () => {
    let terminatedRunId: number | undefined
    const echoedResponseRunIds: number[] = []

    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)

      const runIds: number[] = []
      for (let i = 0; i < 3; i++)
        runIds.push(payloadOf(await reader.readFrame()).readUInt32BE(0))
      const [a, b, c] = runIds as [number, number, number]

      // Bridge call to run B while A and C are also in flight.
      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.BridgeCall, bridgeCallPayload(b, 1, 'greet', ['from-b'])),
      )
      const responseB = await reader.readFrame()
      expect(responseB.messageType).toBe(TsToRustMessageTypes.BridgeResponse)
      echoedResponseRunIds.push(payloadOf(responseB).readUInt32BE(0))

      // B completes while A and C stay in flight.
      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.Result, resultPayload(b, 'b-done')),
      )

      // The host aborts C: a Terminate carrying C's id arrives; answer it
      // with C's own Result, the way the runtime's graceful abandon does.
      const terminate = await reader.readFrame()
      expect(terminate.messageType).toBe(TsToRustMessageTypes.Terminate)
      terminatedRunId = payloadOf(terminate).readUInt32BE(0)
      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.Result, resultPayload(c, 'c-aborted')),
      )

      // A's value arrives with waitUntil work pending; grace-time bridge
      // traffic still routes to A, then the RunComplete ends the run.
      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.Result, backgroundResultPayload(a)),
      )
      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.BridgeCall, bridgeCallPayload(a, 2, 'greet', ['from-grace'])),
      )
      const responseA = await reader.readFrame()
      expect(responseA.messageType).toBe(TsToRustMessageTypes.BridgeResponse)
      echoedResponseRunIds.push(payloadOf(responseA).readUInt32BE(0))
      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.RunComplete, runCompletePayload(a)),
      )
    })

    const dispatched: Array<[string, unknown]> = []
    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })

    const greet = (owner: string) => (...args: unknown[]) => {
      dispatched.push([owner, args[0]])
      return `${owner}-ok`
    }
    const controller = new AbortController()
    const runA = client.runRawCode('a', {
      globals: [{ kind: 'bridge', name: 'greet' }],
      dispatch: { greet: greet('A') },
    })
    const runB = client.runRawCode('b', {
      globals: [{ kind: 'bridge', name: 'greet' }],
      dispatch: { greet: greet('B') },
    })
    const runC = client.runRawCode('c', { signal: controller.signal })

    // B finishes first — its bridge call was answered by B's dispatcher.
    const rawB = await runB
    expect(Buffer.from(rawB.result).subarray(8).toString('utf8')).toBe('b-done')

    // Abort C: the graceful path resolves it with the runtime's own Result.
    controller.abort(new Error('lost interest'))
    const rawC = await runC
    expect(Buffer.from(rawC.result).subarray(8).toString('utf8')).toBe('c-aborted')

    // A's value arrives early; the epilogue settles after grace-time bridge
    // traffic and the RunComplete frame.
    const rawA = await runA
    expect(rawA.epilogue).toBeDefined()
    const report = await rawA.epilogue
    expect(report?.status).toBe('settled')

    expect(terminatedRunId).toBe(3) // C was the third run registered
    expect(echoedResponseRunIds).toEqual([2, 1]) // B's call, then A's grace call
    expect(dispatched).toEqual([['B', 'from-b'], ['A', 'from-grace']])
    // Nothing here broke the connection: aborts resolved gracefully and the
    // epilogue ended with its RunComplete.
    expect(client.usable).toBe(true)
    await client.dispose()
  })

  test('a grace-phase run drops out of the connection load at its Result', async () => {
    // The pool's per-connection cap reads `load`. An epilogue that kept
    // counting for its whole grace wall would push every following run onto a
    // fresh connection — two runtime threads each, never reclaimed.
    let sendGraceEnd: () => void = () => {}
    const graceEnded = new Promise<void>((r) => {
      sendGraceEnd = r
    })
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)

      const runId = payloadOf(await reader.readFrame()).readUInt32BE(0)
      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.Result, backgroundResultPayload(runId)),
      )
      await graceEnded
      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.RunComplete, runCompletePayload(runId)),
      )
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const run = client.runRawCode('export default 1')
    expect(client.load).toBe(1)

    const raw = await run
    // Value delivered, run still routed — but no longer counted.
    expect(client.load).toBe(0)
    expect(client.quiescent).toBe(false)

    sendGraceEnd()
    expect(await raw.epilogue).toBeDefined()
    // The RunComplete must not take the count below zero.
    expect(client.load).toBe(0)
    expect(client.quiescent).toBe(true)
    await client.dispose()
  })

  test('a Result for an unknown run id fails every run in flight and tears the connection down', async () => {
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      await reader.readFrame() // Run 1
      await reader.readFrame() // Run 2

      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.Result, resultPayload(99, 'nobody asked')),
      )
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const first = client.runRawCode('export default 1')
    const second = client.runRawCode('export default 2')

    // The desync is attribution loss for the whole connection, so BOTH runs
    // fail — not just whichever one a sequential drain would have blamed.
    await expect(first).rejects.toThrow(/Result frame carries runId 99/)
    await expect(second).rejects.toThrow(/Result frame carries runId 99/)
    expect(client.usable).toBe(false)
    await client.dispose()
  })

  test('connection loss mid-grace releases the run\'s stream sources', async () => {
    // A grace-phase run already resolved at its Result, so no caller-side
    // catch releases its stream registry — the router's teardown has to, or
    // an idle source keeps its host ReadableStream locked forever.
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      const runFrame = await reader.readFrame()
      const runId = payloadOf(runFrame).readUInt32BE(0)

      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.Result, backgroundResultPayload(runId)),
      )
      // Let the Result land, then die mid-grace.
      await new Promise((r) => {
        setTimeout(r, 30)
      })
      socket.destroy()
    })

    const cancelled: unknown[] = []
    const streams = new StreamSourceRegistry()
    // A source whose read never settles: the pump parks on it, so the
    // source stays registered into the grace phase.
    streams.register({
      read: () => new Promise(() => {}),
      cancel: async (reason?: unknown) => {
        cancelled.push(reason)
      },
    } as unknown as ReadableStreamDefaultReader<Uint8Array>, [])

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const raw = await client.runRawCode('export default 1', { streams })
    expect(raw.epilogue).toBeDefined()

    // Teardown resolves the epilogue with `undefined` AND releases the
    // registry — the parked reader is cancelled, nothing stays locked.
    await expect(raw.epilogue).resolves.toBeUndefined()
    expect(streams.sources.size).toBe(0)
    expect(cancelled.length).toBe(1)
    expect(client.usable).toBe(false)
    await client.dispose()
  })

  test('a handler settling after its run completed releases its late-registered streams', async () => {
    // The run's registry is released at its final frame — but an orphaned
    // handler that settles afterwards serializes its return value into that
    // same registry. The runtime discards the late response, so nothing
    // would ever pump or cancel a stream registered there: without the
    // post-write liveness check the host-side reader stays locked forever.
    let releaseHandler: () => void = () => {}
    const gate = new Promise<void>((r) => {
      releaseHandler = r
    })
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      const runFrame = await reader.readFrame()
      const runId = payloadOf(runFrame).readUInt32BE(0)
      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.BridgeCall, bridgeCallPayload(runId, 1, 'tool')),
      )
      // Complete the run while the handler is still parked on the gate.
      socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Result, resultPayload(runId, 'payload')))
      await new Promise((r) => {
        setTimeout(r, 20)
      })
      releaseHandler()
    })

    const cancelled: unknown[] = []
    // Two chunks past the inline probe and never closed — serialization must
    // register it as a stream handle, not buffer it inline.
    const body = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(new Uint8Array(65536))
        controller.enqueue(new Uint8Array(65536))
      },
      cancel(reason) {
        cancelled.push(reason ?? null)
      },
    })
    const streams = new StreamSourceRegistry()
    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const raw = await client.runRawCode('export default await tool()', {
      dispatch: {
        tool: async () => {
          await gate
          return new Response(body)
        },
      },
      streams,
    })
    expect(raw.epilogue).toBeUndefined() // the run resolved normally

    // The handler settles late; its just-registered source must be released.
    const deadline = Date.now() + 2_000
    while (cancelled.length === 0 && Date.now() < deadline) {
      await new Promise((r) => {
        setTimeout(r, 5)
      })
    }
    expect(cancelled.length).toBe(1)
    expect(streams.sources.size).toBe(0)
    // No teardown involved — the connection keeps serving.
    expect(client.usable).toBe(true)
    await client.dispose()
  })

  test('a stream frame carrying runId 0 is a desync', async () => {
    // Stream ids are per-run; with several runs multiplexed on one
    // connection an unattributed stream frame could only be routed by a
    // match-by-stream-id guess across runs. The runtime always tags stream
    // frames with a real run id, so 0 means the sides disagree — the same
    // loud teardown as a stray Result, never a silent wrong-run credit.
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      await reader.readFrame() // Run 1

      const pull = Buffer.alloc(12)
      pull.writeUInt32BE(0, 0) // runId 0 — unattributed
      pull.writeUInt32BE(1, 4) // streamId
      pull.writeUInt32BE(65536, 8) // credit
      socket.write(encodeRustToTsFrame(RustToTsMessageTypes.StreamPull, pull))
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    await expect(client.runRawCode('export default 1')).rejects.toThrow(
      /stream frame carries runId 0/,
    )
    expect(client.usable).toBe(false)
    await client.dispose()
  })

  test('a RunComplete for a run without a pending epilogue is a desync', async () => {
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      await reader.readFrame() // Run 1

      socket.write(
        encodeRustToTsFrame(RustToTsMessageTypes.RunComplete, runCompletePayload(77)),
      )
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    await expect(client.runRawCode('export default 1')).rejects.toThrow(
      /RunComplete frame carries runId 77/,
    )
    expect(client.usable).toBe(false)
    await client.dispose()
  })
})

describe('RuntimeIpcClient runs on a connection that ends', () => {
  /**
   * Connects to a runtime that reads and never answers.
   */
  async function connectSilent(): Promise<{ client: RuntimeIpcClient, seen: number[] }> {
    const seen: number[] = []
    const socketPath = await listen(async (socket) => {
      socket.on('error', () => {})
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      const gone = (): void => reader.close()
      socket.once('close', gone)
      await reader.readFrame() // Authenticate
      writeHello(socket)
      await eachFrame(socket, reader, (frame) => seen.push(frame.messageType))
    })
    return { client: await RuntimeIpcClient.connect({ socketPath, descriptorToken }), seen }
  }

  /**
   * The silent runtime, and one run it has read.
   */
  async function oneSentRun(): Promise<{ client: RuntimeIpcClient, socket: Socket, run: Promise<unknown> }> {
    const { client, seen } = await connectSilent()
    const run = client.runRawCode('1')
    run.catch(() => {})
    await vi.waitFor(() => expect(seen).toHaveLength(1), { timeout: 10_000 })
    return { client, socket: (client as unknown as { socket: Socket }).socket, run }
  }

  function socketError(code: string, syscall: string): Error {
    return Object.assign(new Error(`${syscall} ${code}`), { code, syscall })
  }

  test.each([
    ['ECONNRESET', 'read'],
    ['EPIPE', 'write'],
    ['EIO', 'read'],
  ])('%s seen by a %s is a lost connection', async (code, syscall) => {
    const { socket, run } = await oneSentRun()
    const cause = socketError(code, syscall)
    socket.destroy(cause)
    const error = await run.catch((e: unknown) => e)
    expect(error).toBeInstanceOf(ConnectionLostError)
    expect(error).toMatchObject({ code, message: `${syscall} ${code}`, syscall, cause })
  })

  test('a socket error after dispose() stays as it is', async () => {
    const { client, socket, run } = await oneSentRun()
    const error = socketError('EPIPE', 'write')
    const disposed = client.dispose()
    socket.emit('error', error)
    await disposed
    expect(await run.catch((e: unknown) => e)).toBe(error)
  })

  test('a hard abort whose time runs out during dispose() does not turn the other runs into lost ones', async () => {
    const { client, seen } = await connectSilent()
    const hard = new AbortController()
    const aborted = client.runRawCode('1', { hardAbortSignal: hard.signal }).catch((e: unknown) => e)
    const other = client.runRawCode('1').catch((e: unknown) => e)
    await vi.waitFor(() => expect(seen).toHaveLength(2), { timeout: 10_000 })
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
    try {
      hard.abort()
      const disposed = client.dispose()
      // Before Node reports the socket as closed.
      vi.advanceTimersByTime(10_000)
      expect(await aborted).toBeInstanceOf(RunAbortedError)
      const error = await other
      expect(error).toBeInstanceOf(Error)
      expect(error).not.toBeInstanceOf(ConnectionLostError)
      await disposed
    } finally {
      vi.useRealTimers()
    }
  })

  test.each(['signal', 'hardAbortSignal'] as const)('a %s that fires after the run failed does not make it an aborted one', async (by) => {
    const { client, seen } = await connectSilent()
    const { socket, reader, runs } = client as unknown as { socket: Socket, reader: FrameReader, runs: Map<number, unknown> }
    // The run hears that its request went out only when the test says so.
    const write = socket.write.bind(socket)
    let written!: () => void
    socket.write = ((frame: Buffer, done: (error?: Error | null) => void) =>
      write(frame, (error) => {
        written = () => done(error)
      })) as Socket['write']
    const controller = new AbortController()
    const run = client.runRawCode('1', { [by]: controller.signal }).catch((e: unknown) => e)
    await vi.waitFor(() => expect(seen).toHaveLength(1), { timeout: 10_000 })
    await vi.waitFor(() => expect(written).toBeDefined(), { timeout: 10_000 })
    const desync = new ProtocolDesyncError('no frame')
    reader.close(desync)
    await vi.waitFor(() => expect(runs.size).toBe(0), { timeout: 10_000 })
    controller.abort('too late')
    written()
    expect(await run).toBe(desync)
    await client.dispose()
  })

  test('a release that aborts the runs of a lost connection does not make them aborted ones', async () => {
    const { client, seen } = await connectSilent()
    const controller = new AbortController()
    const { signal } = controller
    // As the `cancel()` of a stream the caller passed in may do.
    const streams = new StreamSourceRegistry()
    streams.releaseAll = () => controller.abort('mine')
    const runs = [{ streams, signal }, { signal }].map((options) => client.runRawCode('1', options).catch((e: unknown) => e))
    await vi.waitFor(() => expect(seen).toHaveLength(2), { timeout: 10_000 })
    const { socket } = client as unknown as { socket: Socket }
    socket.destroy(socketError('EPIPE', 'write'))
    for (const error of await Promise.all(runs))
      expect(error).toBeInstanceOf(ConnectionLostError)
    expect(signal.aborted).toBe(true)
  })

  test.each([
    ['of a run nobody waits for', 7, false],
    ['that cannot be read', 1, false],
    ['that can be read', 1, true],
  ] as const)('the allowance of a result %s', async (_what, runId, readable) => {
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      await reader.readFrame() // Run
      const result = resultPayload(runId, 'answer')
      result.writeUInt32BE(12, 4)
      socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Result, result))
    })
    const allowances: number[] = []
    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken, onSlotAllowance: (n) => allowances.push(n) })
    const outcome = await client.runRawCode('1', {
      readResult: () => {
        if (!readable)
          throw new Error('short')
      },
    }).catch((e: unknown) => e)
    expect(outcome instanceof ProtocolDesyncError).toBe(!readable)
    expect(outcome instanceof Error).toBe(!readable)
    expect(allowances).toEqual(readable ? [12] : [])
    await client.dispose()
  })

  test('a peer that ends the connection: the run is lost', async () => {
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      await reader.readFrame() // Run
      socket.end()
    })
    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const error = await client.runRawCode('1').catch((e: unknown) => e)
    expect(error).toBeInstanceOf(ConnectionLostError)
    expect(error).toMatchObject({ message: 'socket ended' })
    expect((client as unknown as { peerEnded: boolean }).peerEnded).toBe(true)
  })

  test('a connection nobody accepts is a lost one', async () => {
    const socketPath = await listen(() => {})
    const gone = `${socketPath}.gone`
    // The name stays behind without its listener.
    await link(socketPath, gone)
    await cleanupServer()
    const error = await RuntimeIpcClient.connect({ socketPath: gone, descriptorToken }).catch((e: unknown) => e)
    expect(error).toBeInstanceOf(ConnectionLostError)
    expect(error).toMatchObject({ code: 'ECONNREFUSED' })
  })

  test('an open connection keeps one error listener and none for its connecting', async () => {
    const { client } = await connectSilent()
    const { socket } = client as unknown as { socket: Socket }
    const listeners = [socket.listenerCount('error'), socket.listenerCount('connect')]
    await client.dispose()
    expect(listeners).toEqual([1, 0])
  })

  test('the error of a failed write counts as a lost connection, after dispose() only if the peer ended it', async () => {
    const { client, socket, run } = await oneSentRun()
    const lossOf = (error: Error) => (client as unknown as { lossOf: (error: Error) => Error }).lossOf(error)
    const destroyed = Object.assign(new Error('destroyed'), { code: 'ERR_STREAM_DESTROYED' })
    expect(lossOf(destroyed)).toBeInstanceOf(ConnectionLostError)

    await client.dispose()
    expect(await run.catch((e: unknown) => e)).toBeInstanceOf(Error)
    expect(lossOf(destroyed)).toBe(destroyed)
    for (const code of ['EPIPE', 'ECONNRESET'])
      expect(lossOf(socketError(code, 'write'))).toBeInstanceOf(ConnectionLostError)
    // The first failure behind it was the peer's.
    Object.defineProperty(socket, 'errored', { value: socketError('EPIPE', 'write'), configurable: true })
    expect(lossOf(destroyed)).toBeInstanceOf(ConnectionLostError)
    Object.defineProperty(socket, 'errored', { value: null })
    expect(lossOf(destroyed)).toBe(destroyed);
    (client as unknown as { peerEnded: boolean }).peerEnded = true
    expect(lossOf(destroyed)).toBeInstanceOf(ConnectionLostError)
  })

  test('a request that cannot be written is a lost connection', async () => {
    const { client } = await connectSilent()
    const { socket } = client as unknown as { socket: Socket }
    const cause = socketError('EIO', 'write')
    socket._write = (_chunk, _encoding, done) => done(cause)
    const error = await client.runRawCode('1').catch((e: unknown) => e)
    expect(error).toBeInstanceOf(ConnectionLostError)
    expect(error).toMatchObject({ code: 'EIO', cause })
  })

  test('a result that cannot be read ends the connection with its reason, before the next message is looked at', async () => {
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      await reader.readFrame()
      await reader.readFrame()
      const result = (runId: number) => encodeRustToTsFrame(RustToTsMessageTypes.Result, backgroundResultPayload(runId))
      socket.write(Buffer.concat([result(1), result(2)]))
    })
    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const cause = new Error('short')
    const second = vi.fn()
    const runs = [() => {
      throw cause
    }, second].map((readResult) => client.runRawCode('1', { readResult }).catch((e: unknown) => e))
    const [error, other] = await Promise.all(runs)
    expect(error).toBeInstanceOf(ProtocolDesyncError)
    expect(error).toMatchObject({ message: '[@iso4/sandbox] unreadable result: short', cause })
    expect(other).toBe(error)
    expect(second).not.toHaveBeenCalled()
    expect(client.usable).toBe(false)
    await client.dispose()
  })

  test('a host function whose failure cannot be sent either: the run lost its connection', async () => {
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      await reader.readFrame() // Run
      socket.write(encodeRustToTsFrame(RustToTsMessageTypes.BridgeCall, bridgeCallPayload(1, 1, 'odd')))
    })
    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    // The value cannot be read, and what its error throws is longer than a frame may be.
    const unreadable = Object.defineProperty(new Error('odd'), 'message', {
      get: () => {
        throw new Error('x'.repeat(65 * 1024 * 1024))
      },
    })
    const value = Object.defineProperty({}, 'a', {
      enumerable: true,
      get: () => {
        throw unreadable
      },
    })
    const error = await client.runRawCode('1', { dispatch: { odd: async () => value } }).catch((e: unknown) => e)
    expect(error).toBeInstanceOf(ConnectionLostError)
    expect(error).toMatchObject({ givenUp: true, message: expect.stringContaining('could not be sent') })
    expect(((error as Error).cause as Error).cause).toMatchObject({ message: expect.stringContaining('length') })
    expect(client.usable).toBe(false)
  })

  test('bytes that are no frame: the run fails with the reason', async () => {
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      await reader.readFrame() // Run
      socket.write(Buffer.alloc(4)) // no frame is 0 bytes long
    })
    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const error = await client.runRawCode('1').catch((e: unknown) => e) as Error
    expect(error).toBeInstanceOf(ProtocolDesyncError)
    expect(error.message).toMatch(/unreadable frame: .*frame length/)
    expect(error.cause).toBeInstanceOf(Error)
  })
})
