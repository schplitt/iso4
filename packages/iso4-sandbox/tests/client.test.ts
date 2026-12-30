import { link, mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createServer } from 'node:net'
import type { Server, Socket } from 'node:net'
import { afterEach, describe, expect, onTestFinished, test, vi } from 'vitest'
import { ConnectionLostError, HandshakeError, PeerLostError, ProtocolDesyncError, RunAbortedError, RuntimeIpcClient } from '../src/client'
import {
  DEFAULT_MAX_FRAME_LENGTH,
  FrameReader,
  PIECE_DATA_BYTES,
  PIECE_MAX_FRAME,
  HelloStatus,
  VERSION,
  RustToTsMessageTypes,
  TsToRustMessageTypes,
  decodeAuthenticatePayload,
  decodePrecompileResultPayload,
  encodeHelloPayload,
  encodePieceHead,
  encodePrecompilePayload,
  encodeRunPayload,
  encodeRustToTsFrame,
} from '../src/ipc'
import { serializationProbe, serializeValue } from '../src/v8-codec'
import { DESCRIPTOR_TOKEN_LEN, StreamSourceRegistry } from '../src/web-codec'
import { Buffer } from 'node:buffer'

let server: Server | undefined
let dir: string | undefined
const handled: Promise<void>[] = []

async function cleanupServer(): Promise<void> {
  await new Promise<void>((resolve) => {
    if (!server) {
      resolve()
      return
    }
    server.close(() => resolve())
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
    // The caller hears of it first.
    await vi.waitFor(() => expect(client.usable).toBe(false))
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

  test.each([
    ['before the Hello', false],
    ['before a valid Hello', true],
  ])('a piece %s ends the handshake', async (_name, hello) => {
    const socketPath = await listen((socket) => {
      socket.resume()
      const data = Buffer.alloc(PIECE_DATA_BYTES)
      data[0] = RustToTsMessageTypes.Result
      data.writeUInt32BE(1, 1)
      socket.write(encodePieceHead(RustToTsMessageTypes.Piece, 1, 1024 * 1024, data.byteLength))
      socket.write(data)
      if (hello)
        writeHello(socket)
    })
    const error = await RuntimeIpcClient.connect({ socketPath, descriptorToken }).catch((e: unknown) => e)
    expect(error).toBeInstanceOf(HandshakeError)
    expect((error as Error).message).toContain('got message type 0x11')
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

// Kept from before a test fakes the clock.
const realNow = performance.now.bind(performance)

/**
 * Looks once per turn of the event loop, on the real clock and without a timer: a test may have faked both.
 * @param what
 * @param done
 */
async function until(what: string, done: () => boolean): Promise<void> {
  const deadline = realNow() + 20_000
  let over = false
  onTestFinished(() => {
    over = true
  })
  while (!done()) {
    if (over || realNow() > deadline)
      throw new Error(`not in 20 s: ${what}`)
    await new Promise((resolve) => {
      setImmediate(resolve)
    })
  }
}

/**
 * Fakes the clock and the timers of the client, not the turns of the event loop.
 */
function fakeClock(): void {
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'performance'] })
  onTestFinished(() => {
    vi.useRealTimers()
  })
}

/**
 * Moves the faked clock, then lets the look at the socket and what it decides happen.
 * @param ms
 */
async function pass(ms: number): Promise<void> {
  await vi.advanceTimersByTimeAsync(ms)
  for (let turn = 0; turn < 5; turn++) {
    await new Promise((resolve) => {
      setImmediate(resolve)
    })
  }
}

/**
 * Goes on behind the event loop's look at the sockets: it looks again before
 * the next `setImmediate` runs.
 */
async function afterTheSocket(): Promise<void> {
  await new Promise((resolve) => {
    setImmediate(resolve)
  })
}

/**
 * From now on each write of the client's socket ends only when the test says so.
 * @param client
 */
function holdWrites(client: RuntimeIpcClient): { socket: Socket, batches: number[], waiting: () => number, end: (error?: Error) => void } {
  const { socket } = client as unknown as { socket: Socket }
  const held: ((error?: Error | null) => void)[] = []
  // How many frames each write took.
  const batches: number[] = []
  socket._write = (_chunk, _encoding, done) => {
    batches.push(1)
    held.push(done)
  }
  // Several buffered frames go out as one batch.
  socket._writev = (chunks, done) => {
    batches.push(chunks.length)
    held.push(done)
  }
  return { socket, batches, waiting: () => held.length, end: (error) => held.shift()!(error) }
}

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
      await reader.readFrame() // Authenticate
      writeHello(socket)
      await eachFrame(socket, reader, (frame) => seen.push(frame.messageType))
    })
    return { client: await RuntimeIpcClient.connect({ socketPath, descriptorToken }), seen }
  }

  /**
   * The silent runtime, and one run it has read.
   */
  async function oneSentRun(): Promise<{ client: RuntimeIpcClient, socket: Socket, run: Promise<unknown>, progress: { started: boolean } }> {
    const { client, seen } = await connectSilent()
    const progress = { started: false }
    const run = client.runRawCode('1', { progress })
    run.catch(() => {})
    await vi.waitFor(() => expect(seen).toHaveLength(1))
    return { client, socket: (client as unknown as { socket: Socket }).socket, run, progress }
  }

  function socketError(code: string, syscall: string): Error {
    return Object.assign(new Error(`${syscall} ${code}`), { code, syscall })
  }

  test.each([
    ['ECONNRESET', 'read', true, false],
    // A failed write can leave a Started unread.
    ['ECONNRESET', 'write', true, true],
    ['EPIPE', 'write', true, true],
    ['EPIPE', 'read', true, true],
    ['ECONNREFUSED', 'read', true, true],
    ['EIO', 'read', false, true],
  ])('%s seen by a %s: the peer ended it: %s, the run may have started: %s', async (code, syscall, byPeer, started) => {
    const { socket, run, progress } = await oneSentRun()
    const cause = socketError(code, syscall)
    socket.destroy(cause)
    const error = await run.catch((e: unknown) => e)
    expect(error).toBeInstanceOf(ConnectionLostError)
    expect(error instanceof PeerLostError).toBe(byPeer)
    expect(error).toMatchObject({ code, message: `${syscall} ${code}`, cause })
    expect(progress.started).toBe(started)
  })

  test('a reset with bytes still unread: the run may have started', async () => {
    const { socket, run, progress } = await oneSentRun()
    Object.defineProperty(socket, 'readableLength', { value: 9 })
    socket.destroy(socketError('ECONNRESET', 'read'))
    await expect(run).rejects.toThrow(PeerLostError)
    expect(progress.started).toBe(true)
  })

  test('a socket error after dispose() stays as it is', async () => {
    const { client, socket, run } = await oneSentRun()
    const error = socketError('EPIPE', 'write')
    const disposed = client.dispose()
    socket.emit('error', error)
    await disposed
    expect(await run.catch((e: unknown) => e)).toBe(error)
  })

  test('a peer that ends the connection: nothing it sent was missed', async () => {
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      await reader.readFrame() // Run
      socket.end()
    })
    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const progress = { started: false }
    const error = await client.runRawCode('1', { progress }).catch((e: unknown) => e)
    expect(error).toBeInstanceOf(PeerLostError)
    expect(error).toMatchObject({ message: 'socket ended', sawEverything: true })
    expect((client as unknown as { peerEnded: boolean }).peerEnded).toBe(true)
    expect(progress.started).toBe(false)
  })

  test('a connection nobody accepts was ended by the peer', async () => {
    const socketPath = await listen(() => {})
    const gone = `${socketPath}.gone`
    // The name stays behind without its listener.
    await link(socketPath, gone)
    await cleanupServer()
    const error = await RuntimeIpcClient.connect({ socketPath: gone, descriptorToken }).catch((e: unknown) => e)
    expect(error).toBeInstanceOf(PeerLostError)
    expect(error).toMatchObject({ code: 'ECONNREFUSED', sawEverything: false })
  })

  test('an open connection keeps one error listener and none for its connecting', async () => {
    const { client } = await connectSilent()
    const { socket } = client as unknown as { socket: Socket }
    const listeners = [socket.listenerCount('error'), socket.listenerCount('connect')]
    await client.dispose()
    expect(listeners).toEqual([1, 0])
  })

  test('a failed write is classed by who ended the connection', async () => {
    const { client, socket, run } = await oneSentRun()
    const lossOf = (error: Error) => (client as unknown as { lossOf: (error: Error) => Error }).lossOf(error)
    const destroyed = Object.assign(new Error('destroyed'), { code: 'ERR_STREAM_DESTROYED' })
    const peerLost = (error: Error) => {
      expect(error).toBeInstanceOf(PeerLostError)
      expect(error).toMatchObject({ sawEverything: false })
    }

    peerLost(lossOf(socketError('EPIPE', 'write')))
    const own = lossOf(destroyed)
    expect(own).toBeInstanceOf(ConnectionLostError)
    expect(own).not.toBeInstanceOf(PeerLostError)

    // The first failure behind it was the peer's.
    Object.defineProperty(socket, 'errored', { value: socketError('EPIPE', 'write'), configurable: true })
    peerLost(lossOf(destroyed))
    Object.defineProperty(socket, 'errored', { value: null })
    const state = client as unknown as { peerEnded: boolean }
    state.peerEnded = true
    peerLost(lossOf(destroyed))
    state.peerEnded = false

    await client.dispose()
    expect(await run.catch((e: unknown) => e)).toBeInstanceOf(Error)
    expect(lossOf(destroyed)).toBe(destroyed)
    peerLost(lossOf(socketError('EPIPE', 'write')))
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

  test.each([
    ['no frame is 0 bytes long', Buffer.alloc(4), /unreadable frame: .*frame length/, true],
    [
      'a Started that is too long',
      encodeRustToTsFrame(RustToTsMessageTypes.Started, Buffer.from([0, 0, 0, 1, 0])),
      /Started payload is 5 bytes, expected 4/,
      false,
    ],
  ])('%s: the run fails with the reason', async (_what, bytes, message, hasCause) => {
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      await reader.readFrame() // Run
      socket.write(bytes)
    })
    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const error = await client.runRawCode('1').catch((e: unknown) => e) as Error
    expect(error).toBeInstanceOf(ProtocolDesyncError)
    expect(error.message).toMatch(message)
    expect(error.cause instanceof Error).toBe(hasCause)
  })

  test('a request still buffered when the socket is destroyed has not started', async () => {
    const { client } = await connectSilent()
    const { socket, end } = holdWrites(client)
    const progress = [{ started: false }, { started: false }]
    const runs = Promise.allSettled(progress.map((p) => client.runRawCode('1', { progress: p })))
    socket.destroy()
    // The write before it still gets out.
    end()
    expect((await runs).map((run) => run.status)).toEqual(['rejected', 'rejected'])
    expect(progress).toEqual([{ started: true }, { started: false }])
  })

  test.each([
    ['in a batch with others', 3],
    ['alone behind another', 2],
  ])('a request that was buffered and failed %s may have started', async (_how, sent) => {
    const { client } = await connectSilent()
    const { batches, end } = holdWrites(client)
    const progress = Array.from({ length: sent }, () => ({ started: false }))
    const runs = Promise.allSettled(progress.map((p) => client.runRawCode('1', { progress: p })))
    end()
    // The others go out once the first is done, all in one write.
    await vi.waitFor(() => end(socketError('EIO', 'write')))
    expect((await runs).map((run) => run.status)).toEqual(progress.map(() => 'rejected'))
    expect(batches).toEqual([1, sent - 1])
    expect(progress).toEqual(progress.map(() => ({ started: true })))
  })

  test('a request that failed alone has not started', async () => {
    const { client } = await connectSilent()
    const { socket } = client as unknown as { socket: Socket }
    socket._write = (_chunk, _encoding, done) => done()
    const first = client.runRawCode('1').catch((e: unknown) => e)
    // The write is over, and what waits for it hears of that a moment later.
    expect(socket.writableLength).toBe(0)
    const { end } = holdWrites(client)
    const progress = { started: false }
    const second = client.runRawCode('1', { progress })
    await new Promise((resolve) => {
      setImmediate(resolve)
    })
    end(socketError('EIO', 'write'))
    await expect(second).rejects.toThrow(ConnectionLostError)
    expect(progress.started).toBe(false)
    expect(await first).toBeInstanceOf(ConnectionLostError)
  })
})

