import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createServer } from 'node:net'
import type { Server, Socket } from 'node:net'
import { afterEach, describe, expect, test, vi } from 'vitest'
import { HandshakeError, RuntimeIpcClient } from '../src/client'
import {
  FrameReader,
  HelloStatus,
  VERSION,
  RustToTsMessageTypes,
  TsToRustMessageTypes,
  decodeAuthenticatePayload,
  decodePrecompileResultPayload,
  encodeHelloPayload,
  decodeStreamEndPayload,
  encodeRustToTsFrame,
  encodeStreamChunkPayload,
  encodeStreamEndPayload,
} from '../src/ipc'
import { serializationProbe, serializeValue } from '../src/v8-codec'
import { DESCRIPTOR_TOKEN_LEN, StreamSourceRegistry, materializeHostTypes } from '../src/web-codec'
import { Buffer } from 'node:buffer'

let server: Server | undefined
let dir: string | undefined
const handled: Promise<void>[] = []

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

  test.each(['completed', 'completed after an abort', 'lost its connection'])('a body a handler returns after its run %s is released', async (how) => {
    // The handler is held until the run is over.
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
      if (how === 'completed after an abort')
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
    // Never closed, and longer than what goes inline.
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
          if (how === 'completed after an abort')
            controller.abort()
          await gate
          return new Response(body)
        },
      },
      signal: controller.signal,
      streams,
    })])
    expect(run.status).toBe(how === 'lost its connection' ? 'rejected' : 'fulfilled')
    if (run.status === 'fulfilled')
      expect(run.value.epilogue).toBeUndefined()
    else
      expect(run.reason).toMatchObject({ message: 'socket ended' })
    expect(cancelled).toEqual([])

    releaseHandler()
    // No reason, like the bodies released when the run ended.
    await vi.waitFor(() => expect(cancelled).toEqual([undefined]))
    expect(streams.sources.size).toBe(0)
    expect(client.usable).toBe(how !== 'lost its connection')
    await client.dispose()
  })

  test.each([
    ['stalls before its first byte is cancelled when its run ends', 0, false],
    ['stalls after a few bytes is cancelled when its run ends', 1, false],
    ['comes after its run ended is cancelled unread', 0, true],
  ])('a body that %s', async (_what, bytes, over) => {
    let pulls = 0
    const cancelled: unknown[] = []
    let stalled!: () => void
    const stall = new Promise<void>((resolve) => {
      stalled = resolve
    })
    const body = new ReadableStream<Uint8Array>({
      pull(controller) {
        if (++pulls <= bytes) {
          controller.enqueue(new Uint8Array(1))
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
    const response = new Response(body)
    const read = materializeHostTypes(response, '__iso4_ht_', streams)
    if (!over) {
      await stall
      expect(cancelled).toEqual([])
      streams.releaseAll()
    }
    await read
    expect(cancelled).toEqual([undefined])
    expect(pulls).toBe(over ? 0 : bytes + 1)
    expect(response.body!.locked).toBe(false)
    expect(streams.sources.size).toBe(0)
  })

  test('a body whose first bytes come as its run ends is cancelled and not left locked', async () => {
    const cancel = vi.fn()
    const body = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(new Uint8Array(128 * 1024))
      },
      cancel,
    })
    const streams = new StreamSourceRegistry()
    const read = materializeHostTypes(new Response(body), '__iso4_ht_', streams)
    // The read has the bytes already; what follows it has not run yet.
    streams.releaseAll()
    await read
    expect(cancel).toHaveBeenCalledTimes(1)
    expect(body.locked).toBe(false)
  })

  test('a body a handler returns while background work still runs is sent in full', async () => {
    let received = 0
    let error: string | undefined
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
        if (messageType === TsToRustMessageTypes.StreamEnd) {
          error = decodeStreamEndPayload(payload).error
          break
        }
      }
      socket.write(encodeRustToTsFrame(RustToTsMessageTypes.RunComplete, runCompletePayload(runId)))
    })

    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const { epilogue } = await client.runRawCode('export default 1', {
      dispatch: { tool: async () => new Response(new Uint8Array(3 * 65536)) },
      streams: new StreamSourceRegistry(),
    })
    expect(await epilogue).toBeDefined()
    expect({ received, error }).toEqual({ received: 3 * 65536, error: undefined })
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

/**
 * From now on each write of the client's socket ends only when the test says so.
 * @param client
 */
function holdWrites(client: RuntimeIpcClient): (error?: Error) => void {
  const { socket } = client as unknown as { socket: Socket }
  const held: ((error?: Error | null) => void)[] = []
  socket._write = (_chunk, _encoding, done) => {
    held.push(done)
  }
  // Several buffered frames go out as one batch.
  socket._writev = (_chunks, done) => {
    held.push(done)
  }
  return (error) => held.shift()!(error)
}

