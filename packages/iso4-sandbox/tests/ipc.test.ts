import { describe, expect, test } from 'vitest'
import {
  DEFAULT_MAX_FRAME_LENGTH,
  FrameReader,
  PIECED_RUST_TO_TS,
  PIECED_TS_TO_RUST,
  PIECE_DATA_BYTES,
  PIECE_MAX_FRAME,
  VERSION,
  RustToTsMessageTypes,
  TsToRustMessageTypes,
  decodeAuthenticatePayload,
  decodeFrame,
  decodeRustToTsFrame,
  decodeTsToRustFrame,
  encodeAuthenticatePayload,
  encodeFrame,
  encodePieceHead,
  peekRunCompletionSlotAllowance,
  encodeRustToTsFrame,
  encodeTsToRustFrame,
  parseRustToTsMessageType,
  parseTsToRustMessageType,
  encodeRunPayload,
  encodePrecompilePayload,
  encodePrefixRunPayload,
  encodeDisposePrefixPayload,
  bridgeErrorPayloadFromUnknown,
  decodeHelloPayload,
  encodeBridgeResponsePayload,
  encodeHelloPayload,
  decodeHelloFront,
  HelloStatus,
  PeerRole,
} from '../src/ipc'
import { deserializeValue, serializationProbe, serializeValue } from '../src/v8-codec'

import { Buffer } from 'node:buffer'
import { readFileSync } from 'node:fs'
import process from 'node:process'

// ── Payload encoders ───────────────────────────────────────────────────────

test('both languages split the same messages', () => {
  const rust = readFileSync(new URL('../../../crates/wire/src/pieces.rs', import.meta.url), 'utf8')
  const list = (name: string, types: Record<string, number>): (number | undefined)[] => {
    const [, body] = new RegExp(`${name}: &\\[u8\\] = &\\[([^\\]]+)\\]`).exec(rust)!
    return Array.from(body!.matchAll(/::(\w+) as u8/g), ([, type]) => types[type!])
  }
  expect(list('TS_TO_RUST_SPLIT', TsToRustMessageTypes)).toEqual([...PIECED_TS_TO_RUST])
  expect(list('RUST_TO_TS_SPLIT', RustToTsMessageTypes)).toEqual([...PIECED_RUST_TO_TS])
})

describe('ipc frame codec', () => {
  test('frame roundtrip preserves type and payload', () => {
    const bytes = encodeFrame(0x02, Buffer.from('hello'))
    const frame = decodeFrame(bytes)

    expect(frame.messageType).toBe(0x02)
    expect(Buffer.from(frame.payload).toString('utf8')).toBe('hello')
  })

  test('empty payload frame has length 1', () => {
    const bytes = encodeFrame(0x04, new Uint8Array())

    expect(bytes.readUInt32BE(0)).toBe(1)
    expect(bytes[4]).toBe(0x04)
    expect(decodeFrame(bytes).payload.byteLength).toBe(0)
  })

  test('decode rejects zero-length frame', () => {
    expect(() => decodeFrame(Buffer.from([0, 0, 0, 0]))).toThrow(
      /frame length cannot be zero/,
    )
  })

  test('decode rejects truncated body', () => {
    expect(() => decodeFrame(Buffer.from([0, 0, 0, 3, 0x01, 0x02]))).toThrow(
      /frame body is truncated/,
    )
  })

  test('decode rejects frame larger than limit', () => {
    expect(() => decodeFrame(Buffer.from([0, 0, 0, 2, 0x01, 0x02]), 1)).toThrow(
      /frame length 2 exceeds max frame length 1/,
    )
  })

  test('encode rejects frame larger than limit', () => {
    expect(() => encodeFrame(0x01, Buffer.from([0x02]), 1)).toThrow(
      /frame length 2 exceeds max frame length 1/,
    )
  })
})

describe('typed frame codec', () => {
  test('TS->Rust typed frame roundtrip', () => {
    const bytes = encodeTsToRustFrame(TsToRustMessageTypes.Run, Buffer.from('x'))
    const frame = decodeTsToRustFrame(bytes)

    expect(frame.messageType).toBe(TsToRustMessageTypes.Run)
    expect(Buffer.from(frame.payload).toString('utf8')).toBe('x')
  })

  test('Rust->TS typed frame roundtrip', () => {
    const bytes = encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.from('x'))
    const frame = decodeRustToTsFrame(bytes)

    expect(frame.messageType).toBe(RustToTsMessageTypes.Result)
    expect(Buffer.from(frame.payload).toString('utf8')).toBe('x')
  })

  test('TS->Rust rejects unknown message type', () => {
    expect(() => decodeTsToRustFrame(encodeFrame(0xff, new Uint8Array()))).toThrow(
      /unknown TS->Rust message type: 0xff/,
    )
  })

  test('Rust->TS rejects unknown message type', () => {
    expect(() => decodeRustToTsFrame(encodeFrame(0xff, new Uint8Array()))).toThrow(
      /unknown Rust->TS message type: 0xff/,
    )
  })

  test('message type parsers accept known values', () => {
    expect(parseTsToRustMessageType(0x01)).toBe(TsToRustMessageTypes.Authenticate)
    expect(parseTsToRustMessageType(0x03)).toBe(TsToRustMessageTypes.Precompile)
    expect(parseTsToRustMessageType(0x06)).toBe(TsToRustMessageTypes.BridgeResponse)
    expect(parseTsToRustMessageType(0x07)).toBe(TsToRustMessageTypes.Terminate)
    expect(parseTsToRustMessageType(0x0D)).toBe(TsToRustMessageTypes.Close)
    expect(parseTsToRustMessageType(0x0E)).toBe(TsToRustMessageTypes.ListPrefixes)
    expect(parseRustToTsMessageType(0x02)).toBe(RustToTsMessageTypes.Result)
    expect(parseRustToTsMessageType(0x03)).toBe(RustToTsMessageTypes.PrecompileResult)
    expect(parseRustToTsMessageType(0x0C)).toBe(RustToTsMessageTypes.DisposePrefixResult)
    expect(parseRustToTsMessageType(0x0D)).toBe(RustToTsMessageTypes.ListPrefixesResult)
    expect(parseRustToTsMessageType(0x10)).toBe(RustToTsMessageTypes.Started)
    expect(parseTsToRustMessageType(0x12)).toBe(TsToRustMessageTypes.Piece)
    expect(parseRustToTsMessageType(0x11)).toBe(RustToTsMessageTypes.Piece)
  })
})