// 64 MiB take a slow machine many seconds: the limit is only for a hang.
describe('RuntimeIpcClient messages in pieces', { timeout: 60_000 }, () => {
  const { BridgeResponse, Piece, Precompile, Run, StreamChunk, Terminate } = TsToRustMessageTypes
  const MiB = 1024 * 1024

  interface Seen {
    type: number
    runId: number
    /**
     * Only for a piece.
     */
    left: number
    payload: Buffer
  }

  interface Fake {
    client: RuntimeIpcClient
    /**
     * Every frame after `Authenticate`, in order.
     */
    seen: Seen[]
    socket: Socket
    send: (type: Parameters<typeof encodeRustToTsFrame>[0], payload: Uint8Array) => void
  }

  let fake: Fake | undefined

  afterEach(async () => {
    await fake?.client.dispose()
    fake?.socket.destroy()
    fake = undefined
  })

  /**
   * Connects to a runtime that records what it reads and answers as `on` says.
   * @param on called for every frame
   */
  async function connect(on: (frame: Seen, fake: Fake) => void = () => {}): Promise<Fake> {
    const made = { seen: [] as Seen[] } as Fake
    made.send = (type, payload) => {
      made.socket.write(encodeRustToTsFrame(type, payload))
    }
    const socketPath = await listen(async (socket) => {
      made.socket = socket
      socket.on('error', () => {})
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      await eachFrame(socket, reader, ({ messageType, payload: bytes }) => {
        const payload = Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength)
        const frame = {
          type: messageType,
          runId: payload.byteLength >= 4 ? payload.readUInt32BE(0) : 0,
          left: messageType === Piece ? payload.readUInt32BE(4) : -1,
          payload,
        }
        made.seen.push(frame)
        on(frame, made)
      })
    })
    made.client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    fake = made
    return made
  }

  function answer(runId: number, { send }: Fake): void {
    send(RustToTsMessageTypes.Result, resultPayload(runId, 'ok'))
  }

  /**
   * What a run's pieces are, joined: type byte + payload.
   * @param seen
   * @param runId
   */
  function joined(seen: Seen[], runId: number): Buffer {
    return Buffer.concat(seen.filter((f) => f.type === Piece && f.runId === runId).map((f) => f.payload.subarray(8)))
  }

  function isLast(frame: Seen): boolean {
    return frame.type === Piece && frame.left === frame.payload.byteLength - 8 && frame.left > 0
  }

  /**
   * Short names for a run's frames, runs of pieces as one entry.
   * @param seen
   * @param runId
   */
  function story(seen: Seen[], runId: number): string[] {
    const names = seen.filter((f) => f.runId === runId).map((f) => {
      if (f.type === Piece)
        return f.left === 0 ? 'empty piece' : 'pieces'
      if (f.type === Terminate)
        return f.payload[4] === 1 ? 'hard terminate' : 'soft terminate'
      return Object.entries(TsToRustMessageTypes).find(([, type]) => type === f.type)![0]
    })
    return names.filter((name, at) => name !== 'pieces' || names[at - 1] !== 'pieces')
  }

  function call(runId: number, callId: number, name: string, to: Fake): void {
    to.send(RustToTsMessageTypes.BridgeCall, bridgeCallPayload(runId, callId, name))
  }

  async function settle(ms = 30): Promise<void> {
    await new Promise((resolve) => {
      setTimeout(resolve, ms)
    })
  }

  async function firstPiece(seen: Seen[], runId: number): Promise<void> {
    await vi.waitFor(() => expect(seen.some((f) => f.type === Piece && f.runId === runId)).toBe(true), 10_000)
  }

  const overhead = encodeRunPayload({ runId: 1, code: '' }).byteLength + 1

  test.each([
    [65535, false],
    [65536, false],
    [65537, true],
    [2 * PIECE_DATA_BYTES, true],
    [2 * PIECE_DATA_BYTES + 1, true],
    [DEFAULT_MAX_FRAME_LENGTH, true],
  ])('a Run of %i bytes arrives unchanged (in pieces: %s)', async (length, pieces) => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type === Run || isLast(frame))
        answer(frame.runId, to)
    })
    const code = 'abcdefg'.repeat(Math.ceil(length / 7)).slice(0, length - overhead)
    await client.runRawCode(code)
    const body = Buffer.concat([Buffer.of(Run), encodeRunPayload({ runId: 1, code })])
    expect(body.byteLength).toBe(length)
    if (!pieces) {
      expect(seen.map((f) => f.type)).toEqual([Run])
      expect(seen[0]!.payload.equals(body.subarray(1))).toBe(true)
      return
    }
    expect(joined(seen, 1).equals(body)).toBe(true)
    expect(seen).toHaveLength(Math.ceil(length / PIECE_DATA_BYTES))
    seen.forEach((frame, at) => {
      expect(frame.left).toBe(length - at * PIECE_DATA_BYTES)
      expect(frame.payload.byteLength - 8).toBe(Math.min(frame.left, PIECE_DATA_BYTES))
    })
    // Nothing stays scheduled once all is sent.
    expect((client as unknown as { outbound: { nextTurn: unknown } }).outbound.nextTurn).toBeUndefined()
  })

  test('a Run over the frame limit still throws before anything is sent', async () => {
    const { client, seen } = await connect((frame, to) => answer(frame.runId, to))
    await expect(client.runRawCode('x'.repeat(DEFAULT_MAX_FRAME_LENGTH - overhead + 1)))
      .rejects
      .toThrow('frame length 67108865 exceeds max frame length 67108864')
    // The caller learns the size also when it aborts at the same time.
    await expect(client.runRawCode('x'.repeat(DEFAULT_MAX_FRAME_LENGTH - overhead + 1), { signal: AbortSignal.abort() }))
      .rejects
      .toThrow('frame length 67108865')
    await client.runRawCode('1')
    expect(seen.map((f) => f.type)).toEqual([Run])
  })

  test('small runs go in between the pieces of a large one and finish first', async () => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type === Run || isLast(frame))
        answer(frame.runId, to)
    })
    const order: string[] = []
    const large = client.runRawCode('x'.repeat(16 * MiB)).then(() => order.push('large'))
    for (let i = 0; i < 5; i++) {
      await client.runRawCode('1')
      order.push('small')
    }
    await large
    expect(order).toEqual([...Array.from({ length: 5 }, () => 'small'), 'large'])
    expect(seen.findLastIndex((f) => f.type === Run)).toBeLessThan(seen.findIndex(isLast))
  })

  test('two large values take turns', async () => {
    const { client, seen } = await connect((frame, to) => {
      if (isLast(frame))
        answer(frame.runId, to)
    })
    await Promise.all([client.runRawCode('a'.repeat(8 * MiB)), client.runRawCode('b'.repeat(8 * MiB))])
    // The first gets a head start of one turn at most; from then on they alternate.
    const each = Math.ceil((8 * MiB + overhead) / PIECE_DATA_BYTES)
    expect([1, 2].map((runId) => seen.filter((f) => f.type === Piece && f.runId === runId).length)).toEqual([each, each])
    expect(seen).toHaveLength(2 * each)
    const both = seen.slice(4, -4).map((f) => f.runId)
    expect(both.every((id, at) => at === 0 || id !== both[at - 1])).toBe(true)
  })

  test('values that together exceed 64 MiB wait, and none begins before one that waits', async () => {
    const begun = new Map<number, number>()
    let most = 0
    const { client, seen } = await connect((frame, to) => {
      if (frame.type !== Piece)
        return
      if (!begun.has(frame.runId))
        begun.set(frame.runId, frame.left)
      most = Math.max(most, [...begun.values()].reduce((sum, n) => sum + n))
      if (isLast(frame)) {
        begun.delete(frame.runId)
        answer(frame.runId, to)
      }
    })
    await Promise.all([30, 30, 30, 2].map((size) => client.runRawCode('x'.repeat(size * MiB))))
    expect(most).toBeGreaterThan(60 * MiB)
    expect(most).toBeLessThanOrEqual(64 * MiB)
    const first = (runId: number): number => seen.findIndex((f) => f.runId === runId)
    expect(first(3)).toBeGreaterThan(seen.findIndex(isLast))
    expect(first(4)).toBeGreaterThan(first(3))
  })

  /**
   * The most that was announced at any point: values begun and not finished,
   * and a long whole frame beside them.
   * @param seen
   */
  function mostAnnounced(seen: Seen[]): number {
    const begun = new Map<number, number>()
    let most = 0
    for (const frame of seen) {
      const length = frame.payload.byteLength + 1
      if (frame.type === Piece && !begun.has(frame.runId))
        begun.set(frame.runId, frame.left)
      const whole = frame.type !== Piece && frame.type !== StreamChunk && length > PIECE_MAX_FRAME ? length : 0
      most = Math.max(most, [...begun.values()].reduce((sum, n) => sum + n, whole))
      if (isLast(frame) || frame.left === 0)
        begun.delete(frame.runId)
    }
    return most
  }

  function answerAll(frame: Seen, to: Fake): void {
    if (frame.type === Precompile)
      to.send(RustToTsMessageTypes.PrecompileResult, Buffer.concat([frame.payload.subarray(0, 4), Buffer.of(1, 0)]))
    else if (frame.type === Run || isLast(frame))
      answer(frame.runId, to)
  }

  test('a large prepare() waits until it fits beside the values begun; a small one does not', async () => {
    const { client, seen } = await connect(answerAll)
    const runs = [40, 20].map((size) => client.runRawCode('x'.repeat(size * MiB)))
    const code = 'abcdefg'.repeat(4 * MiB)
    const large = client.precompile({ id: 'large', code })
    const small = client.precompile({ id: 'small', code: '1' })
    const later = client.runRawCode('x'.repeat(MiB))
    await Promise.all([...runs, large, small, later])

    const [first, second] = seen.filter((f) => f.type === Precompile)
    expect(first!.payload.byteLength).toBeLessThan(PIECE_MAX_FRAME)
    expect(seen.indexOf(first!)).toBeLessThan(seen.findIndex(isLast))
    expect(second!.payload.equals(encodePrecompilePayload({ requestId: 1, id: 'large', code }).payload)).toBe(true)
    expect(seen.indexOf(second!)).toBeGreaterThan(seen.findIndex(isLast))
    expect(seen.findIndex((f) => f.runId === 3)).toBeGreaterThan(seen.indexOf(second!))
    expect(mostAnnounced(seen)).toBeLessThanOrEqual(DEFAULT_MAX_FRAME_LENGTH)
    expect(joined(seen, 1).byteLength).toBe(40 * MiB + overhead)
    expect(joined(seen, 2).byteLength).toBe(20 * MiB + overhead)
  })

  test('a prepare() that exactly fits goes out at once between the pieces, one byte more waits', async () => {
    const { client, seen } = await connect(answerAll)
    const run = client.runRawCode('x'.repeat(40 * MiB))
    const { waiting } = (client as unknown as { outbound: { waiting: Set<unknown> } }).outbound
    const empty = encodePrecompilePayload({ requestId: 1, id: 'p', code: '' }).payload.byteLength + 1
    const room = 24 * MiB - overhead
    const over = client.precompile({ id: 'p', code: 'x'.repeat(room - empty + 1) })
    expect(waiting.size).toBe(2)
    await Promise.all([run, over])
    expect(seen.findIndex((f) => f.type === Precompile)).toBeGreaterThan(seen.findIndex(isLast))
    expect(mostAnnounced(seen)).toBeLessThanOrEqual(DEFAULT_MAX_FRAME_LENGTH)
    seen.length = 0
    const again = client.runRawCode('x'.repeat(40 * MiB))
    const fits = client.precompile({ id: 'p', code: 'x'.repeat(room - empty) })
    expect(waiting.size).toBe(1)
    await Promise.all([again, fits])
    const at = seen.findIndex((f) => f.type === Precompile)
    expect(at).toBeGreaterThan(0)
    expect(at).toBeLessThan(seen.findIndex(isLast))
    expect(mostAnnounced(seen)).toBe(DEFAULT_MAX_FRAME_LENGTH)
  })

  test('no piece is sent behind a large prepare() the socket still holds', async () => {
    const { client } = await connect(() => {})
    const { socket, end } = holdWrites(client)
    const large = 'x'.repeat(3 * PIECE_DATA_BYTES)
    // The second value has not begun, so the prepare() takes its turn too.
    const calls = [client.runRawCode(large), client.runRawCode(large), client.precompile({ id: 'p', code: large })]
    const settled = Promise.allSettled(calls)
    let most = 0
    await until('the socket is empty', () => {
      if (socket.writableLength === 0)
        return true
      most = Math.max(most, socket.writableLength)
      end()
      return false
    })
    const frame = 4 + 1 + encodePrecompilePayload({ requestId: 1, id: 'p', code: large }).payload.byteLength
    expect(most).toBe(frame)
    await client.dispose()
    await settled
  })

  test('a large prepare() with nothing under way is written at once', async () => {
    const { client } = await connect(answerAll)
    const { socket } = client as unknown as { socket: Socket }
    const write = vi.spyOn(socket, 'write')
    const prepared = client.precompile({ id: 'p', code: 'x'.repeat(8 * MiB) })
    expect(write).toHaveBeenCalledTimes(1)
    await prepared
    expect(write).toHaveBeenCalledTimes(1)
  })

  test.each(['value', 'prepare()'])('a %s close to 64 MiB gets its turn under steady large traffic', async (what) => {
    const { client, seen } = await connect(answerAll)
    let big = false
    let started = 0
    let startedBefore = 0
    // Three large runs are always under way, and one small one.
    const traffic = async (code: string, runs: number): Promise<void> => {
      for (let i = 0; i < runs; i++) {
        started++
        await client.runRawCode(code)
      }
    }
    const large = 'x'.repeat(8 * MiB)
    const steady = [traffic(large, 6), traffic(large, 6), traffic(large, 6), traffic('1', 200)]
    startedBefore = started
    const code = 'x'.repeat(63 * MiB)
    const waited = (what === 'value' ? client.runRawCode(code) : client.precompile({ id: 'p', code })).then(() => {
      big = true
    })
    await Promise.all([...steady, waited])
    expect(big).toBe(true)

    const at = seen.findIndex((f) => what === 'value' ? f.left > 60 * MiB : f.type === Precompile)
    const largeBefore = new Set(seen.slice(0, at).filter((f) => f.type === Piece).map((f) => f.runId))
    expect(largeBefore.size).toBe(startedBefore - 1)
    expect(seen.slice(0, at).filter((f) => f.type === Run).length).toBeGreaterThan(1)
    expect(mostAnnounced(seen)).toBeLessThanOrEqual(DEFAULT_MAX_FRAME_LENGTH)
  }, 60_000)

  test.each([
    ['lost', PeerLostError],
    ['disposed', Error],
    ['unreadable', ProtocolDesyncError],
  ])('a prepare() that waits for room fails when the connection is %s', async (how, expected) => {
    const { client, seen, ...rest } = await connect((frame, to) => {
      if (frame.type === Piece)
        to.socket.pause()
    })
    const run = client.runRawCode('x'.repeat(40 * MiB))
    const settled = Promise.allSettled([run, client.precompile({ id: 'p', code: 'x'.repeat(40 * MiB) })])
    await firstPiece(seen, 1)
    if (how === 'lost')
      rest.socket.destroy()
    else if (how === 'unreadable')
      rest.socket.write(Buffer.alloc(4))
    else
      await client.dispose()
    for (const one of await settled)
      expect(one).toMatchObject({ status: 'rejected', reason: expect.any(expected) })
    expect(seen.some((f) => f.type === Precompile)).toBe(false)
    const { outbound, load } = client as unknown as { outbound: { idle: boolean }, load: number }
    expect([outbound.idle, load]).toEqual([true, 0])
  })

  test('the messages of one run keep their order behind a large answer', async () => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type === Run) {
        call(1, 1, 'large', to)
        call(1, 2, 'small', to)
        call(1, 3, 'large', to)
        call(1, 4, 'stream', to)
      }
      if (frame.type === StreamChunk)
        answer(1, to)
    })
    await client.runRawCode('1', {
      streams: new StreamSourceRegistry(),
      dispatch: {
        large: () => new Uint8Array(2 * MiB),
        small: () => 1,
        stream: () => new Response(new Uint8Array(65536 * 3)),
      },
    })
    await settle()
    expect(story(seen, 1).slice(0, 6)).toEqual(['Run', 'pieces', 'BridgeResponse', 'pieces', 'BridgeResponse', 'StreamChunk'])
    // The largest chunk is a longer frame than a piece and still goes whole.
    expect(seen.find((f) => f.type === StreamChunk)!.payload.byteLength).toBe(12 + 65536)
  })

  test.each(['soft', 'hard'])('a %s abort in the middle of the argument drops it at once, without Terminate', async (how) => {
    const { client, seen, socket } = await connect((frame, to) => {
      if (frame.type === Piece && seen.length === 1)
        to.socket.pause()
      if (frame.type === Run)
        answer(frame.runId, to)
    })
    const abort = new AbortController()
    const progress = { started: false }
    const run = client.runRawCode('x'.repeat(16 * MiB), {
      [how === 'soft' ? 'signal' : 'hardAbortSignal']: abort.signal,
      progress,
    })
    await firstPiece(seen, 1)
    expect(client.quiescent).toBe(false)
    abort.abort('why')
    // The runtime reads nothing now, so this did not wait for it.
    const error = await run.catch((e: unknown) => e)
    expect(error).toBeInstanceOf(RunAbortedError)
    expect((error as RunAbortedError).reason).toBe('why')
    expect(progress.started).toBe(false)
    expect(client.load).toBe(0)
    // Past the time a hard abort waits for an answer.
    await settle(150)
    expect(client.usable).toBe(true)
    socket.resume()
    await client.runRawCode('1')
    expect(story(seen, 1)).toEqual(['pieces', 'empty piece'])
    expect(client.quiescent).toBe(true)
  })

  test('a hard abort after a soft one dropped the argument sends nothing more', async () => {
    const { client, seen, socket } = await connect((frame, to) => {
      if (frame.type === Piece && seen.length === 1)
        to.socket.pause()
      if (frame.type === Run)
        answer(frame.runId, to)
    })
    const soft = new AbortController()
    const hard = new AbortController()
    const run = client.runRawCode('x'.repeat(16 * MiB), { signal: soft.signal, hardAbortSignal: hard.signal })
    await firstPiece(seen, 1)
    soft.abort()
    await expect(run).rejects.toThrow(RunAbortedError)
    hard.abort()
    socket.resume()
    await client.runRawCode('1')
    expect(story(seen, 1)).toEqual(['pieces', 'empty piece'])
  })

  test('a dropped argument gives back all its room: one of 64 MiB still fits', async () => {
    const { client, seen, socket } = await connect((frame, to) => {
      if (frame.type === Piece && seen.length === 1)
        to.socket.pause()
    })
    const abort = new AbortController()
    const run = client.runRawCode('x'.repeat(16 * MiB), { signal: abort.signal })
    await firstPiece(seen, 1)
    abort.abort()
    await expect(run).rejects.toThrow(RunAbortedError)
    socket.resume()
    // Its first piece says it got in; the rest ends with the connection.
    const next = expect(client.runRawCode('x'.repeat(DEFAULT_MAX_FRAME_LENGTH - overhead))).rejects.toThrow()
    await firstPiece(seen, 2)
    expect(seen.find((f) => f.runId === 2)!.left).toBe(DEFAULT_MAX_FRAME_LENGTH)
    await client.dispose()
    await next
  }, 60_000)

  test('an abort event without an abort drops a large argument too, and says so', async () => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type === Run)
        answer(frame.runId, to)
    })
    const { signal } = new AbortController()
    const run = client.runRawCode('x'.repeat(16 * MiB), { signal })
    signal.dispatchEvent(new Event('abort'))
    await expect(run).rejects.toThrow('run was aborted')
    await client.runRawCode('1')
    expect(story(seen, 1)).toEqual(['pieces', 'empty piece'])
  })

  test('a run whose signal had already fired drops its large argument', async () => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type === Run)
        answer(frame.runId, to)
    })
    const progress = { started: false }
    await expect(client.runRawCode('x'.repeat(16 * MiB), { signal: AbortSignal.abort(), progress })).rejects.toThrow(RunAbortedError)
    expect(progress.started).toBe(false)
    await client.runRawCode('1')
    expect(story(seen, 1)).toEqual(['pieces', 'empty piece'])
  })

  test.each(['soft', 'hard'])('a short run whose %s signal had already fired is sent, then stopped', async (how) => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type === Terminate)
        answer(frame.runId, to)
    })
    // A slow machine must not reach the time limit for the answer.
    fakeClock()
    await client.runRawCode('1', { [how === 'soft' ? 'signal' : 'hardAbortSignal']: AbortSignal.abort() })
    expect(story(seen, 1)).toEqual(['Run', `${how} terminate`])
  })

  test('the streams of a dropped argument are never read', async () => {
    const { client } = await connect()
    const activate = vi.spyOn(client as unknown as { activateStreams: () => void }, 'activateStreams')
    const reader = new ReadableStream<Uint8Array>().getReader()
    const read = vi.spyOn(reader, 'read')
    const streams = new StreamSourceRegistry()
    streams.register(reader, [])
    const abort = new AbortController()
    const run = client.runRawCode('x'.repeat(16 * MiB), { signal: abort.signal, streams })
    abort.abort()
    await expect(run).rejects.toThrow(RunAbortedError)
    await settle()
    expect(activate).not.toHaveBeenCalled()
    expect(read).not.toHaveBeenCalled()
  })

  test('a long request whose last piece fails has not started', async () => {
    const { client } = await connect()
    const { batches, waiting, end } = holdWrites(client)
    const progress = { started: false }
    const { outbound } = client as unknown as { outbound: { idle: boolean } }
    const run = client.runRawCode('x'.repeat(2 * PIECE_DATA_BYTES), { progress })
    run.catch(() => {})
    // Three pieces, each a head and its data, which can go out as one write.
    for (let frames = 0; frames < 6;) {
      await vi.waitFor(() => expect(waiting()).toBeGreaterThan(0))
      frames = batches.reduce((sum, size) => sum + size)
      if (frames === 6)
        expect([waiting(), outbound.idle]).toEqual([1, true])
      end(frames < 6 ? undefined : Object.assign(new Error('write EIO'), { code: 'EIO' }))
    }
    await expect(run).rejects.toThrow('write EIO')
    expect(progress.started).toBe(false)
  })

  /**
   * Run 1 to abort and run 2 beside it, both read by a runtime that answers nothing by itself.
   * @param options for run 1
   */
  async function twoRuns(options: Parameters<RuntimeIpcClient['runRawCode']>[1] = {}) {
    const { client, seen, socket, send } = await connect()
    const hard = new AbortController()
    const own = client.runRawCode('1', { ...options, hardAbortSignal: hard.signal })
    const other = client.runRawCode('2')
    const ended: string[] = []
    own.then(() => ended.push('own answered'), () => ended.push('own aborted'))
    other.then(() => ended.push('other answered'), () => ended.push('other lost'))
    await until('both runs are read', () => seen.length === 2)
    const { socket: ownSocket } = client as unknown as { socket: Socket }
    /**
     * Sends bytes and waits until the client has read them.
     * @param bytes
     */
    async function arrive(bytes: Uint8Array): Promise<void> {
      const to = ownSocket.bytesRead + bytes.byteLength
      socket.write(bytes)
      await until('the bytes are read', () => ownSocket.bytesRead >= to)
    }
    const logLine = encodeRustToTsFrame(RustToTsMessageTypes.Log, Buffer.from([0, 0, 0, 0, 0]))
    fakeClock()
    return { client, seen, socket, send, hard, own, other, ended, arrive, logLine }
  }

  test('a hard abort during the write of a short run sends one Terminate and ends no connection once it is answered', async () => {
    const { client, seen, send } = await connect()
    const hard = new AbortController()
    const run = client.runRawCode('1', { hardAbortSignal: hard.signal })
    fakeClock()
    hard.abort()
    await until('the Terminate arrived', () => seen.some((f) => f.type === Terminate))
    send(RustToTsMessageTypes.Result, resultPayload(1, 'payload'))
    await run
    await pass(200)
    expect(client.usable).toBe(true)
    expect(story(seen, 1)).toEqual(['Run', 'hard terminate'])
  })

  test('a hard abort drops an answer still going out at once', async () => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type === Run)
        call(1, 1, 'large', to)
      else if (frame.type === Piece && seen.length === 2)
        to.socket.pause()
    })
    const hard = new AbortController()
    const run = client.runRawCode('1', { hardAbortSignal: hard.signal, dispatch: { large: () => new Uint8Array(16 * MiB) } })
    run.catch(() => {})
    await firstPiece(seen, 1)
    const { outbound } = client as unknown as { outbound: { idle: boolean } }
    expect(outbound.idle).toBe(false)
    hard.abort()
    expect(outbound.idle).toBe(true)
    await expect(run).rejects.toThrow(RunAbortedError)
  })

  test('the caller of a hard abort hears of it after 100 ms while the connection stays open for the late answer', async () => {
    const { client, seen, send, hard, own, ended, arrive, logLine } = await twoRuns()
    hard.abort('why')
    await pass(50)
    await arrive(logLine)
    await pass(49)
    expect(ended).toEqual([])
    await pass(1)
    expect(ended).toEqual(['own aborted'])
    const error = await own.catch((e: unknown) => e) as RunAbortedError
    expect(error).toBeInstanceOf(RunAbortedError)
    expect(error.reason).toBe('why')
    let answered = false
    error.answered!.then(() => {
      answered = true
    }, () => {})
    for (let at = 0; at < 10; at++) {
      await arrive(logLine)
      await pass(90)
    }
    // It keeps its place, and its id: counted from the start again, the next run gets the first free one.
    expect([client.usable, client.load, answered]).toEqual([true, 2, false]);
    (client as unknown as { runIds: { last: number } }).runIds.last = 0
    const next = client.runRawCode('3')
    await until('the next run is read', () => seen.some((f) => f.runId === 3))
    expect(seen.filter((f) => f.type === Run).map((f) => f.runId)).toEqual([1, 2, 3])
    send(RustToTsMessageTypes.Result, resultPayload(3, 'payload'))
    await next
    await arrive(logLine)
    send(RustToTsMessageTypes.Result, resultPayload(1, 'late'))
    await until('the late answer is taken', () => client.load === 1)
    await pass(0)
    expect(answered).toBe(true)
    // Nothing is watched any more.
    await pass(10_000)
    expect(client.usable).toBe(true)
    send(RustToTsMessageTypes.Result, resultPayload(2, 'payload'))
    await until('the other run is answered', () => ended.length === 2)
    expect(ended).toEqual(['own aborted', 'other answered'])
    expect(story(seen, 1)).toEqual(['Run', 'hard terminate'])
  })

  test.each([
    ['nothing at all', 0],
    ['half a length', 2],
    ['half a message', 40],
  ])('a hard abort without an answer closes the connection 100 ms after the last byte: %s', async (_what, bytes) => {
    const { client, hard, other, ended, arrive } = await twoRuns()
    hard.abort()
    if (bytes > 0) {
      await pass(60)
      await arrive(encodeRustToTsFrame(RustToTsMessageTypes.Result, resultPayload(1, 'x'.repeat(100))).subarray(0, bytes))
    }
    await pass(99)
    expect(client.usable).toBe(true)
    await pass(1)
    expect(client.usable).toBe(false)
    const error = await other.catch((e: unknown) => e) as Error
    expect(error).toBeInstanceOf(ConnectionLostError)
    expect(error.message).toContain('an aborted run got no answer from the runtime')
    expect(ended).toEqual(['own aborted', 'other lost'])
  })

  test('bytes that came before a hard abort do not count for it', async () => {
    const { client, seen, send, hard, arrive, logLine, ended } = await twoRuns()
    // An earlier abort, answered in time: since then bytes have a time.
    hard.abort()
    await pass(60)
    await arrive(logLine)
    send(RustToTsMessageTypes.Result, resultPayload(1, 'payload'))
    await until('the first abort is answered', () => ended.length === 1)
    const later = new AbortController()
    let aborted = false
    client.runRawCode('3', { hardAbortSignal: later.signal }).catch(() => {
      aborted = true
    })
    await until('the third run is read', () => seen.some((f) => f.runId === 3))
    await pass(60)
    later.abort()
    await pass(99)
    expect([client.usable, aborted]).toEqual([true, false])
    await pass(1)
    expect([client.usable, aborted]).toEqual([false, true])
    expect(ended).toEqual(['own answered', 'other lost'])
  })

  test.each([false, true])('a hard abort without an answer closes the connection after 5 s though bytes keep coming (the first is answered: %s)', async (first) => {
    const { client, send, hard, ended, arrive, logLine } = await twoRuns()
    const later = new AbortController()
    client.runRawCode('3', { hardAbortSignal: later.signal }).catch(() => {})
    async function busy(ms: number): Promise<void> {
      for (let at = 0; at < ms; at += 50) {
        await arrive(logLine)
        await pass(50)
      }
    }
    hard.abort()
    await busy(3_000)
    // A later abort neither shortens nor extends the time of the first one.
    later.abort()
    await busy(1_950)
    if (first)
      send(RustToTsMessageTypes.Result, resultPayload(1, 'late'))
    await arrive(logLine)
    if (first) {
      await until('the late answer is taken', () => client.load === 2)
      await busy(3_000)
    }
    await pass(49)
    expect(client.usable).toBe(true)
    await pass(1)
    expect(client.usable).toBe(false)
    await until('all have ended', () => ended.length === 2)
    expect(ended).toEqual(['own aborted', 'other lost'])
  }, 20_000)

  test('a host that was busy reads what lies in the socket before it calls the runtime silent', async () => {
    const { client, socket, ended, hard, logLine, send } = await twoRuns()
    await afterTheSocket()
    hard.abort()
    // It lies in the socket when both limits are found to be over.
    socket.write(logLine)
    vi.advanceTimersByTime(200)
    await pass(0)
    expect([client.usable, ended]).toEqual([true, ['own aborted']])
    send(RustToTsMessageTypes.Result, resultPayload(1, 'late'))
    send(RustToTsMessageTypes.Result, resultPayload(2, 'payload'))
    await until('the other run is answered', () => ended.length === 2)
    expect(ended).toEqual(['own aborted', 'other answered'])
    expect(client.usable).toBe(true)
  })

  test('a host that is long busy with what its last look brought looks at the socket once more', async () => {
    const { client, seen, send } = await connect()
    const hard = new AbortController()
    // Its value takes longer than the runtime may be silent; the late answer comes meanwhile.
    const other = client.runRawCode('1', {
      readResult: () => {
        send(RustToTsMessageTypes.Result, resultPayload(2, 'late'))
        vi.advanceTimersByTime(150)
      },
    })
    const own = client.runRawCode('2', { hardAbortSignal: hard.signal })
    own.catch(() => {})
    await until('both runs are read', () => seen.length === 2)
    fakeClock()
    await afterTheSocket()
    hard.abort()
    send(RustToTsMessageTypes.Result, resultPayload(1, 'payload'))
    vi.advanceTimersByTime(100)
    await expect(own).rejects.toThrow(RunAbortedError)
    await other
    await pass(1)
    expect([client.usable, client.load]).toEqual([true, 0])
  })

  test('an answer this side comes to only after 100 ms is late', async () => {
    const { client, seen } = await connect()
    const { reader } = client as unknown as { reader: FrameReader }
    const hard = new AbortController()
    const read = vi.fn()
    // Its value takes too long. Only the clock is faked, so that no timer comes first.
    const other = client.runRawCode('1', {
      readResult: () => {
        vi.advanceTimersByTime(150)
      },
    })
    const own = client.runRawCode('2', { hardAbortSignal: hard.signal, readResult: read })
    own.catch(() => {})
    await until('both runs are read', () => seen.length === 2)
    vi.useFakeTimers({ toFake: ['performance'] })
    onTestFinished(() => {
      vi.useRealTimers()
    })
    hard.abort()
    reader.push(Buffer.concat([1, 2].map((runId) => encodeRustToTsFrame(RustToTsMessageTypes.Result, resultPayload(runId, 'payload')))))
    await expect(own).rejects.toThrow(RunAbortedError)
    await other
    expect(read).not.toHaveBeenCalled()
    expect([client.usable, client.load]).toEqual([true, 0])
  })

  test('a late answer with background work ends with its RunComplete, and starts nothing', async () => {
    const tool = vi.fn()
    const { client, seen, socket, send, hard, own, arrive } = await twoRuns({ dispatch: { tool } })
    hard.abort()
    await pass(60)
    await arrive(encodeRustToTsFrame(RustToTsMessageTypes.Log, Buffer.from([0, 0, 0, 0, 0])))
    await pass(40)
    await expect(own).rejects.toThrow(RunAbortedError)
    call(1, 1, 'tool', { send, socket, seen, client })
    await arrive(encodeRustToTsFrame(RustToTsMessageTypes.Started, Buffer.of(0, 0, 0, 1)))
    send(RustToTsMessageTypes.Result, backgroundResultPayload(1))
    await until('only the background work is left', () => client.load === 1)
    call(1, 2, 'tool', { send, socket, seen, client })
    // The answer came: silence is no longer a sign.
    await pass(10_000)
    expect([client.usable, client.quiescent]).toEqual([true, false])
    send(RustToTsMessageTypes.RunComplete, runCompletePayload(1))
    send(RustToTsMessageTypes.Result, resultPayload(2, 'payload'))
    await until('the connection is free', () => client.quiescent)
    expect(client.usable).toBe(true)
    expect(tool).not.toHaveBeenCalled()
    expect(story(seen, 1)).toEqual(['Run', 'hard terminate'])
  })

  test('a hard abort is heard of after 100 ms while the write of the run hangs, and its streams stay unread', async () => {
    const { client, socket } = await connect()
    const writes = holdWrites(client)
    const reader = new ReadableStream<Uint8Array>().getReader()
    const read = vi.spyOn(reader, 'read')
    const streams = new StreamSourceRegistry()
    streams.register(reader, [])
    const hard = new AbortController()
    fakeClock()
    const run = client.runRawCode('1', { hardAbortSignal: hard.signal, streams })
    let aborted = false
    run.catch(() => {
      aborted = true
    })
    hard.abort()
    await pass(50)
    const { socket: own } = client as unknown as { socket: Socket }
    const before = own.bytesRead
    socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Log, Buffer.from([0, 0, 0, 0, 0])))
    await until('the bytes are read', () => own.bytesRead > before)
    await pass(49)
    expect(aborted).toBe(false)
    await pass(1)
    expect([aborted, client.usable]).toEqual([true, true])
    writes.end()
    await pass(0)
    expect(read).not.toHaveBeenCalled()
  })

  test('a soft abort the run answered with background work ends that too', async () => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type !== Terminate)
        return
      if (seen.length === 2)
        to.send(RustToTsMessageTypes.Result, backgroundResultPayload(1))
      else
        to.send(RustToTsMessageTypes.RunComplete, runCompletePayload(1))
    })
    const soft = new AbortController()
    const run = client.runRawCode('1', { signal: soft.signal })
    await vi.waitFor(() => expect(seen).toHaveLength(1))
    soft.abort()
    expect(await (await run).epilogue).toBeDefined()
    expect(story(seen, 1)).toEqual(['Run', 'soft terminate', 'soft terminate'])
  })

  test('an aborted argument that had not begun leaves no trace on the wire', async () => {
    const { client, seen, socket } = await connect((frame, to) => {
      if (frame.type === Piece && seen.length === 1)
        to.socket.pause()
      if (isLast(frame))
        answer(frame.runId, to)
    })
    const first = client.runRawCode('x'.repeat(40 * MiB))
    const abort = new AbortController()
    const second = client.runRawCode('x'.repeat(40 * MiB), { signal: abort.signal })
    await firstPiece(seen, 1)
    abort.abort()
    await expect(second).rejects.toThrow(RunAbortedError)
    socket.resume()
    await first
    expect(story(seen, 2)).toEqual([])
  })

  test('an abort once the last piece is handed over sends Terminate as before', async () => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type === Terminate)
        answer(frame.runId, to)
    })
    const abort = new AbortController()
    const run = client.runRawCode('x'.repeat(2 * MiB), { signal: abort.signal })
    await vi.waitFor(() => expect(seen.some(isLast)).toBe(true))
    abort.abort()
    await run
    expect(story(seen, 1)).toEqual(['pieces', 'soft terminate'])
  })

  test('an abort in the middle of an answer sends Terminate, then the empty piece, then only a hard Terminate', async () => {
    const { client, seen, socket } = await connect((frame, to) => {
      if (frame.type === Run && frame.runId === 1) {
        call(1, 1, 'large', to)
        call(1, 2, 'behind', to)
        call(1, 3, 'late', to)
        call(1, 4, 'lateLarge', to)
      } else if (frame.type === Run) {
        answer(frame.runId, to)
      } else if (frame.type === Piece && seen.length === 2) {
        to.socket.pause()
      } else if (frame.type === Terminate && frame.payload[4] === 1) {
        answer(1, to)
      }
    })
    const late = lateAnswer(() => undefined)
    const lateLarge = lateAnswer()
    const soft = new AbortController()
    const hard = new AbortController()
    const run = client.runRawCode('1', {
      signal: soft.signal,
      hardAbortSignal: hard.signal,
      dispatch: {
        large: () => new Uint8Array(16 * MiB),
        behind: () => 1,
        late: late.handler,
        lateLarge: lateLarge.handler,
      },
    })
    await firstPiece(seen, 1)
    await until('both late calls came in', () => late.called() && lateLarge.called())
    soft.abort()
    await late.settleNow()
    await lateLarge.settleNow()
    // The order is the point here: no time limit for the answer.
    fakeClock()
    hard.abort()
    socket.resume()
    await run
    await client.runRawCode('1')
    expect(story(seen, 1)).toEqual(['Run', 'pieces', 'soft terminate', 'empty piece', 'hard terminate'])
    expect(client.usable).toBe(true)
  })

  test('a hard abort after a soft one still goes out when the Result came in between', async () => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type !== Terminate)
        return
      if (seen.length === 2)
        to.send(RustToTsMessageTypes.Result, backgroundResultPayload(1))
      else if (frame.payload[4] === 1)
        to.send(RustToTsMessageTypes.RunComplete, runCompletePayload(1))
    })
    const soft = new AbortController()
    const hard = new AbortController()
    const run = client.runRawCode('1', { signal: soft.signal, hardAbortSignal: hard.signal })
    await vi.waitFor(() => expect(seen).toHaveLength(1))
    soft.abort()
    const { epilogue } = await run
    hard.abort()
    expect(await epilogue).toBeDefined()
    expect(story(seen, 1).at(-1)).toBe('hard terminate')
    expect(client.usable).toBe(true)
  })

  test('a hard abort after the background work is over sends nothing', async () => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type === Run)
        to.send(RustToTsMessageTypes.Result, frame.runId === 1 ? backgroundResultPayload(1) : resultPayload(frame.runId, 'ok'))
      else if (frame.type === Terminate)
        to.send(RustToTsMessageTypes.RunComplete, runCompletePayload(1))
    })
    const soft = new AbortController()
    const hard = new AbortController()
    const { epilogue } = await client.runRawCode('1', { signal: soft.signal, hardAbortSignal: hard.signal })
    soft.abort()
    expect(await epilogue).toBeDefined()
    hard.abort()
    await client.runRawCode('1')
    expect(story(seen, 1)).toEqual(['Run', 'soft terminate'])
    expect(client.usable).toBe(true)
  })

  test('a hard abort another listener kept from the client still ends the background work', async () => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type === Terminate)
        to.send(RustToTsMessageTypes.RunComplete, runCompletePayload(1))
    })
    const hard = new AbortController()
    hard.signal.addEventListener('abort', (event) => event.stopImmediatePropagation())
    const run = client.runRawCode('1', { hardAbortSignal: hard.signal })
    await vi.waitFor(() => expect(seen).toHaveLength(1))
    hard.abort()
    fake!.send(RustToTsMessageTypes.Result, backgroundResultPayload(1))
    expect(await (await run).epilogue).toBeDefined()
    expect(story(seen, 1)).toEqual(['Run', 'hard terminate'])
  })

  /**
   * A host function that answers only when `settleNow` says so.
   * @param value what it answers, 1 MiB if not given
   */
  function lateAnswer(value: () => unknown = () => new Uint8Array(MiB)): { handler: () => Promise<unknown>, called: () => boolean, settleNow: () => Promise<void> } {
    let open!: () => void
    const gate = new Promise<void>((resolve) => {
      open = resolve
    })
    let calls = 0
    let answers = 0
    return {
      handler: async () => {
        calls++
        await gate
        answers++
        return value()
      },
      called: () => calls > 0,
      settleNow: async () => {
        expect([calls, answers]).toEqual([1, 0])
        open()
        await settle()
        expect(answers).toBe(1)
      },
    }
  }

  test.each(['a Result', 'a RunComplete', 'an abort of the background work'])('%s drops an answer still going out, and a late large one never starts', async (how) => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type === Run && frame.runId === 1) {
        if (how !== 'a Result')
          to.send(RustToTsMessageTypes.Result, backgroundResultPayload(1))
        call(1, 1, 'large', to)
        call(1, 2, 'late', to)
      } else if (frame.type === Run) {
        answer(frame.runId, to)
      }
    })
    const { socket } = fake!
    const late = lateAnswer()
    const abort = new AbortController()
    const run = client.runRawCode('1', {
      signal: abort.signal,
      dispatch: {
        large: () => {
          // Read nothing more until the run is over.
          socket.pause()
          return new Uint8Array(16 * MiB)
        },
        late: late.handler,
      },
    })
    // The answer is on its way once the socket is full.
    const answering = (): Promise<void> => vi.waitFor(() => expect((client as unknown as { socket: Socket }).socket.writableNeedDrain).toBe(true), 10_000)
    if (how === 'a Result') {
      await answering()
      answer(1, fake!)
      await run
    } else {
      const { epilogue } = await run
      await answering()
      if (how === 'an abort of the background work') {
        const { outbound } = client as unknown as { outbound: { idle: boolean } }
        expect(outbound.idle).toBe(false)
        abort.abort()
        expect(outbound.idle).toBe(true)
      }
      await settle()
      fake!.send(RustToTsMessageTypes.RunComplete, runCompletePayload(1))
      expect(await epilogue).toBeDefined()
    }
    await late.settleNow()
    socket.resume()
    await client.runRawCode('1')
    await settle()
    expect(story(seen, 1)).toEqual(how === 'an abort of the background work'
      ? ['Run', 'pieces', 'soft terminate', 'empty piece']
      : ['Run', 'pieces', 'empty piece'])
    expect(client.quiescent).toBe(true)
  })

  test.each([
    ['a Result', 'short', () => 1],
    ['a Result', 'long', () => new Uint8Array(MiB)],
    ['a RunComplete', 'short', () => 1],
    ['a RunComplete', 'long', () => new Uint8Array(MiB)],
  ])('after %s a late %s answer does not get into the message of the next run with that id', async (how, _length, value) => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type === Run) {
        call(1, 1, 'late', to)
        if (how === 'a RunComplete') {
          to.send(RustToTsMessageTypes.Result, backgroundResultPayload(1))
          to.send(RustToTsMessageTypes.RunComplete, runCompletePayload(1))
        } else {
          answer(1, to)
        }
      } else if (isLast(frame)) {
        answer(1, to)
      }
    })
    const late = lateAnswer(value)
    const { epilogue } = await client.runRawCode('1', { dispatch: { late: late.handler } })
    await epilogue
    expect(late.called()).toBe(true)
    // The ids start over after 2^32 runs.
    const { runIds } = client as unknown as { runIds: { last: number } }
    runIds.last = 0
    fake!.socket.pause()
    const next = client.runRawCode('x'.repeat(16 * MiB))
    expect(runIds.last).toBe(1)
    await late.settleNow()
    await settle()
    fake!.socket.resume()
    await next
    expect(story(seen, 1)).toEqual(['Run', 'pieces'])
    expect(joined(seen, 1).byteLength).toBe(16 * MiB + overhead)
  })

  describe('a runtime that stops reading', () => {
    /**
     * Seconds in which the socket gets its turns.
     * @param n
     */
    async function seconds(n: number): Promise<void> {
      for (let at = 0; at < n; at++)
        await pass(1000)
    }

    /**
     * Resolves once the socket of the runtime takes no more.
     */
    async function full(): Promise<void> {
      const { socket } = fake!.client as unknown as { socket: Socket }
      const left = (): number => (socket as unknown as { _handle: { writeQueueSize: number } })._handle.writeQueueSize
      for (let before = -1; left() === 0 || left() !== before;) {
        before = left()
        await settle(20)
      }
    }

    test.each([
      ['waits for room', 40 * MiB],
      ['lies in the socket', 10],
    ])('a prepare() that %s ends after 5 s without a byte taken, and so does every run', async (_where, size) => {
      const { client, socket } = await connect()
      socket.pause()
      const run = client.runRawCode('x'.repeat(40 * MiB))
      run.catch(() => {})
      await full()
      fakeClock()
      const ended = Promise.allSettled([run, client.precompile({ id: 'p', code: 'x'.repeat(size) })])
      await seconds(3)
      expect(client.usable).toBe(true)
      await seconds(3)
      expect(client.usable).toBe(false)
      const reasons = (await ended).map((result) => result.status === 'rejected' && result.reason as unknown)
      expect(reasons).toEqual([expect.any(ConnectionLostError), expect.any(ConnectionLostError)])
      expect((reasons[0] as Error).message).toContain('stopped taking bytes')
    })

    test('a prepare() goes on as long as some bytes are taken, and through a long sleep of this process', async () => {
      const { client, socket, seen } = await connect((frame, to) => {
        if (isLast(frame))
          answer(1, to)
        else if (frame.type === Precompile)
          to.send(RustToTsMessageTypes.PrecompileResult, Buffer.concat([frame.payload.subarray(0, 4), Buffer.of(0)]))
      })
      socket.pause()
      const run = client.runRawCode('x'.repeat(40 * MiB))
      fakeClock()
      const prepared = client.precompile({ id: 'p', code: 'x'.repeat(40 * MiB) })
      for (let round = 0; round < 4; round++) {
        await seconds(3)
        // The kernel says that there is room only once most of its buffer is read.
        const goal = socket.bytesRead + 250_000
        socket.resume()
        await until('some is read', () => socket.bytesRead >= goal)
        socket.pause()
      }
      // The clock is far on when the next timer runs, as after a sleep.
      await seconds(3)
      vi.advanceTimersByTime(60_000)
      await pass(0)
      expect(client.usable).toBe(true)
      socket.resume()
      await run
      await prepared
      expect(seen.at(-1)!.type).toBe(Precompile)
    })

    test('a run alone waits on, and so does a prepare() that is all out', async () => {
      const { client, socket } = await connect()
      fakeClock()
      const prepared = client.precompile({ id: 'p', code: '1' })
      prepared.catch(() => {})
      await seconds(20)
      expect(client.usable).toBe(true)
      socket.pause()
      const run = client.runRawCode('x'.repeat(40 * MiB))
      run.catch(() => {})
      await seconds(20)
      expect(client.usable).toBe(true)
    })
  })

  test('a large answer that settles after its run is never started', async () => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type !== Run)
        return
      if (frame.runId === 1)
        call(1, 1, 'late', to)
      answer(frame.runId, to)
    })
    const late = lateAnswer()
    await client.runRawCode('1', { dispatch: { late: late.handler } })
    await late.settleNow()
    await client.runRawCode('1')
    expect(story(seen, 1)).toEqual(['Run'])
  })

  test('an error answer that waits behind a large one does not stop routing for other runs', async () => {
    const { client, seen, socket } = await connect((frame, to) => {
      if (frame.type === Run && frame.runId === 2) {
        call(2, 1, 'large', to)
      } else if (frame.type === Piece && frame.left > 0) {
        if (seen.filter((f) => f.type === Piece).length > 1)
          return
        to.socket.pause()
        // Its arguments cannot be read, so the client answers on its own.
        const bad = bridgeCallPayload(2, 2, 'large')
        bad.fill(0xFF, bad.byteLength - 4)
        to.send(RustToTsMessageTypes.BridgeCall, bad)
        answer(1, to)
      } else if (frame.type === BridgeResponse) {
        answer(2, to)
      }
    })
    const other = client.runRawCode('1')
    const run = client.runRawCode('1', { dispatch: { large: () => new Uint8Array(16 * MiB) } })
    await other
    expect(client.quiescent).toBe(false)
    socket.resume()
    await run
    expect(story(seen, 2)).toEqual(['Run', 'pieces', 'BridgeResponse'])
  })

  test.each(['destroy', 'end'] as const)('a connection lost in the middle of an argument (%s): every waiting run fails and none started', async (how) => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type === Piece && seen.length === 1) {
        to.socket.pause()
        setTimeout(() => to.socket[how](), 20)
      }
    })
    const progress = [{ started: false }, { started: false }]
    const runs = await Promise.allSettled(progress.map((p) => client.runRawCode('x'.repeat(40 * MiB), { progress: p })))
    for (const run of runs)
      expect(run).toMatchObject({ status: 'rejected', reason: expect.any(PeerLostError) })
    expect(progress).toEqual([{ started: false }, { started: false }])
    expect(client.usable).toBe(false)
  })

  test('a request that failed after the write before it got out may have started', async () => {
    const { client } = await connect()
    const { end } = holdWrites(client)
    const progress = [{ started: false }, { started: false }]
    const runs = Promise.allSettled(progress.map((p) => client.runRawCode('1', { progress: p })))
    end()
    end(Object.assign(new Error('write EPIPE'), { code: 'EPIPE' }))
    expect((await runs).map((run) => run.status)).toEqual(['rejected', 'rejected'])
    expect(progress).toEqual([{ started: true }, { started: true }])
  })

  test('a connection whose socket still holds bytes is not quiescent', async () => {
    const { client, send } = await connect()
    const { end } = holdWrites(client)
    const run = client.runRawCode('1')
    send(RustToTsMessageTypes.Result, resultPayload(1, 'ok'))
    await vi.waitFor(() => expect(client.load).toBe(0))
    expect(client.quiescent).toBe(false)
    end()
    await run
    expect(client.quiescent).toBe(true)
  })

  test.each([false, true])('a connection lost in the middle of a result fails the run (code had started: %s)', async (started) => {
    const { client } = await connect((frame, to) => {
      if (started)
        to.send(RustToTsMessageTypes.Started, Buffer.from([0, 0, 0, frame.runId]))
      const data = Buffer.alloc(PIECE_DATA_BYTES)
      data[0] = RustToTsMessageTypes.Result
      data.writeUInt32BE(frame.runId, 1)
      to.socket.write(encodePieceHead(RustToTsMessageTypes.Piece, frame.runId, MiB, data.byteLength))
      to.socket.end(data)
    })
    const progress = { started: false }
    await expect(client.runRawCode('1', { progress })).rejects.toThrow(PeerLostError)
    expect(progress.started).toBe(started)
  })

  test.each<[string, number, Buffer]>([
    ['a small piece announcing 64 MiB', DEFAULT_MAX_FRAME_LENGTH, Buffer.of(RustToTsMessageTypes.Result)],
    ['an empty piece', 0, Buffer.alloc(0)],
  ])('%s from the runtime is a desync that fails every run', async (_name, left, data) => {
    const { client } = await connect((frame, to) => {
      if (frame.runId === 2) {
        to.socket.write(encodePieceHead(RustToTsMessageTypes.Piece, 1, left, data.byteLength))
        to.socket.write(data)
      }
    })
    const runs = await Promise.allSettled([client.runRawCode('1'), client.runRawCode('1')])
    for (const run of runs)
      expect(run).toMatchObject({ status: 'rejected', reason: expect.any(ProtocolDesyncError) })
    expect(client.usable).toBe(false)
  })

  test('dispose() with half-sent and waiting values settles everything', async () => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type === Run)
        call(frame.runId, 1, 'large', to)
      else if (frame.type === Piece)
        to.socket.pause()
    })
    const runs = [
      client.runRawCode('1', { dispatch: { large: () => new Uint8Array(30 * MiB) } }),
      client.runRawCode('x'.repeat(30 * MiB)),
      client.runRawCode('x'.repeat(30 * MiB)),
    ]
    const settled = Promise.allSettled(runs)
    const { outbound } = client as unknown as { outbound: { idle: boolean, nextTurn: unknown, waiting: Set<unknown>, anyNotBegun: () => boolean } }
    await until('two are under way and the third waits for room', () => seen.some((f) => f.type === Piece) && outbound.waiting.size === 3 && outbound.anyNotBegun())
    await client.dispose()
    expect((await settled).map((run) => run.status)).toEqual(['rejected', 'rejected', 'rejected'])
    expect(outbound.idle).toBe(true)
    expect(outbound.nextTurn).toBeUndefined()
  })
})