describe('RuntimeIpcClient runs on a connection that ends', () => {
  /**
   * Connects to a runtime that reads and never answers.
   */
  async function connectSilent(): Promise<RuntimeIpcClient> {
    const socketPath = await listen(async (socket) => {
      socket.on('error', () => {})
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
    })
    return RuntimeIpcClient.connect({ socketPath, descriptorToken })
  }

  function socketError(code: string, syscall: string): Error {
    return Object.assign(new Error(`${syscall} ${code}`), { code, syscall })
  }

  test('a request that failed ends its own run first', async () => {
    const client = await connectSilent()
    const { socket } = client as unknown as { socket: Socket }
    socket._write = (_chunk, _encoding, done) => done()
    const first = client.runRawCode('1').catch((e: unknown) => e)
    // The write is over, and what waits for it hears of that a moment later.
    expect(socket.writableLength).toBe(0)
    const end = holdWrites(client)
    const second = client.runRawCode('1')
    // Only the first is left, before the lost connection clears everything.
    const load = second.catch(() => client.load)
    await new Promise((resolve) => {
      setImmediate(resolve)
    })
    end(socketError('EIO', 'write'))
    expect(await load).toBe(1)
    await expect(second).rejects.toThrow('write EIO')
    expect(await first).toMatchObject({ code: 'EIO' })
  })

  test('background work ends when the write of its answered request fails', async () => {
    const client = await connectSilent()
    const end = holdWrites(client)
    const cancel = vi.fn()
    const streams = new StreamSourceRegistry()
    streams.register(new ReadableStream<Uint8Array>({ cancel }).getReader(), [])
    const run = client.runRawCode('1', { streams })
    const { reader } = client as unknown as { reader: FrameReader }
    reader.push(encodeRustToTsFrame(RustToTsMessageTypes.Result, backgroundResultPayload(1)))
    await new Promise((resolve) => {
      setImmediate(resolve)
    })
    end(socketError('EPIPE', 'write'))
    const { epilogue, outStreams } = await run
    await expect(epilogue).resolves.toBeUndefined()
    // The caller gets the body only now.
    await expect(outStreams.attach(1).getReader().read()).rejects.toThrow('write EPIPE')
    expect(cancel).toHaveBeenCalledTimes(1)
    expect(streams.sources.size).toBe(0)
  })
  test.each([
    ['its connection ended', 'socket ended'],
    ['its run was reported complete too early', 'the run completed before its body stream terminated'],
  ])('a result body the caller gets after %s: what had arrived comes first', async (how, message) => {
    const socketPath = await listen(async (socket) => {
      const reader = new FrameReader()
      socket.on('data', (chunk) => reader.push(chunk))
      await reader.readFrame() // Authenticate
      writeHello(socket)
      await reader.readFrame() // Run
      const chunk = (streamId: number, byte: number): Buffer =>
        encodeRustToTsFrame(RustToTsMessageTypes.StreamChunk, encodeStreamChunkPayload(1, streamId, new Uint8Array([byte])))
      socket.write(Buffer.concat([
        encodeRustToTsFrame(RustToTsMessageTypes.Result, backgroundResultPayload(1)),
        chunk(1, 1),
        chunk(1, 2),
        chunk(2, 3),
        encodeRustToTsFrame(RustToTsMessageTypes.StreamEnd, encodeStreamEndPayload(1, 2)),
        ...(how === 'its connection ended' ? [] : [encodeRustToTsFrame(RustToTsMessageTypes.RunComplete, runCompletePayload(1))]),
      ]))
      if (how === 'its connection ended')
        socket.end()
    })
    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken })
    const { epilogue, outStreams } = await client.runRawCode('1')
    await epilogue
    const cut = outStreams.attach(1).getReader()
    expect(await cut.read()).toEqual({ done: false, value: new Uint8Array([1]) })
    expect(await cut.read()).toEqual({ done: false, value: new Uint8Array([2]) })
    await expect(cut.read()).rejects.toThrow(message)
    expect(await new Response(outStreams.attach(2)).bytes()).toEqual(new Uint8Array([3]))
    await expect(outStreams.attach(3).getReader().read()).rejects.toThrow(message)
    await client.dispose()
  })

  test('a result body the caller gets after its run was reported complete too early fails', async () => {
    const client = await connectSilent()
    const run = client.runRawCode('1')
    const { reader } = client as unknown as { reader: FrameReader }
    reader.push(encodeRustToTsFrame(RustToTsMessageTypes.Result, backgroundResultPayload(1)))
    reader.push(encodeRustToTsFrame(RustToTsMessageTypes.RunComplete, runCompletePayload(1)))
    const { epilogue, outStreams } = await run
    expect(await epilogue).toBeDefined()
    await expect(outStreams.attach(1).getReader().read()).rejects.toThrow('the run completed before its body stream terminated')
    expect(client.usable).toBe(true)
    await client.dispose()
  })
})