describe('buffered frame reader', () => {
  test('waits for a split frame before resolving', async () => {
    const reader = new FrameReader()
    const bytes = encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.from('done'))

    let settled = false
    const pending = reader.readRustToTsFrame().then((frame) => {
      settled = true
      return frame
    })

    reader.push(bytes.subarray(0, 2))
    await Promise.resolve()
    expect(settled).toBe(false)

    reader.push(bytes.subarray(2))
    const frame = await pending
    expect(frame.messageType).toBe(RustToTsMessageTypes.Result)
    expect(Buffer.from(frame.payload).toString('utf8')).toBe('done')
  })

  test('reads merged frames one at a time', async () => {
    const reader = new FrameReader()
    const first = encodeRustToTsFrame(RustToTsMessageTypes.Log, Buffer.from([0x01]))
    const second = encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.from('ok'))

    reader.push(Buffer.concat([first, second]))

    const a = await reader.readRustToTsFrame()
    const b = await reader.readRustToTsFrame()

    expect(a.messageType).toBe(RustToTsMessageTypes.Log)
    expect([...a.payload]).toEqual([0x01])
    expect(b.messageType).toBe(RustToTsMessageTypes.Result)
    expect(Buffer.from(b.payload).toString('utf8')).toBe('ok')
  })

  test('reassembles a frame delivered one byte per chunk', async () => {
    // Chunks are kept as a list and joined only when a whole frame is there,
    // so this walks the reassembly path end to end: a prefix spread over four
    // chunks, then a body spread over many more.
    const reader = new FrameReader()
    const payload = Buffer.from('a'.repeat(200), 'utf8')
    const bytes = encodeRustToTsFrame(RustToTsMessageTypes.Result, payload)

    const pending = reader.readRustToTsFrame()
    for (const byte of bytes) {
      reader.push(Buffer.from([byte]))
    }

    const frame = await pending
    expect(frame.messageType).toBe(RustToTsMessageTypes.Result)
    expect(Buffer.from(frame.payload).toString('utf8')).toBe(payload.toString('utf8'))
  })

  test('keeps the remainder when a chunk ends mid-frame', async () => {
    // The second frame starts inside the first chunk and finishes in the
    // second, so the leftover of chunk one has to survive the first read
    // intact and line up with what follows.
    const reader = new FrameReader()
    const first = encodeRustToTsFrame(RustToTsMessageTypes.Log, Buffer.from('one', 'utf8'))
    const second = encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.from('two', 'utf8'))
    const stream = Buffer.concat([first, second])
    const split = first.byteLength + 3

    reader.push(stream.subarray(0, split))
    reader.push(stream.subarray(split))

    const a = await reader.readRustToTsFrame()
    const b = await reader.readRustToTsFrame()

    expect(a.messageType).toBe(RustToTsMessageTypes.Log)
    expect(Buffer.from(a.payload).toString('utf8')).toBe('one')
    expect(b.messageType).toBe(RustToTsMessageTypes.Result)
    expect(Buffer.from(b.payload).toString('utf8')).toBe('two')
  })

  test('rejects pending reads when closed', async () => {
    const reader = new FrameReader()
    const pending = reader.readFrame()
    reader.close(new Error('boom'))

    await expect(pending).rejects.toThrow(/boom/)
  })

  test('a bad length prefix rejects the pending read instead of throwing out of push', async () => {
    // `push` runs inside the socket's 'data' listener, so a synchronous throw
    // here would surface as an uncaughtException and kill the host process.
    // It must reject the waiting read instead. Zero length and oversized length
    // are the two prefixes `tryReadFrame` refuses.
    for (const prefix of [
      Buffer.from([0x00, 0x00, 0x00, 0x00]),
      Buffer.from([0xFF, 0xFF, 0xFF, 0xFF]),
    ]) {
      const reader = new FrameReader()
      const pending = reader.readFrame()

      expect(() => reader.push(prefix)).not.toThrow()
      await expect(pending).rejects.toThrow(/frame length/)
    }
  })

  test('close hands out the whole frames left, then the error of the bytes behind them', async () => {
    const reader = new FrameReader()
    reader.push(Buffer.concat([
      encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.from('whole')),
      Buffer.alloc(4), // no frame is 0 bytes long
    ]))
    reader.close(new Error('socket closed'))
    expect(Buffer.from((await reader.readFrame()).payload).toString('utf8')).toBe('whole')
    await expect(reader.readFrame()).rejects.toThrow(/frame length/)
  })

  test('close settles pending reads even when the buffered prefix is unreadable', async () => {
    // close() drains buffered frames before rejecting. That drain re-reads the
    // same bad prefix and throws; that must not skip the rejection loop and
    // leave the read unsettled forever (a hung run holding a pool slot).
    const reader = new FrameReader()
    const pending = reader.readFrame()

    // Seed the bad prefix without going through push's own guard.
    ;(reader as unknown as { chunks: Buffer[], buffered: number }).chunks
      = [Buffer.from([0, 0, 0, 0])]
    ;(reader as unknown as { chunks: Buffer[], buffered: number }).buffered = 4

    expect(() => reader.close(new Error('socket closed'))).not.toThrow()
    await expect(pending).rejects.toThrow()
  })
})

