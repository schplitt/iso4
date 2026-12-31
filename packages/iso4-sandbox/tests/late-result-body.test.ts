/**
 * A streamed body in a result whose connection or run ends before the caller
 * has the result: what had arrived, then an error, and never a wait without end.
 */
import { Buffer } from 'node:buffer'
import { once } from 'node:events'
import { mkdtemp, rmdir } from 'node:fs/promises'
import { createServer } from 'node:net'
import type { Socket } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import v8 from 'node:v8'
import { expect, onTestFinished, test, vi } from 'vitest'
import { RuntimeIpcClient } from '../src/client'
import {
  FrameReader,
  HelloStatus,
  RustToTsMessageTypes,
  TsToRustMessageTypes,
  VERSION,
  encodeHelloPayload,
  encodeRustToTsFrame,
  encodeStreamChunkPayload,
  encodeStreamEndPayload,
} from '../src/ipc'
import { serializationProbe } from '../src/v8-codec'
import { DESCRIPTOR_TOKEN_LEN, TAG_RESPONSE } from '../src/web-codec'
import { startSandbox } from './start-sandbox'

/**
 * Two Responses with streams 1 and 2, as the default export or call value.
 * @param runId
 * @param kind
 */
function streamedResult(runId: Buffer, kind: 'run' | 'call' = 'run'): Buffer {
  class ResponseSerializer extends v8.Serializer {
    // Called for the byte arrays in the value, each of which stands for a Response.
    _writeHostObject(id: Uint8Array): void {
      const extras = v8.serialize({ bodyStream: id[0] })
      this.writeUint32(TAG_RESPONSE)
      this.writeUint32(200)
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
  const bodies = [new Uint8Array([1]), new Uint8Array([2])]
  serializer.writeValue(kind === 'call' ? bodies : { default: bodies })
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

async function fixture(
  answer: (socket: Socket, failures: unknown[]) => Promise<void>,
  connected: (client: RuntimeIpcClient) => void,
) {
  const dir = await mkdtemp(join(tmpdir(), 'iso4-late-result-test-'))
  const sockets: Socket[] = []
  const failures: unknown[] = []

  // Once paused, a socket reads at most one chunk more, whatever it holds.
  const server = createServer({ highWaterMark: 1 }, (socket) => {
    sockets.push(socket)
    socket.on('error', () => {})
    answer(socket, failures).catch((error: unknown) => {
      failures.push(error)
      socket.destroy()
    })
  })
  let sandbox: Awaited<ReturnType<typeof startSandbox>> | undefined
  onTestFinished(async () => {
    try {
      await sandbox?.dispose()
    } finally {
      server.close()
      for (const socket of sockets)
        socket.destroy()
      // A failed bind can leave another listener's socket in the directory.
      await rmdir(dir).catch((error: unknown) => {
        if (!(error instanceof Error && 'code' in error && error.code === 'ENOTEMPTY'))
          throw error
      })
    }
  })
  const socketPath = join(dir, 's')
  await once(server.listen(socketPath), 'listening')
  sandbox = await startSandbox({})
  const { connections } = (sandbox as unknown as { pool: { connections: { connect: () => Promise<RuntimeIpcClient> } } }).pool
  connections.connect = async () => {
    const client = await RuntimeIpcClient.connect({ socketPath, descriptorToken: new Uint8Array(DESCRIPTOR_TOKEN_LEN) })
    connected(client)
    return client
  }

  return { sandbox, failures }
}

test.each([
  ['the connection ends', 'socket ended'],
  ['a frame cannot be read', 'frame length cannot be zero'],
  ['the run is reported complete', 'the run completed before its body stream terminated'],
])('%s before the caller has its result: the result stays completed, its body fails', async (how, message) => {
  let client: RuntimeIpcClient | undefined
  async function answer(socket: Socket, failures: unknown[]): Promise<void> {
    const reader = new FrameReader()
    let start = Buffer.alloc(0)
    const runId = await new Promise<Buffer>((resolve) => {
      let greeted = false
      const take = (chunk: Buffer): void => {
        start = Buffer.concat([start, chunk])
        if (!greeted) {
          if (start.byteLength < 4)
            return
          const authEnd = 4 + start.readUInt32BE(0)
          if (start.byteLength < authEnd)
            return
          reader.push(start.subarray(0, authEnd))
          start = start.subarray(authEnd)
          greeted = true
        }
        if (start.byteLength < 9)
          return
        // The rest of the request stays unread, so the caller still waits when the end comes.
        socket.off('data', take).pause()
        resolve(start.subarray(5, 9))
      }
      socket.on('data', take)
      reader.readFrame().then(() => socket.write(encodeRustToTsFrame(
        RustToTsMessageTypes.Hello,
        encodeHelloPayload({ status: HelloStatus.Ok, version: VERSION, childId: 1n, kind: 0, probe: serializationProbe(), message: '' }),
      ))).catch((error: unknown) => failures.push(error))
    })
    const { runs } = client as unknown as { runs: Map<number, unknown> }
    expect(runs.size).toBe(1)
    socket.write(Buffer.concat([
      streamedResult(runId),
      encodeRustToTsFrame(RustToTsMessageTypes.StreamChunk, encodeStreamChunkPayload(runId.readUInt32BE(0), 1, Buffer.from('some'))),
    ]))
    if (how === 'the connection ends')
      socket.end()
    else if (how === 'a frame cannot be read')
      socket.write(Buffer.alloc(4))
    else
      socket.write(encodeRustToTsFrame(RustToTsMessageTypes.RunComplete, Buffer.concat([runId, Buffer.alloc(38)])))
    await vi.waitFor(() => expect(runs.size).toBe(0), { timeout: 30_000, interval: 1 })
    socket.resume()
  }

  const { sandbox, failures } = await fixture(answer, (connection) => {
    client = connection
  })
  const result = await sandbox.run({ code: `export default 1 //${'x'.repeat(4 * 1024 * 1024)}` })
  expect(failures).toEqual([])
  expect(result).toMatchObject({ ok: true, status: 'completed' })
  const [cut, empty] = (result as unknown as { exports: { default: [Response, Response] } }).exports.default
  const reader = cut.body!.getReader()
  expect(Buffer.from((await reader.read()).value!).toString()).toBe('some')
  await expect(reader.read()).rejects.toThrow(message)
  await expect(empty.text()).rejects.toThrow(message)
  expect(result).toMatchObject({ ok: true, status: 'completed' })
}, 60_000)

test('prefix.call attaches after disconnect: buffered bytes precede the error or clean EOF', async () => {
  const { sandbox, failures } = await fixture(async (socket) => {
    const reader = new FrameReader()
    socket.on('data', (chunk: Buffer) => reader.push(chunk))
    await reader.readFrame()
    socket.write(encodeRustToTsFrame(
      RustToTsMessageTypes.Hello,
      encodeHelloPayload({ status: HelloStatus.Ok, version: VERSION, childId: 1n, kind: 0, probe: serializationProbe(), message: '' }),
    ))
    const prepare = await reader.readFrame()
    expect(prepare.messageType).toBe(TsToRustMessageTypes.Precompile)
    socket.write(encodeRustToTsFrame(RustToTsMessageTypes.PrecompileResult, Buffer.concat([
      prepare.payload.subarray(0, 4),
      Buffer.from([1, 0]),
    ])))
    const call = await reader.readFrame()
    expect(call.messageType).toBe(TsToRustMessageTypes.PrefixRun)
    const runId = Buffer.from(call.payload.subarray(0, 4))
    const id = runId.readUInt32BE()
    socket.end(Buffer.concat([
      streamedResult(runId, 'call'),
      encodeRustToTsFrame(RustToTsMessageTypes.StreamChunk, encodeStreamChunkPayload(id, 1, Buffer.from('some'))),
      encodeRustToTsFrame(RustToTsMessageTypes.StreamChunk, encodeStreamChunkPayload(id, 2, Buffer.from('all'))),
      encodeRustToTsFrame(RustToTsMessageTypes.StreamEnd, encodeStreamEndPayload(id, 2)),
    ]))
  }, (client) => {
    const prefixRun = client.prefixRun.bind(client)
    client.prefixRun = async (options) => {
      const raw = await prefixRun(options)
      // Disconnect settles the epilogue after failAll. Only then may call decode and attach.
      expect(raw.epilogue).toBeDefined()
      await expect(raw.epilogue).resolves.toBeUndefined()
      return raw
    }
  })
  const prefix = await sandbox.prepare({ id: 'late', code: 'export function stream() {}' })
  const result = await prefix.call({ export: 'stream' })
  expect(failures).toEqual([])
  expect(result).toMatchObject({ ok: true, status: 'completed' })
  if (!result.ok)
    return
  const [cut, complete] = result.value as [Response, Response]
  const partial = cut.body!.getReader()
  expect(Buffer.from((await partial.read()).value!).toString()).toBe('some')
  await expect(partial.read()).rejects.toThrow('socket ended')
  const full = complete.body!.getReader()
  expect(Buffer.from((await full.read()).value!).toString()).toBe('all')
  await expect(full.read()).resolves.toEqual({ done: true, value: undefined })
  expect(result).toMatchObject({ ok: true, status: 'completed' })
}, 60_000)
