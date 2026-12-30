/**
 * A streamed body in a result whose connection or run ends before the caller
 * has the result: what had arrived, then an error, and never a wait without end.
 */
import { Buffer } from 'node:buffer'
import { mkdtemp, rm } from 'node:fs/promises'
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
  VERSION,
  encodeHelloPayload,
  encodeRustToTsFrame,
  encodeStreamChunkPayload,
} from '../src/ipc'
import { serializationProbe } from '../src/v8-codec'
import { DESCRIPTOR_TOKEN_LEN, TAG_RESPONSE } from '../src/web-codec'
import { startSandbox } from './start-sandbox'

/**
 * A `Result` whose exports are `{ default: [Response, Response] }`, their
 * bodies the streams 1 and 2.
 * @param runId
 */
function streamedResult(runId: Buffer): Buffer {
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
  serializer.writeValue({ default: [new Uint8Array([1]), new Uint8Array([2])] })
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

test.each([
  ['the connection ends', 'socket ended'],
  ['a frame cannot be read', 'frame length cannot be zero'],
  ['the run is reported complete', 'the run completed before its body stream terminated'],
])('%s before the caller has its result: the result stays completed, its body fails', async (how, message) => {
  const dir = await mkdtemp(join(tmpdir(), 'iso4-late-result-test-'))
  const sockets: Socket[] = []
  const failures: unknown[] = []
  let client: RuntimeIpcClient | undefined

  async function answer(socket: Socket): Promise<void> {
    const reader = new FrameReader()
    let start = Buffer.alloc(0)
    const runId = await new Promise<Buffer>((resolve) => {
      let greeted = false
      const take = (chunk: Buffer): void => {
        if (!greeted) {
          greeted = true
          reader.push(chunk)
          return
        }
        start = Buffer.concat([start, chunk])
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

  // Once paused, a socket reads at most one chunk more, whatever it holds.
  const server = createServer({ highWaterMark: 1 }, (socket) => {
    sockets.push(socket)
    socket.on('error', () => {})
    answer(socket).catch((error: unknown) => {
      failures.push(error)
      socket.destroy()
    })
  })
  const socketPath = join(dir, 's')
  await new Promise<void>((resolve) => {
    server.listen(socketPath, resolve)
  })
  const sandbox = await startSandbox({})
  onTestFinished(async () => {
    await sandbox.dispose()
    server.close()
    for (const socket of sockets)
      socket.destroy()
    await rm(dir, { recursive: true, force: true })
  })
  const { connections } = (sandbox as unknown as { pool: { connections: { connect: () => Promise<RuntimeIpcClient> } } }).pool
  connections.connect = async () => {
    client = await RuntimeIpcClient.connect({ socketPath, descriptorToken: new Uint8Array(DESCRIPTOR_TOKEN_LEN) })
    return client
  }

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