describe('messages in pieces', () => {
  function piece(runId: number, left: number, data: Uint8Array): Buffer {
    return Buffer.concat([encodePieceHead(RustToTsMessageTypes.Piece, runId, left, data.byteLength), data])
  }

  /**
   * Type byte, run id, then bytes that differ from place to place.
   * @param total
   * @param type
   * @param runId
   */
  function message(total: number, type: number = RustToTsMessageTypes.Result, runId = 1): Buffer {
    const body = Buffer.allocUnsafe(total)
    for (let i = 0; i < total; i += 4099)
      body.fill(i / 4099, i, Math.min(total, i + 4099))
    body[0] = type
    body.writeUInt32BE(runId, 1)
    return body
  }

  function split(runId: number, body: Buffer): Buffer[] {
    const frames: Buffer[] = []
    for (let at = 0; at < body.byteLength; at += PIECE_DATA_BYTES)
      frames.push(piece(runId, body.byteLength - at, body.subarray(at, at + PIECE_DATA_BYTES)))
    return frames
  }

  /**
   * Pieces are joined from a connection's second frame on.
   */
  async function readerPastFirstFrame(): Promise<FrameReader> {
    const reader = new FrameReader()
    reader.push(encodeRustToTsFrame(RustToTsMessageTypes.Hello, Buffer.of(0)))
    expect((await reader.readFrame()).messageType).toBe(RustToTsMessageTypes.Hello)
    return reader
  }

  test('a piece is u32 runId, u32 left, then data', () => {
    expect(encodePieceHead(TsToRustMessageTypes.Piece, 7, 0x01020304, 5)).toEqual(
      Buffer.from([0, 0, 0, 14, 0x12, 0, 0, 0, 7, 1, 2, 3, 4]),
    )
    expect(PIECE_MAX_FRAME).toBe(65536)
    expect(PIECE_DATA_BYTES).toBe(65527)
  })

  test.each([
    65537,
    2 * PIECE_DATA_BYTES,
    2 * PIECE_DATA_BYTES + 1,
    DEFAULT_MAX_FRAME_LENGTH,
  ])('a message of %i bytes is handed out whole and unchanged', async (total) => {
    const reader = await readerPastFirstFrame()
    const body = message(total)
    const wire = Buffer.concat(split(1, body))
    const read = reader.readRustToTsFrame()
    // Odd steps, so heads and data are cut everywhere.
    for (let at = 0; at < wire.byteLength; at += 60_001)
      reader.push(wire.subarray(at, at + 60_001))
    const frame = await read
    expect(frame.messageType).toBe(RustToTsMessageTypes.Result)
    expect(Buffer.compare(frame.payload, body.subarray(1))).toBe(0)
  })

  test('a result in pieces overtaken by one begun later brings no older slotAllowance', async () => {
    function result(runId: number, allowance: number, total = 65537): Buffer {
      const body = message(total, RustToTsMessageTypes.Result, runId)
      body.writeUInt32BE(allowance, 5)
      return body
    }
    async function allowances(wire: Buffer[], results: number): Promise<number[]> {
      const reader = await readerPastFirstFrame()
      reader.push(Buffer.concat(wire))
      const seen: number[] = []
      while (seen.length < results)
        seen.push(peekRunCompletionSlotAllowance((await reader.readFrame()).payload))
      return seen
    }
    const [a1, a2] = split(1, result(1, 16)) as [Buffer, Buffer]
    const [b1, b2] = split(2, result(2, 4)) as [Buffer, Buffer]
    const small = encodeRustToTsFrame(RustToTsMessageTypes.Result, result(3, 2, 20).subarray(1))
    // A small one, or a large one, that began after it.
    expect(await allowances([a1, small, a2], 2)).toEqual([2, 0])
    expect(await allowances([a1, b1, b2, a2], 2)).toEqual([4, 0])
    // In the order they began each brings its number.
    expect(await allowances([a1, b1, a2, b2], 2)).toEqual([16, 4])
    expect(await allowances([small, a1, a2], 2)).toEqual([2, 16])
    // One that gives no opinion, small or large, leaves the other its number.
    const none = encodeRustToTsFrame(RustToTsMessageTypes.Result, result(3, 0, 20).subarray(1))
    const [n1, n2] = split(3, result(3, 0)) as [Buffer, Buffer]
    expect(await allowances([a1, none, a2], 2)).toEqual([0, 16])
    expect(await allowances([a1, n1, n2, a2], 2)).toEqual([0, 16])
  })

  test('a bridge call neither counts as a result nor loses a byte to one', async () => {
    const result = message(65537, RustToTsMessageTypes.Result, 1)
    const call = message(65537, RustToTsMessageTypes.BridgeCall, 2)
    for (const body of [result, call])
      body.writeUInt32BE(9, 5)
    const [r1, r2] = split(1, result) as [Buffer, Buffer]
    const [c1, c2] = split(2, call) as [Buffer, Buffer]
    const shortCall = encodeRustToTsFrame(RustToTsMessageTypes.BridgeCall, message(20, RustToTsMessageTypes.BridgeCall, 3).subarray(1))
    const shortResult = encodeRustToTsFrame(RustToTsMessageTypes.Result, message(20, RustToTsMessageTypes.Result, 3).subarray(1))
    const last = async (...wire: Buffer[]): Promise<Buffer> => {
      const reader = await readerPastFirstFrame()
      reader.push(Buffer.concat(wire))
      await reader.readFrame()
      return Buffer.from((await reader.readFrame()).payload)
    }
    // Each began before the other one, which is out first.
    expect((await last(r1, shortCall, r2)).equals(result.subarray(1))).toBe(true)
    expect((await last(r1, c1, c2, r2)).equals(result.subarray(1))).toBe(true)
    expect((await last(c1, shortResult, c2)).equals(call.subarray(1))).toBe(true)
  })

  test('a head that arrives one byte at a time is read right', async () => {
    const reader = await readerPastFirstFrame()
    const body = message(65537)
    const wire = Buffer.concat(split(1, body))
    for (let at = 0; at < 20; at++)
      reader.push(wire.subarray(at, at + 1))
    reader.push(wire.subarray(20))
    expect(Buffer.compare((await reader.readFrame()).payload, body.subarray(1))).toBe(0)
  })

  test('a frame longer than a piece is still read whole', async () => {
    const reader = new FrameReader()
    reader.push(encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.alloc(200_000, 5)))
    expect((await reader.readFrame()).payload.byteLength).toBe(200_000)
  })

  test('pieces of two runs and small frames mix', async () => {
    const reader = await readerPastFirstFrame()
    const [a, b] = [message(200_000), message(150_000, RustToTsMessageTypes.BridgeCall, 2)]
    const [as, bs] = [split(1, a), split(2, b)]
    const small = encodeRustToTsFrame(RustToTsMessageTypes.Started, Buffer.from([0, 0, 0, 3]))
    reader.push(Buffer.concat([as[0]!, bs[0]!, small, as[1]!, bs[1]!, as[2]!, bs[2]!, as[3]!]))
    expect((await reader.readFrame()).messageType).toBe(RustToTsMessageTypes.Started)
    const second = await reader.readFrame()
    expect(second.messageType).toBe(RustToTsMessageTypes.BridgeCall)
    expect(Buffer.compare(second.payload, b.subarray(1))).toBe(0)
    expect(Buffer.compare((await reader.readFrame()).payload, a.subarray(1))).toBe(0)
  })

  const full = message(PIECE_DATA_BYTES)
  const corrupt: Record<string, { frames: () => Buffer[], says: RegExp }> = {
    'a payload too short for its head': {
      frames: () => [encodeFrame(RustToTsMessageTypes.Piece, Buffer.alloc(7))],
      says: /at least 8/,
    },
    'an empty piece for nothing begun': { frames: () => [piece(1, 0, Buffer.alloc(0))], says: /0 bytes with 0 left/ },
    'an empty piece for a message begun': {
      frames: () => [piece(1, 70_000, full), piece(1, 0, Buffer.alloc(0))],
      says: /says 0 bytes are left, expected 4473/,
    },
    'no data although bytes are left': {
      frames: () => [piece(1, 70_000, full), piece(1, 4473, Buffer.alloc(0))],
      says: /0 bytes with 4473 left/,
    },
    'a type that never travels in pieces': {
      frames: () => [piece(1, 70_000, message(PIECE_DATA_BYTES, RustToTsMessageTypes.StreamChunk))],
      says: /message type 0x0a cannot travel in pieces/,
    },
    'a message short enough for one frame': { frames: () => [piece(1, 65536, full)], says: /65536 bytes cannot/ },
    'a message over the frame limit': {
      frames: () => [piece(1, DEFAULT_MAX_FRAME_LENGTH + 1, full)],
      says: /67108865 bytes cannot/,
    },
    'a left that skips ahead': {
      frames: () => [piece(1, 200_000, full), piece(1, 200_000 - PIECE_DATA_BYTES - 1, full)],
      says: /expected 134473/,
    },
    'more data than is left': {
      frames: () => [piece(1, 70_000, full), piece(1, 4473, Buffer.alloc(4474))],
      says: /4474 bytes with 4473 left/,
    },
    'a first piece that is not full': { frames: () => [piece(1, 70_000, Buffer.of(2))], says: /1 bytes with 70000 left/ },
    'a middle piece that is not full': {
      frames: () => [piece(1, 200_000, full), piece(1, 200_000 - PIECE_DATA_BYTES, Buffer.alloc(100))],
      says: /100 bytes with 134473 left/,
    },
    'a piece longer than allowed': {
      frames: () => [piece(1, 200_000, message(PIECE_DATA_BYTES + 1))],
      says: /65528 bytes with 200000 left/,
    },
    'a last piece longer than allowed': {
      frames: () => [piece(1, 2 * PIECE_DATA_BYTES + 1, full), piece(1, PIECE_DATA_BYTES + 1, message(PIECE_DATA_BYTES + 1))],
      says: /65528 bytes with 65528 left/,
    },
    'a message of another run': { frames: () => [piece(2, 70_000, full)], says: /piece for run 2 carries a message of run 1/ },
    'messages over the frame limit together': {
      frames: () => [piece(1, 40 * 1024 * 1024, full), piece(2, 24 * 1024 * 1024 + 1, message(PIECE_DATA_BYTES, RustToTsMessageTypes.Result, 2))],
      says: /exceed 67108864 bytes together/,
    },
  }

  test.each(Object.entries(corrupt))('%s closes the reader, and nothing behind it is read', async (_name, { frames, says }) => {
    const reader = await readerPastFirstFrame()
    const read = reader.readFrame()
    reader.push(Buffer.concat([...frames(), encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.from('later'))]))
    await expect(read).rejects.toThrow(says)
    await expect(reader.readFrame()).rejects.toThrow(says)
  })

  test('a bad piece found while nobody waits closes the reader for later bytes too', async () => {
    const reader = await readerPastFirstFrame()
    reader.push(piece(1, 0, Buffer.alloc(0)))
    await expect(reader.readRustToTsFrame()).rejects.toThrow(/0 bytes with 0 left/)
    reader.push(encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.from('later')))
    await expect(reader.readRustToTsFrame()).rejects.toThrow(/0 bytes with 0 left/)
  })

  test.each([
    'BridgeCall',
    'Result',
    'RunComplete',
    'Started',
    'StreamPull',
    'StreamCancel',
    'StreamChunk',
    'StreamEnd',
  ] as const)('a whole %s of a run between the pieces of its message closes the reader', async (name) => {
    const reader = await readerPastFirstFrame()
    const read = reader.readFrame()
    const says = /for run 1 came between the pieces of another/
    reader.push(piece(1, 70_000, full))
    reader.push(encodeRustToTsFrame(RustToTsMessageTypes[name], Buffer.from([0, 0, 0, 1])))
    await expect(read).rejects.toThrow(says)
    await expect(reader.readFrame()).rejects.toThrow(says)
    expect(held(reader)).toEqual([0, 0, 0])
  })

  test('other runs\' messages and replies with the same number as request id may come between pieces', async () => {
    const reader = await readerPastFirstFrame()
    const body = message(70_000)
    const [first, last] = split(1, body)
    const { DisposePrefixResult, PrecompileResult, Result, StatsResult } = RustToTsMessageTypes
    const between = [
      encodeRustToTsFrame(Result, Buffer.from([0, 0, 0, 2])),
      ...[PrecompileResult, DisposePrefixResult, StatsResult].map((type) => encodeRustToTsFrame(type, Buffer.from([0, 0, 0, 1]))),
    ]
    reader.push(Buffer.concat([first!, ...between, last!]))
    for (const type of [Result, PrecompileResult, DisposePrefixResult, StatsResult])
      expect((await reader.readFrame()).messageType).toBe(type)
    expect(Buffer.compare((await reader.readFrame()).payload, body.subarray(1))).toBe(0)
  })

  test('a message too short to name its run may come between pieces', async () => {
    const reader = await readerPastFirstFrame()
    const body = message(70_000)
    const [first, last] = split(1, body)
    const short = encodeRustToTsFrame(RustToTsMessageTypes.Started, Buffer.from([0, 0]))
    // The frame behind it is 65536 bytes long: read on, the short one names run 1.
    const long = encodeRustToTsFrame(RustToTsMessageTypes.StatsResult, Buffer.alloc(PIECE_MAX_FRAME - 1))
    reader.push(Buffer.concat([first!, short, long, last!]))
    expect((await reader.readFrame()).payload.byteLength).toBe(2)
    expect((await reader.readFrame()).messageType).toBe(RustToTsMessageTypes.StatsResult)
    expect(Buffer.compare((await reader.readFrame()).payload, body.subarray(1))).toBe(0)
  })

  /**
   * What a reader still holds: messages begun, their announced sum, buffered bytes.
   * @param reader
   */
  function held(reader: FrameReader): number[] {
    const { pieced, piecedTotal, buffered } = reader as unknown as { pieced: Map<number, unknown>, piecedTotal: number, buffered: number }
    return [pieced.size, piecedTotal, buffered]
  }

  test('closing frees half messages and still hands out everything that was complete', async () => {
    const reader = await readerPastFirstFrame()
    const [a, b] = [message(70_000), message(200_000, RustToTsMessageTypes.Result, 2)]
    const [as, bs] = [split(1, a), split(2, b)]
    const read = reader.readFrame()
    reader.push(Buffer.concat([as[0]!, bs[0]!]))
    expect(held(reader)).toEqual([2, 270_000, 0])
    expect((reader as unknown as { chunks: unknown[] }).chunks).toEqual([])
    reader.push(encodeRustToTsFrame(RustToTsMessageTypes.Started, Buffer.from([0, 0, 0, 3])))
    expect((await read).messageType).toBe(RustToTsMessageTypes.Started)
    // Buffered and unread at the close: a last piece, a whole frame, a cut one.
    const small = encodeRustToTsFrame(RustToTsMessageTypes.Result, Buffer.from([0, 0, 0, 4]))
    reader.push(Buffer.concat([as[1]!, small, bs[1]!.subarray(0, 100)]))
    reader.close(new Error('gone'))
    expect(held(reader)).toEqual([0, 0, 0])
    expect(Buffer.compare((await reader.readFrame()).payload, a.subarray(1))).toBe(0)
    expect([...(await reader.readFrame()).payload]).toEqual([0, 0, 0, 4])
    await expect(reader.readFrame()).rejects.toThrow('gone')
  })

  test('a piece as the first frame is handed out as it is', async () => {
    const reader = new FrameReader()
    reader.push(piece(1, 70_000, message(PIECE_DATA_BYTES)))
    const frame = await reader.readFrame()
    expect(frame.messageType).toBe(RustToTsMessageTypes.Piece)
    expect(frame.payload.byteLength).toBe(8 + PIECE_DATA_BYTES)
  })

  test('pieces behind the first frame are joined when the reader closes before the next read', async () => {
    const reader = new FrameReader()
    const first = reader.readFrame()
    const body = message(70_000)
    reader.push(encodeRustToTsFrame(RustToTsMessageTypes.Hello, Buffer.of(0)))
    reader.push(Buffer.concat(split(1, body)))
    reader.close(new Error('gone'))
    expect((await first).messageType).toBe(RustToTsMessageTypes.Hello)
    const frame = await reader.readFrame()
    expect(frame.messageType).toBe(RustToTsMessageTypes.Result)
    expect(Buffer.compare(frame.payload, body.subarray(1))).toBe(0)
    await expect(reader.readFrame()).rejects.toThrow('gone')
  })

  test('messages that make up exactly the frame limit together are fine, and finished ones no longer count', async () => {
    const reader = await readerPastFirstFrame()
    const half = (runId: number): Buffer => message(DEFAULT_MAX_FRAME_LENGTH / 2, RustToTsMessageTypes.Result, runId)
    const [a, b, c] = [split(1, half(1)), split(2, half(2)), split(3, half(3))]
    reader.push(Buffer.concat([a[0]!, b[0]!, ...a.slice(1), c[0]!, ...b.slice(1), ...c.slice(1)]))
    for (let runId = 1; runId <= 3; runId++)
      expect(Buffer.compare((await reader.readFrame()).payload, half(runId).subarray(1))).toBe(0)
  })

  test('announcing 64 MiB reserves nothing', async () => {
    const head = piece(1, DEFAULT_MAX_FRAME_LENGTH, full)
    const before = process.memoryUsage().arrayBuffers
    const reads: Promise<unknown>[] = []
    const readers = await Promise.all(Array.from({ length: 20 }, async () => {
      const reader = await readerPastFirstFrame()
      reader.push(head)
      reads.push(expect(reader.readFrame()).rejects.toThrow('gone'))
      return reader
    }))
    expect(process.memoryUsage().arrayBuffers - before).toBeLessThan(8 * 1024 * 1024)
    for (const reader of readers) {
      expect(held(reader)).toEqual([1, DEFAULT_MAX_FRAME_LENGTH, 0])
      const { pieced } = reader as unknown as { pieced: Map<number, { left: number, parts: Buffer[] }> }
      expect(pieced.get(1)!.left).toBe(DEFAULT_MAX_FRAME_LENGTH - PIECE_DATA_BYTES)
      const kept = pieced.get(1)!.parts.reduce((sum, part) => sum + part.byteLength, 0)
      expect(kept).toBe(PIECE_DATA_BYTES)
      reader.close(new Error('gone'))
    }
    await Promise.all(reads)
  })
})