describe('RuntimeIpcClient disposePrefix and the calls before it', () => {
  const { DisposePrefix, Piece, Precompile, PrefixRun } = TsToRustMessageTypes
  const LARGE = 20 * 1024 * 1024

  interface Peer {
    client: RuntimeIpcClient
    socket: Socket
  }

  let peers: Peer[] = []
  /**
   * What the runtime read, over all connections: `<connection> <frame>`.
   */
  let seen: string[] = []

  afterEach(async () => {
    for (const { client, socket } of peers) {
      await client.dispose()
      socket.destroy()
    }
    peers = []
    seen = []
  })

  /**
   * Three connections to a runtime that answers a `DisposePrefix` and nothing else.
   */
  async function connectPeers(): Promise<[Peer, Peer, Peer]> {
    const sockets: Socket[] = []
    const socketPath = await listen(async (socket) => {
      const at = sockets.push(socket) - 1
      socket.on('error', () => {})
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      await eachFrame(socket, reader, ({ messageType, payload }) => {
        const bytes = Buffer.from(payload.buffer, payload.byteOffset, payload.byteLength)
        if (messageType === Piece) {
          const left = bytes.readUInt32BE(4)
          seen.push(`${at} ${left === 0 ? 'empty piece' : left === bytes.byteLength - 8 ? 'last piece' : 'piece'}`)
        } else if (messageType === PrefixRun) {
          seen.push(`${at} call`)
        } else if (messageType === Precompile) {
          seen.push(`${at} prepare`)
        } else if (messageType === DisposePrefix) {
          seen.push(`${at} dispose`)
          socket.write(encodeRustToTsFrame(RustToTsMessageTypes.DisposePrefixResult, bytes.subarray(0, 4)))
        }
      })
    })
    for (let at = 0; at < 3; at++) {
      const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
      peers.push({ client, socket: sockets[at]! })
    }
    return peers as [Peer, Peer, Peer]
  }

  /**
   * How often the client has written a `DisposePrefix`, read or not.
   * @param peer
   */
  function asked(peer: Peer): () => number {
    const write = vi.spyOn((peer.client as unknown as { socket: Socket }).socket, 'write')
    return () => write.mock.calls.filter(([bytes]) => Buffer.isBuffer(bytes) && bytes[4] === DisposePrefix && bytes.readUInt32BE(0) === bytes.byteLength - 4).length
  }

  function call(client: RuntimeIpcClient, size = 10, more: { prefixId?: string, signal?: AbortSignal, hardAbortSignal?: AbortSignal } = {}): Promise<unknown> {
    const run = client.prefixRun({
      prefixId: 'p',
      hash: new Uint8Array(16),
      call: { exportPath: 'default', argsBlob: new Uint8Array(size) },
      ...more,
    })
    run.catch(() => {})
    return run
  }

  /**
   * A call the runtime does not answer by itself.
   * @param args
   */
  function start(...args: Parameters<typeof call>): { is: 'pending' | 'answered' | 'lost' | 'failed' } {
    const run: ReturnType<typeof start> = { is: 'pending' }
    call(...args).then(() => {
      run.is = 'answered'
    }, (error: unknown) => {
      run.is = error instanceof ConnectionLostError ? 'lost' : 'failed'
    })
    return run
  }

  async function settle(): Promise<void> {
    await new Promise((resolve) => {
      setTimeout(resolve, 50)
    })
  }

  function disposals(): string[] {
    return seen.filter((what) => what.endsWith('dispose'))
  }

  function started({ socket }: Peer): void {
    socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Started, Buffer.of(0, 0, 0, 1)))
  }

  function answered({ socket }: Peer, runId = 1): void {
    socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Result, resultPayload(runId, 'ok')))
  }

  test.each<[string, (peer: Peer) => void, ReturnType<typeof start>['is'], boolean]>([
    ['its Started', started, 'pending', true],
    ['its Result', (peer) => answered(peer), 'answered', true],
    ['the loss of its connection', ({ socket }) => socket.destroy(), 'lost', false],
    ['the end of its client', ({ client }) => {
      client.dispose().catch(() => {})
    }, 'failed', false],
  ])('a call on another connection holds the disposal back until %s', async (_what, end, outcome, usable) => {
    const [own, other] = await connectPeers()
    const ownAsked = asked(own)
    const run = start(other.client)
    await vi.waitFor(() => expect(seen).toEqual(['1 call']))
    const disposed = own.client.disposePrefix('p', [own.client, other.client])
    // It counts on its connection, which is not reaped meanwhile.
    expect([own.client.load, own.client.quiescent]).toEqual([1, false])
    await settle()
    expect([ownAsked(), run.is]).toEqual([0, 'pending'])
    end(other)
    expect(await disposed).toBe(true)
    expect(disposals()).toEqual(['0 dispose'])
    expect([own.client.load, own.client.quiescent]).toEqual([0, true])
    // It went for that reason and no other.
    expect([run.is, other.client.usable]).toEqual([outcome, usable])
    if (outcome === 'pending') {
      answered(other)
      await vi.waitFor(() => expect(run.is).toBe('answered'))
    }
  })

  test.each(['signal', 'hardAbortSignal'])('an abort (%s) of a half-sent call on another connection lets the disposal go', async (kind) => {
    const [own, other] = await connectPeers()
    const abort = new AbortController()
    const ownAsked = asked(own)
    other.socket.pause()
    const run = call(other.client, LARGE, { [kind]: abort.signal })
    const disposed = own.client.disposePrefix('p', [own.client, other.client])
    await settle()
    expect(ownAsked()).toBe(0)
    abort.abort()
    await expect(run).rejects.toThrow(RunAbortedError)
    expect(await disposed).toBe(true)
    expect(ownAsked()).toBe(1)
    expect(other.client.usable).toBe(true)
  })

  test.each<[string, (peer: Peer) => void]>([
    ['its Started', started],
    ['its late Result', (peer) => answered(peer)],
    ['the loss of its connection', ({ socket }) => socket.destroy()],
  ])('a hard-aborted call nobody has answered holds the disposal back until %s', async (_what, end) => {
    const [own, other] = await connectPeers()
    const ownAsked = asked(own)
    const hard = new AbortController()
    const run = call(other.client, 10, { hardAbortSignal: hard.signal })
    await vi.waitFor(() => expect(seen).toEqual(['1 call']))
    fakeClock()
    hard.abort()
    // Bytes keep its connection open.
    await pass(60)
    const { socket } = other.client as unknown as { socket: Socket }
    const before = socket.bytesRead
    other.socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Log, Buffer.from([0, 0, 0, 0, 0])))
    await until('the bytes are read', () => socket.bytesRead > before)
    await pass(40)
    await expect(run).rejects.toThrow(RunAbortedError)
    const disposed = own.client.disposePrefix('p', [own.client, other.client])
    await pass(0)
    expect([ownAsked(), other.client.usable]).toEqual([0, true])
    end(other)
    expect(await disposed).toBe(true)
    expect(ownAsked()).toBe(1)
  })

  test.each([0, 1])('a call of connection 0 the runtime stops reading ends after 5 s, and the disposal on connection %i with it', async (on) => {
    const peers = await connectPeers()
    peers[0].socket.pause()
    const run = start(peers[0].client, LARGE)
    fakeClock()
    const disposal = peers[on]!.client.disposePrefix('p', peers.map(({ client }) => client))
    // The paused reader still fills its own buffer, on macOS over several seconds of this clock.
    for (let second = 0; second < 30 && peers[0].client.usable; second++)
      await pass(1000)
    expect(await disposal).toBe(on === 1)
    expect(run.is).toBe('lost')
    expect(peers[0].client.usable).toBe(false)
    expect(disposals()).toEqual(on === 1 ? ['1 dispose'] : [])
  })

  test('a disposal waits without a limit for a call that is all out and has not started', async () => {
    const [one, other] = await connectPeers()
    const run = start(one.client)
    fakeClock()
    const disposal = other.client.disposePrefix('p', [one.client, other.client])
    for (let second = 0; second < 20; second++)
      await pass(1000)
    expect([one.client.usable, run.is, disposals()]).toEqual([true, 'pending', []])
    started(one)
    expect(await disposal).toBe(true)
  })

  test('only calls of the prefix that have not started hold the disposal back', async () => {
    const [own, other] = await connectPeers()
    const runs = [start(other.client), start(other.client, 10, { prefixId: 'q' })]
    await vi.waitFor(() => expect(seen).toEqual(['1 call', '1 call']))
    started(other)
    const { runs: entries } = other.client as unknown as { runs: Map<number, { announced: boolean }> }
    await vi.waitFor(() => expect(entries.get(1)!.announced).toBe(true))
    expect(await own.client.disposePrefix('p', [own.client, other.client])).toBe(true)
    expect(runs.map((run) => run.is)).toEqual(['pending', 'pending'])
    expect(other.client.usable).toBe(true)
    answered(other, 1)
    answered(other, 2)
    await vi.waitFor(() => expect(runs.map((run) => run.is)).toEqual(['answered', 'answered']))
  })

  test('a call that only works in the background does not hold the disposal back', async () => {
    const [own, other] = await connectPeers()
    const run = call(other.client)
    await vi.waitFor(() => expect(seen).toEqual(['1 call']))
    other.socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Result, backgroundResultPayload(1)))
    await run
    expect(await own.client.disposePrefix('p', [own.client, other.client])).toBe(true)
    // The work in the background goes on.
    expect([other.client.usable, other.client.quiescent]).toEqual([true, false])
  })

  test('an answered call holds no disposal back, not even for a turn', async () => {
    const [own, other] = await connectPeers()
    const run = call(other.client)
    await vi.waitFor(() => expect(seen).toEqual(['1 call']))
    // Without its Started.
    other.socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Result, backgroundResultPayload(1)))
    await run
    const write = vi.spyOn((own.client as unknown as { socket: Socket }).socket, 'write')
    const disposed = own.client.disposePrefix('p', [own.client, other.client])
    expect(write).toHaveBeenCalledTimes(1)
    expect(await disposed).toBe(true)
  })

  test('on its own connection the disposal goes right behind a small call, without its Started', async () => {
    const [own] = await connectPeers()
    start(own.client)
    expect(await own.client.disposePrefix('p')).toBe(true)
    expect(seen).toEqual(['0 call', '0 dispose'])
  })

  test('on its own connection the disposal goes ahead of a prepare() made after it', async () => {
    const [own] = await connectPeers()
    start(own.client)
    const disposed = own.client.disposePrefix('p')
    // Never answered.
    own.client.precompile({ id: 'q', code: '1' }).catch(() => {})
    expect(await disposed).toBe(true)
    await vi.waitFor(() => expect(seen).toEqual(['0 call', '0 dispose', '0 prepare']))
  })

  test('a disposal that cannot be sent rejects', async () => {
    const [own] = await connectPeers();
    (own.client as unknown as { socket: Socket }).socket.destroy()
    await expect(own.client.disposePrefix('p')).rejects.toThrow(ConnectionLostError)
  })

  test('on its own connection the disposal goes behind the last piece, without its Started', async () => {
    const [own] = await connectPeers()
    start(own.client, LARGE)
    expect(await own.client.disposePrefix('p')).toBe(true)
    expect(seen.length).toBeGreaterThan(3)
    expect(seen.slice(-2)).toEqual(['0 last piece', '0 dispose'])
    expect(seen.slice(0, -2).every((what) => what === '0 piece')).toBe(true)
  })

  test.each(['lost', 'disposed'])('a disposal that waits resolves false when its connection is %s', async (how) => {
    const [own] = await connectPeers()
    const ownAsked = asked(own)
    own.socket.pause()
    const run = start(own.client, LARGE)
    const disposed = own.client.disposePrefix('p')
    await settle()
    expect([ownAsked(), run.is, own.client.usable]).toEqual([0, 'pending', true])
    if (how === 'lost')
      own.socket.destroy()
    else
      await own.client.dispose()
    expect(await disposed).toBe(false)
    expect(ownAsked()).toBe(0)
    expect(own.client.load).toBe(0)
  })

  test('a disposal on a connection that already ended resolves false without waiting for another one', async () => {
    const [own, other] = await connectPeers()
    const held = start(other.client)
    const lost = call(own.client, 10, { prefixId: 'q' })
    await vi.waitFor(() => expect(seen).toHaveLength(2))
    own.socket.destroy()
    // Fails only once the client has cleaned up after the loss.
    await expect(lost).rejects.toThrow()
    expect(await own.client.disposePrefix('p', [own.client, other.client])).toBe(false)
    // The call on the other connection could still have held it back.
    expect([held.is, other.client.usable]).toEqual(['pending', true])
    answered(other)
    await vi.waitFor(() => expect(held.is).toBe('answered'))
    expect(own.client.load).toBe(0)
    expect(disposals()).toEqual([])
  })

  test.each(['lost', 'disposed'])('a disposal that waits for another connection ends when its own is %s, and the next one waits again', async (how) => {
    const [own, other, third] = await connectPeers()
    const askedOf = [own, third].map(asked)
    const run = start(other.client)
    await vi.waitFor(() => expect(seen).toEqual(['1 call']))
    const first = own.client.disposePrefix('p', [own.client, other.client, third.client])
    await settle()
    if (how === 'lost')
      own.socket.destroy()
    else
      await own.client.dispose()
    // The call is still not answered.
    expect(await first).toBe(false)
    expect(own.client.load).toBe(0)
    expect(run.is).toBe('pending')

    const second = third.client.disposePrefix('p', [other.client, third.client])
    await settle()
    expect(askedOf.map((count) => count())).toEqual([0, 0])
    started(other)
    expect(await second).toBe(true)
    expect(disposals()).toEqual(['2 dispose'])
    expect([run.is, other.client.usable]).toEqual(['pending', true])
    answered(other)
    await vi.waitFor(() => expect(run.is).toBe('answered'))
  })
})
