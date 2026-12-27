import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createServer } from 'node:net'
import type { Server, Socket } from 'node:net'
import { afterEach, describe, expect, test, vi } from 'vitest'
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
import { DESCRIPTOR_TOKEN_LEN, StreamSourceRegistry, materializeHostTypes } from '../src/web-codec'
import { Buffer } from 'node:buffer'

let server: Server | undefined
let dir: string | undefined

async function cleanup(): Promise<void> {
  await new Promise<void>((resolve) => {
    if (!server) {
      resolve()
      return
    }
    server.close(() => resolve())
  })
  server = undefined

  if (dir) {
    await rm(dir, { force: true, recursive: true })
    dir = undefined
  }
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
    handler(socket)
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

  test.each(['completed', 'was aborted', 'lost its connection'])('a body a handler returns after its run %s is released', async (how) => {
    // The run's other bodies were released when it ended; nothing would ever
    // pump or cancel this one, and the host's stream would stay locked.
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
      if (how === 'was aborted')
        expect((await reader.readFrame()).messageType).toBe(TsToRustMessageTypes.Terminate)
      if (how === 'lost its connection')
        socket.end()
      else
        socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Result, resultPayload(runId, 'payload')))
    })

    let releaseHandler: () => void = () => {}
    const gate = new Promise<void>((r) => {
      releaseHandler = r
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
        cancelled.push(reason)
      },
    })
    const streams = new StreamSourceRegistry()
    const controller = new AbortController()
    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const [run] = await Promise.allSettled([client.runRawCode('export default await tool()', {
      dispatch: {
        tool: async () => {
          if (how === 'was aborted')
            controller.abort()
          await gate
          return new Response(body)
        },
      },
      signal: controller.signal,
      streams,
    })])
    expect(run.status).toBe(how === 'lost its connection' ? 'rejected' : 'fulfilled')
    expect(cancelled).toEqual([])

    releaseHandler()
    // No reason, like the bodies released when the run ended.
    await vi.waitFor(() => expect(cancelled).toEqual([undefined]))
    expect(streams.sources.size).toBe(0)
    expect(client.usable).toBe(how !== 'lost its connection')
    await client.dispose()
  })

  test.each([
    ['before the first byte', 0, false],
    ['after a few bytes', 1, false],
    ['before the first byte', 0, true],
    ['after a few bytes', 1, true],
  ])('a body that stalls %s (%i) is cancelled when its run is over (over before it came: %s)', async (_when, bytes, over) => {
    const cancelled: unknown[] = []
    let stalled!: () => void
    const stall = new Promise<void>((resolve) => {
      stalled = resolve
    })
    const body = new ReadableStream<Uint8Array>({
      pull(controller) {
        if (bytes > 0 && controller.desiredSize === 0) {
          controller.enqueue(new Uint8Array(bytes))
          bytes = 0
          return undefined
        }
        stalled()
        return new Promise(() => {})
      },
      cancel(reason) {
        cancelled.push(reason)
      },
    }, { highWaterMark: 0 })
    const streams = new StreamSourceRegistry()
    if (over)
      streams.releaseAll()
    const read = materializeHostTypes(new Response(body), '__iso4_ht_', streams)
    if (!over) {
      await stall
      expect(cancelled).toEqual([])
      streams.releaseAll()
    }
    await read
    expect(cancelled).toEqual([undefined])
    expect(streams.sources.size).toBe(0)
  })

  test('a body a handler returns while background work still runs is sent in full', async () => {
    let received = 0
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      const runId = payloadOf(await reader.readFrame()).readUInt32BE(0)
      socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Result, backgroundResultPayload(runId)))
      socket.write(encodeRustToTsFrame(RustToTsMessageTypes.BridgeCall, bridgeCallPayload(runId, 1, 'tool')))
      for (;;) {
        const { messageType, payload } = await reader.readFrame()
        if (messageType === TsToRustMessageTypes.StreamChunk)
          received += payload.byteLength - 12
        if (messageType === TsToRustMessageTypes.StreamEnd)
          break
      }
      socket.write(encodeRustToTsFrame(RustToTsMessageTypes.RunComplete, runCompletePayload(runId)))
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const { epilogue } = await client.runRawCode('export default 1', {
      dispatch: { tool: async () => new Response(new Uint8Array(3 * 65536)) },
      streams: new StreamSourceRegistry(),
    })
    expect(await epilogue).toBeDefined()
    expect(received).toBe(3 * 65536)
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