describe('Authenticate payload', () => {
  const descriptorToken = new Uint8Array(16).fill(0xAB)

  test('auth payload roundtrip preserves version, probe and token', () => {
    const probe = serializationProbe()
    const payload = encodeAuthenticatePayload({
      version: VERSION,
      role: PeerRole.Node,
      probe,
      descriptorToken,
    })
    const auth = decodeAuthenticatePayload(payload)

    expect(auth.version).toBe(VERSION)
    expect(auth.role).toBe(PeerRole.Node)
    expect(Buffer.from(auth.probe)).toEqual(probe)
    expect(Buffer.from(auth.descriptorToken)).toEqual(Buffer.from(descriptorToken))
  })

  test('auth payload rejects a wrong-size descriptor token', () => {
    expect(() => encodeAuthenticatePayload({
      version: VERSION,
      role: PeerRole.Node,
      probe: serializationProbe(),
      descriptorToken: new Uint8Array(8),
    })).toThrow(/descriptor token must be exactly 16 bytes/)
  })

  test('the probe is a serialized null carrying the format version', () => {
    const probe = serializationProbe()
    expect(probe[0]).toBe(0xFF) // V8 serialization header tag
    expect(probe[1]).toBeGreaterThan(0) // format version
    expect(deserializeValue(probe)).toBeNull()
  })

  test('auth payload rejects too-short payload', () => {
    expect(() => decodeAuthenticatePayload(Buffer.from([0x00]))).toThrow(
      /payload too short for Authenticate/,
    )
  })

  test('auth payload rejects a probe length past the end', () => {
    // version "1", role node, no incarnation, probe length 99, one byte.
    const payload = Buffer.from([0, 0, 0, 1, 0x31, 0x00, 0x00, 0x00, 0x00, 0x00, 0x63, 0xFF])
    expect(() => decodeAuthenticatePayload(payload)).toThrow(
      /Authenticate payload truncated/,
    )
  })

  test('the role byte sits right after the version, then an absent incarnation', () => {
    const payload = encodeAuthenticatePayload({
      version: '1.2.3-next.4',
      role: PeerRole.Supervisor,
      probe: serializationProbe(),
      descriptorToken,
    })
    expect(payload.readUInt32BE(0)).toBe(12)
    expect(payload.subarray(4, 16).toString()).toBe('1.2.3-next.4')
    expect(payload[16]).toBe(1)
    expect(payload[17]).toBe(0) // incarnation absent
    expect(payload.readUInt32BE(18)).toBe(serializationProbe().byteLength)
    expect(decodeAuthenticatePayload(payload).role).toBe(PeerRole.Supervisor)
  })

  test('auth payload rejects an unknown role', () => {
    const payload = encodeAuthenticatePayload({
      version: VERSION,
      role: PeerRole.Node,
      probe: serializationProbe(),
      descriptorToken,
    })
    payload[4 + VERSION.length] = 2
    expect(() => decodeAuthenticatePayload(payload)).toThrow(/unknown peer role 2/)
  })
})

describe('Hello payload', () => {
  test('roundtrip preserves status, child facts, probe and message', () => {
    const probe = serializationProbe()
    const hello = decodeHelloPayload(
      encodeHelloPayload({
        status: HelloStatus.V8FormatMismatch,
        version: '1.2.3',
        childId: 2n ** 64n - 1n,
        kind: 3,
        key: 'tenant-a',
        probe,
        message: 'format mismatch',
      }),
    )
    expect(hello.status).toBe(HelloStatus.V8FormatMismatch)
    expect(hello.version).toBe('1.2.3')
    expect(hello.childId).toBe(2n ** 64n - 1n)
    expect(hello.kind).toBe(3)
    expect(hello.key).toBe('tenant-a')
    expect(Buffer.from(hello.probe)).toEqual(probe)
    expect(hello.message).toBe('format mismatch')
  })

  test('an accepting Hello carries an empty message', () => {
    const hello = decodeHelloPayload(
      encodeHelloPayload({ status: HelloStatus.Ok, version: VERSION, childId: 1n, kind: 0, probe: serializationProbe(), message: '' }),
    )
    expect(hello.status).toBe(HelloStatus.Ok)
    expect(hello.message).toBe('')
  })

  test('decodes the runtime layout byte for byte, key absent', () => {
    const probe = serializationProbe()
    const bytes = Buffer.concat([
      Buffer.from([0x00]), // status ok
      Buffer.from([0, 0, 0, 5]), // version
      Buffer.from('1.2.3'),
      Buffer.from([0, 0, 0, 0, 0, 0, 0, 7]), // childId
      Buffer.from([0x01]), // kind prefix
      Buffer.from([0x00]), // key absent
      Buffer.from([0, 0, 0, probe.byteLength]),
      probe,
      Buffer.from([0, 0, 0, 0]), // empty message
    ])
    const hello = decodeHelloPayload(bytes)
    expect(hello.version).toBe('1.2.3')
    expect(hello.childId).toBe(7n)
    expect(hello.kind).toBe(1)
    expect('key' in hello).toBe(false)
    expect(Buffer.from(hello.probe)).toEqual(probe)
    expect(encodeHelloPayload(hello)).toEqual(bytes)
  })

  test('rejects trailing bytes', () => {
    const bytes = encodeHelloPayload({ status: HelloStatus.Ok, version: VERSION, childId: 1n, kind: 0, probe: serializationProbe(), message: '' })
    expect(() => decodeHelloPayload(Buffer.concat([bytes, Buffer.from([0])]))).toThrow(/trailing bytes/)
  })

  test('rejects a truncated payload', () => {
    expect(() => decodeHelloPayload(Buffer.from([0x00, 0x00]))).toThrow(
      /unexpected end of payload/,
    )
  })

  test('the front decodes alone, whatever follows it', () => {
    const bytes = Buffer.concat([
      Buffer.from([HelloStatus.VersionMismatch, 0, 0, 0, 5]),
      Buffer.from('9.9.9'),
      Buffer.from([0xEE]),
    ])
    expect(decodeHelloFront(bytes)).toEqual({ status: HelloStatus.VersionMismatch, version: '9.9.9' })
    expect(() => decodeHelloPayload(bytes)).toThrow()
  })

  test('status values match the runtime', () => {
    expect(HelloStatus).toEqual({ Ok: 0, VersionMismatch: 1, V8FormatMismatch: 2, StaleIncarnation: 3 })
  })
})