describe('RuntimeIpcClient messages in pieces', () => {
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
      for (;;) {
        const { messageType, payload: bytes } = await reader.readFrame()
        const payload = Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength)
        const frame = {
          type: messageType,
          runId: payload.byteLength >= 4 ? payload.readUInt32BE(0) : 0,
          left: messageType === Piece ? payload.readUInt32BE(4) : -1,
          payload,
        }
        made.seen.push(frame)
        on(frame, made)
      }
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
    client.runRawCode('x'.repeat(DEFAULT_MAX_FRAME_LENGTH - overhead)).catch(() => {})
    await firstPiece(seen, 2)
    expect(seen.find((f) => f.runId === 2)!.left).toBe(DEFAULT_MAX_FRAME_LENGTH)
  }, 60_000)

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
    let late!: () => void
    const gate = new Promise<void>((resolve) => {
      late = resolve
    })
    const soft = new AbortController()
    const hard = new AbortController()
    const run = client.runRawCode('1', {
      signal: soft.signal,
      hardAbortSignal: hard.signal,
      dispatch: {
        large: () => new Uint8Array(16 * MiB),
        behind: () => 1,
        late: () => gate,
        lateLarge: async () => {
          await gate
          return new Uint8Array(MiB)
        },
      },
    })
    await firstPiece(seen, 1)
    soft.abort()
    late()
    await settle()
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
    let late!: () => void
    const gate = new Promise<void>((resolve) => {
      late = resolve
    })
    const abort = new AbortController()
    const run = client.runRawCode('1', {
      signal: abort.signal,
      dispatch: {
        large: () => {
          // Read nothing more until the run is over.
          socket.pause()
          return new Uint8Array(16 * MiB)
        },
        late: async () => {
          await gate
          return new Uint8Array(MiB)
        },
      },
    })
    if (how === 'a Result') {
      await settle()
      answer(1, fake!)
      await run
    } else {
      const { epilogue } = await run
      await settle()
      if (how === 'an abort of the background work')
        abort.abort()
      await settle()
      fake!.send(RustToTsMessageTypes.RunComplete, runCompletePayload(1))
      expect(await epilogue).toBeDefined()
    }
    late()
    await settle()
    socket.resume()
    await client.runRawCode('1')
    await settle()
    expect(story(seen, 1)).toEqual(how === 'an abort of the background work'
      ? ['Run', 'pieces', 'soft terminate', 'empty piece']
      : ['Run', 'pieces', 'empty piece'])
    expect(client.quiescent).toBe(true)
  })

  test('a large answer that settles after its run is never started', async () => {
    const { client, seen } = await connect((frame, to) => {
      if (frame.type !== Run)
        return
      if (frame.runId === 1)
        call(1, 1, 'late', to)
      answer(frame.runId, to)
    })
    let late!: () => void
    const gate = new Promise<void>((resolve) => {
      late = resolve
    })
    await client.runRawCode('1', {
      dispatch: {
        late: async () => {
          await gate
          return new Uint8Array(MiB)
        },
      },
    })
    late()
    await settle()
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

  test.each([
    ['read', false],
    // A failed write can leave a Started unread.
    ['write', true],
  ])('a connection reset seen by a %s: the run may have started: %s', async (syscall, started) => {
    const { client, seen } = await connect()
    const progress = { started: false }
    const run = client.runRawCode('1', { progress })
    await vi.waitFor(() => expect(seen).toHaveLength(1))
    const { socket } = client as unknown as { socket: Socket }
    socket.destroy(Object.assign(new Error(`${syscall} ECONNRESET`), { code: 'ECONNRESET', syscall }))
    await expect(run).rejects.toThrow(PeerLostError)
    expect(progress.started).toBe(started)
  })

  /**
   * From now on each write of the client's socket ends only when the test says so.
   * @param client
   */
  function holdWrites(client: RuntimeIpcClient): { socket: Socket, end: (error?: Error) => void } {
    const { socket } = client as unknown as { socket: Socket }
    const held: ((error?: Error | null) => void)[] = []
    socket._write = (_chunk, _encoding, done) => {
      held.push(done)
    }
    // Buffered frames go out one by one.
    Object.defineProperty(socket, '_writev', { value: null })
    return { socket, end: (error) => held.shift()!(error) }
  }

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

  test('a request still buffered when the socket is destroyed has not started', async () => {
    const { client } = await connect()
    const { socket, end } = holdWrites(client)
    const progress = [{ started: false }, { started: false }]
    const runs = Promise.allSettled(progress.map((p) => client.runRawCode('1', { progress: p })))
    socket.destroy()
    // The write before it still gets out.
    end()
    expect((await runs).map((run) => run.status)).toEqual(['rejected', 'rejected'])
    expect(progress).toEqual([{ started: true }, { started: false }])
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
    await vi.waitFor(() => expect(seen.some((f) => f.type === Piece)).toBe(true))
    await client.dispose()
    expect((await settled).map((run) => run.status)).toEqual(['rejected', 'rejected', 'rejected'])
    const { outbound } = client as unknown as { outbound: { idle: boolean, nextTurn: unknown } }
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
      for (;;) {
        const { messageType, payload } = await reader.readFrame()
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
      }
    })
    for (let at = 0; at < 3; at++) {
      const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
      peers.push({ client, socket: sockets[at]! })
    }
    return peers as [Peer, Peer, Peer]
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

  test.each<[string, (peer: Peer) => void]>([
    ['its Started', started],
    ['its Result', ({ socket }) => socket.write(encodeRustToTsFrame(RustToTsMessageTypes.Result, resultPayload(1, 'ok')))],
    ['the loss of its connection', ({ socket }) => socket.destroy()],
    ['the end of its client', ({ client }) => {
      client.dispose().catch(() => {})
    }],
  ])('a call on another connection holds the disposal back until %s', async (_what, end) => {
    const [own, other] = await connectPeers()
    call(other.client)
    await vi.waitFor(() => expect(seen).toEqual(['1 call']))
    const disposed = own.client.disposePrefix('p', [own.client, other.client])
    // It counts on its connection, which is not reaped meanwhile.
    expect([own.client.load, own.client.quiescent]).toEqual([1, false])
    await settle()
    expect(disposals()).toEqual([])
    end(other)
    expect(await disposed).toBe(true)
    expect(disposals()).toEqual(['0 dispose'])
    expect([own.client.load, own.client.quiescent]).toEqual([0, true])
  })

  test.each(['signal', 'hardAbortSignal'])('an abort (%s) of a half-sent call on another connection lets the disposal go', async (kind) => {
    const [own, other] = await connectPeers()
    const abort = new AbortController()
    other.socket.pause()
    const run = call(other.client, LARGE, { [kind]: abort.signal })
    const disposed = own.client.disposePrefix('p', [own.client, other.client])
    await settle()
    expect(disposals()).toEqual([])
    abort.abort()
    await expect(run).rejects.toThrow(RunAbortedError)
    expect(await disposed).toBe(true)
  })

  test('only calls of the prefix that have not started hold the disposal back', async () => {
    const [own, other] = await connectPeers()
    call(other.client)
    call(other.client, 10, { prefixId: 'q' })
    await vi.waitFor(() => expect(seen).toEqual(['1 call', '1 call']))
    started(other)
    await settle()
    expect(await own.client.disposePrefix('p', [own.client, other.client])).toBe(true)
  })

  test('on its own connection the disposal goes right behind a small call, without its Started', async () => {
    const [own] = await connectPeers()
    call(own.client)
    expect(await own.client.disposePrefix('p')).toBe(true)
    expect(seen).toEqual(['0 call', '0 dispose'])
  })

  test('on its own connection the disposal goes ahead of a prepare() made after it', async () => {
    const [own] = await connectPeers()
    call(own.client)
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
    call(own.client, LARGE)
    expect(await own.client.disposePrefix('p')).toBe(true)
    expect(seen.slice(-2)).toEqual(['0 last piece', '0 dispose'])
    expect(seen.slice(0, -2).every((what) => what === '0 piece')).toBe(true)
  })

  test.each(['lost', 'disposed'])('a disposal that waits resolves false when its connection is %s', async (how) => {
    const [own] = await connectPeers()
    own.socket.pause()
    call(own.client, LARGE)
    const disposed = own.client.disposePrefix('p')
    await settle()
    if (how === 'lost')
      own.socket.destroy()
    else
      await own.client.dispose()
    expect(await disposed).toBe(false)
    expect(disposals()).toEqual([])
    expect(own.client.load).toBe(0)
  })

  test('a disposal on a connection that already ended resolves false without waiting for another one', async () => {
    const [own, other] = await connectPeers()
    call(other.client)
    const lost = call(own.client, 10, { prefixId: 'q' })
    await vi.waitFor(() => expect(seen).toHaveLength(2))
    own.socket.destroy()
    // Fails only once the client has cleaned up after the loss.
    await expect(lost).rejects.toThrow()
    // The call on the other connection is never answered.
    expect(await own.client.disposePrefix('p', [own.client, other.client])).toBe(false)
    expect(own.client.load).toBe(0)
    expect(disposals()).toEqual([])
  })

  test.each(['lost', 'disposed'])('a disposal that waits for another connection ends when its own is %s, and the next one waits again', async (how) => {
    const [own, other, third] = await connectPeers()
    call(other.client)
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

    const second = third.client.disposePrefix('p', [other.client, third.client])
    await settle()
    expect(disposals()).toEqual([])
    started(other)
    expect(await second).toBe(true)
    expect(disposals()).toEqual(['2 dispose'])
  })
})