function readU32BE(buf: Buffer, offset: number): number {
  return buf.readUInt32BE(offset)
}
function readString(buf: Buffer, offset: number): { value: string, end: number } {
  const len = readU32BE(buf, offset)
  return { value: buf.subarray(offset + 4, offset + 4 + len).toString('utf8'), end: offset + 4 + len }
}

describe('payload encoders', () => {
  test('encodeRunPayload encodes runId, an absent key, and code correctly', () => {
    const buf = encodeRunPayload({ runId: 7, code: 'export default 1' })
    expect(readU32BE(buf, 0)).toBe(7) // runId
    expect(buf[4]).toBe(0) // key: absent
    const { value: code } = readString(buf, 5)
    expect(code).toBe('export default 1')
  })

  test('encodeRunPayload with no filename writes absent byte', () => {
    const buf = encodeRunPayload({ runId: 1, code: 'x' })
    const codeEnd = 4 + 1 + 4 + 1 // runId + key + codeLen + 1 char
    expect(buf[codeEnd]).toBe(0) // filename absent
  })

  test('encodeRunPayload with filename writes present byte and string', () => {
    const buf = encodeRunPayload({ runId: 1, code: 'x', filename: 'agent' })
    const codeEnd = 4 + 1 + 4 + 1
    expect(buf[codeEnd]).toBe(1) // filename present
    const { value: fn } = readString(buf, codeEnd + 1)
    expect(fn).toBe('agent')
  })

  test('encodePrecompilePayload leads with its requestId, then the hash, the id and an absent key', () => {
    const runBuf = encodeRunPayload({ runId: 0, code: 'x' })
    const { payload: preBuf, hash } = encodePrecompilePayload({ requestId: 12, id: 'p', code: 'x' })
    // Same leading-id and key layout as Run, plus the hash (16) and the id
    // (4 + 1), minus the run limits (8) and the trailing optional-call byte.
    expect(preBuf.byteLength).toBe(runBuf.byteLength + 16 + 5 - 8 - 1)
    expect(readU32BE(preBuf, 0)).toBe(12)
    expect(hash.byteLength).toBe(16)
    expect(preBuf.subarray(4, 20).equals(hash)).toBe(true)
    const { value: id, end } = readString(preBuf, 20)
    expect(id).toBe('p')
    expect(preBuf[end]).toBe(0) // key: absent
    const { value: code } = readString(preBuf, end + 1)
    expect(code).toBe('x')
  })

  test('the Precompile code hash matches the shared vector (crates/wire/src/frame.rs)', () => {
    const { payload, hash } = encodePrecompilePayload({
      requestId: 1,
      id: 'p',
      code: 'export default 1',
      filename: 'a.js',
      heap: { memoryMb: 64 },
      globals: [{ kind: 'string', name: 'answer', expr: '42' }],
      imports: [{ specifier: 'lib:x', source: 'export const x = 1' }],
    })
    expect(payload.toString('hex')).toBe('000000019c0151069957142d7b202a45e999faaa000000017000000000106578706f72742064656661756c7420310100000004612e6a73010000004000000000010100000006616e737765720100000002343200000001000000056c69623a7800000000126578706f727420636f6e73742078203d2031')
    expect(hash.toString('hex')).toBe('9c0151069957142d7b202a45e999faaa')
  })

  test('the code hash covers the bundle, not the request id, the prefix id or the heap block', () => {
    const base = { requestId: 1, id: 'p', code: 'export default 1', globals: [{ kind: 'data', name: 'cfg', value: { a: 1 } }] } as const
    const { hash } = encodePrecompilePayload(base)
    expect(encodePrecompilePayload({ ...base, requestId: 2, heap: { memoryMb: 8 } }).hash.equals(hash)).toBe(true)
    expect(encodePrecompilePayload({ ...base, id: 'another id' }).hash.equals(hash)).toBe(true)
    expect(encodePrecompilePayload({ ...base, code: 'export default 2' }).hash.equals(hash)).toBe(false)
    expect(encodePrecompilePayload({ ...base, filename: 'a.js' }).hash.equals(hash)).toBe(false)
    expect(encodePrecompilePayload({ ...base, globals: [{ kind: 'data', name: 'cfg', value: { a: 2 } }] }).hash.equals(hash)).toBe(false)
    expect(encodePrecompilePayload({ ...base, imports: [{ specifier: 'lib:x', source: '' }] }).hash.equals(hash)).toBe(false)
  })

  test('encodePrefixRunPayload encodes runId, prefixId, and the call', () => {
    const argsBlob = serializeValue([1, 'a'])
    const hash = Buffer.alloc(16, 7)
    const buf = encodePrefixRunPayload({ runId: 3, prefixId: '42', hash, call: { exportPath: 'handler', argsBlob } })
    expect(readU32BE(buf, 0)).toBe(3) // runId
    const { value: prefixId, end } = readString(buf, 4)
    expect(prefixId).toBe('42')
    expect(buf.subarray(end, end + 16).equals(hash)).toBe(true)
    // hash(16) + run limits(8) + globals count(4) + rebinds count(4), then
    // the CallSpec with no presence byte: String exportPath + value slot.
    const off = end + 16 + 8 + 4 + 4
    const { value: path, end: pathEnd } = readString(buf, off)
    expect(path).toBe('handler')
    const argsLength = readU32BE(buf, pathEnd)
    expect(deserializeValue(buf.subarray(pathEnd + 4, pathEnd + 4 + argsLength))).toEqual([1, 'a'])
    expect(pathEnd + 4 + argsLength).toBe(buf.byteLength)
  })

  test('encodeRunPayload without a call ends with an absent-call byte', () => {
    const buf = encodeRunPayload({ runId: 1, code: 'x' })
    expect(buf[buf.byteLength - 1]).toBe(0)
  })

  test('encodeRunPayload lays out the call as exportPath + args value slot', () => {
    const argsBlob = serializeValue([1, 'a'])
    const buf = encodeRunPayload({
      runId: 1,
      code: 'x',
      call: { exportPath: 'default.fetch', argsBlob },
    })
    // Skip runId(4) + key absent(1) + code(4+1) + filename absent(1) + heap(2) +
    // limits(8) + globals count(4) + imports count(4)
    let off = 4 + 1 + 4 + 1 + 1 + 10 + 4 + 4
    expect(buf[off]).toBe(1) // call: present
    off += 1
    const { value: path, end } = readString(buf, off)
    expect(path).toBe('default.fetch')
    const argsLength = readU32BE(buf, end)
    expect(deserializeValue(buf.subarray(end + 4, end + 4 + argsLength))).toEqual([1, 'a'])
    expect(end + 4 + argsLength).toBe(buf.byteLength)
  })

  test('encodeDisposePrefixPayload encodes the requestId, then the prefixId string', () => {
    const buf = encodeDisposePrefixPayload(7, '99')
    expect(readU32BE(buf, 0)).toBe(7)
    const { value } = readString(buf, 4)
    expect(value).toBe('99')
    expect(buf.byteLength).toBe(4 + 4 + 2) // u32 requestId + u32 len + '99'
  })

  // ── imports field wire encoding ────────────────────────────────────────
  // Each binding is `String specifier` + `u8 kind`: source modules (kind 0)
  // carry ESM text; host modules (kind 1) carry their shape as a data tree.
  // The Rust parser is in `crates/wire/src/frame.rs`; the round-trip
  // tests there mirror the layout asserted below.

  test('encodeRunPayload with one source import lays out specifier, kind, source', () => {
    const buf = encodeRunPayload({
      runId: 1,
      code: 'x',
      imports: [
        { specifier: 'lib:math', source: 'export const add = (a, b) => a + b' },
      ],
    })
    // Skip runId(4) + key absent(1) + code(4+1) + filename absent(1) + heap(2) +
    // limits(8) + globals count(4)
    let off = 4 + 1 + 4 + 1 + 1 + 10 + 4
    expect(readU32BE(buf, off)).toBe(1) // imports count
    off += 4
    const { value: specifier, end: e1 } = readString(buf, off)
    expect(specifier).toBe('lib:math')
    expect(buf[e1]).toBe(0) // kind: source
    const { value: source, end: e2 } = readString(buf, e1 + 1)
    expect(source).toBe('export const add = (a, b) => a + b')
    expect(buf[e2]).toBe(0) // call: absent
    expect(e2 + 1).toBe(buf.byteLength)
  })

  test('encodeRunPayload lays out a host-module tree as tagged nodes', () => {
    const buf = encodeRunPayload({
      runId: 1,
      code: 'x',
      imports: [
        {
          specifier: 'tools:search',
          module: [
            ['query', { kind: 'function' }],
            ['limit', { kind: 'data', value: true }],
            ['nested', { kind: 'object', entries: [['inner', { kind: 'function' }]] }],
          ],
        },
      ],
    })
    let off = 4 + 1 + 4 + 1 + 1 + 10 + 4
    expect(readU32BE(buf, off)).toBe(1) // imports count
    off += 4
    const { value: specifier, end: e1 } = readString(buf, off)
    expect(specifier).toBe('tools:search')
    off = e1
    expect(buf[off]).toBe(1) // kind: host
    off += 1
    expect(readU32BE(buf, off)).toBe(3) // export count
    off += 4
    const { value: n1, end: e2 } = readString(buf, off)
    expect(n1).toBe('query')
    expect(buf[e2]).toBe(0) // node tag: function
    off = e2 + 1
    const { value: n2, end: e3 } = readString(buf, off)
    expect(n2).toBe('limit')
    expect(buf[e3]).toBe(1) // node tag: data
    // Value slot: u32 byteLength + blob (no tag byte — one codec).
    const dataLength = readU32BE(buf, e3 + 1)
    expect(deserializeValue(buf.subarray(e3 + 5, e3 + 5 + dataLength))).toBe(true)
    off = e3 + 5 + dataLength
    const { value: n3, end: e4 } = readString(buf, off)
    expect(n3).toBe('nested')
    expect(buf[e4]).toBe(2) // node tag: object
    expect(readU32BE(buf, e4 + 1)).toBe(1) // 1 child
    const { value: c1, end: e5 } = readString(buf, e4 + 5)
    expect(c1).toBe('inner')
    expect(buf[e5]).toBe(0) // node tag: function
    expect(buf[e5 + 1]).toBe(0) // call: absent
    expect(e5 + 2).toBe(buf.byteLength)
  })

  test('encodeRunPayload with multiple imports preserves order', () => {
    const buf = encodeRunPayload({
      runId: 1,
      code: 'x',
      imports: [
        { specifier: 'lib:a', source: 'export const a = 1' },
        { specifier: 'lib:b', source: 'export const b = 2' },
      ],
    })
    let off = 4 + 1 + 4 + 1 + 1 + 10 + 4
    expect(readU32BE(buf, off)).toBe(2) // imports count
    off += 4
    const { value: s1, end: e1 } = readString(buf, off)
    expect(s1).toBe('lib:a')
    expect(buf[e1]).toBe(0) // kind: source
    const { value: src1, end: e2 } = readString(buf, e1 + 1)
    expect(src1).toBe('export const a = 1')
    const { value: s2, end: e3 } = readString(buf, e2)
    expect(s2).toBe('lib:b')
    expect(buf[e3]).toBe(0) // kind: source
    const { value: src2, end: e4 } = readString(buf, e3 + 1)
    expect(src2).toBe('export const b = 2')
    expect(buf[e4]).toBe(0) // call: absent
    expect(e4 + 1).toBe(buf.byteLength)
  })

  test('encodePrecompilePayload carries import declarations; encodePrefixRunPayload carries rebind locations', () => {
    const imports = [{ specifier: 'lib:zod', source: 'export const z = {}' }] as const
    const { payload: pre } = encodePrecompilePayload({ requestId: 1, id: 'p', code: 'x', imports })
    expect(pre.toString('utf8')).toContain('lib:zod')

    const argsBlob = serializeValue([])
    const pref = encodePrefixRunPayload({
      runId: 1,
      prefixId: 'p',
      hash: Buffer.alloc(16),
      importRebinds: [{ specifier: 'tools:search', path: ['a.b', 'inner'] }],
      call: { exportPath: 'f', argsBlob },
    })
    // Tail: u32 count, String specifier, List<String> path, then the call.
    const u32be = (n: number): Buffer => {
      const b = Buffer.alloc(4)
      b.writeUInt32BE(n)
      return b
    }
    const str = (v: string): Buffer => Buffer.concat([u32be(Buffer.byteLength(v)), Buffer.from(v)])
    const tail = Buffer.concat([u32be(1), str('tools:search'), u32be(2), str('a.b'), str('inner'), str('f'), u32be(argsBlob.byteLength), argsBlob])
    expect(pref.subarray(pref.byteLength - tail.byteLength).equals(tail)).toBe(true)
  })

  test('imports field defaults to empty list when omitted', () => {
    const buf = encodeRunPayload({ runId: 1, code: 'x' })
    // Last 4 bytes should be u32(0) (imports count).
    expect(readU32BE(buf, buf.byteLength - 4)).toBe(0)
  })
})

// ── BridgeResponse error payloads ────────────────────────────────────────────

describe('bridgeErrorPayloadFromUnknown', () => {
  test('preserves the real error name and message', () => {
    const payload = bridgeErrorPayloadFromUnknown(new TypeError('bad input'))
    expect(payload.name).toBe('TypeError')
    expect(payload.message).toBe('bad input')
    expect(payload.encodedFields).toBeUndefined()
  })

  test('collects own-enumerable props as fields, dropping non-serializable ones', () => {
    const err = Object.assign(new Error('x'), {
      code: 'E_FOO',
      attempt: 2,
      onRetry: () => {}, // function — dropped
    })
    const payload = bridgeErrorPayloadFromUnknown(err)
    expect(payload.name).toBe('Error')
    expect(payload.encodedFields).toBeDefined()
    expect(deserializeValue(payload.encodedFields!)).toEqual({ code: 'E_FOO', attempt: 2 })
  })

  test('never carries name/message/stack inside fields', () => {
    const err = new Error('x')
    Object.defineProperty(err, 'stack', { value: 'secret host stack', enumerable: true })
    const payload = bridgeErrorPayloadFromUnknown(err)
    expect(payload.encodedFields).toBeUndefined()
  })

  test('thrown primitives become a generic Error payload', () => {
    expect(bridgeErrorPayloadFromUnknown('boom')).toEqual({ name: 'Error', message: 'boom' })
    expect(bridgeErrorPayloadFromUnknown(42)).toEqual({ name: 'Error', message: '42' })
  })

  test('throwing getters are dropped without failing the payload', () => {
    const err = new Error('x')
    Object.defineProperty(err, 'evil', {
      enumerable: true,
      get() {
        throw new Error('gotcha')
      },
    })
    const payload = bridgeErrorPayloadFromUnknown(err)
    expect(payload.message).toBe('x')
    expect(payload.encodedFields).toBeUndefined()
  })
})

describe('encodeBridgeResponsePayload error layout', () => {
  test('writes code, name, message, absent stack, and fields per §5.4', () => {
    const encodedFields = serializeValue({ code: 'E_FOO' })
    const buf = encodeBridgeResponsePayload(3, 7, false, undefined, {
      name: 'WorkflowTimeout',
      message: 'took too long',
      encodedFields,
    })
    let off = 0
    expect(readU32BE(buf, off)).toBe(3) // runId — echoed for demux routing
    off += 4
    expect(readU32BE(buf, off)).toBe(7) // callId
    off += 4
    expect(buf[off]).toBe(0) // ok = false
    off += 1
    const { value: code, end: e1 } = readString(buf, off)
    expect(code).toBe('ERR_HOST_BRIDGE')
    const { value: name, end: e2 } = readString(buf, e1)
    expect(name).toBe('WorkflowTimeout')
    const { value: message, end: e3 } = readString(buf, e2)
    expect(message).toBe('took too long')
    expect(buf[e3]).toBe(0) // stack: always absent host → sandbox
    expect(buf[e3 + 1]).toBe(1) // fields present
    // Value slot: u32 byteLength + blob.
    const fieldsLength = readU32BE(buf, e3 + 2)
    const fieldsBlob = buf.subarray(e3 + 6, e3 + 6 + fieldsLength)
    expect(deserializeValue(fieldsBlob)).toEqual({ code: 'E_FOO' })
  })

  test('omits fields when the error has none', () => {
    const buf = encodeBridgeResponsePayload(3, 1, false, undefined, {
      name: 'Error',
      message: 'plain failure',
    })
    expect(buf[buf.byteLength - 1]).toBe(0) // fields absent is the last byte
  })
})
