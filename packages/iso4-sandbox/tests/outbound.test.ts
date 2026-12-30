import { Buffer } from 'node:buffer'
import type { Socket } from 'node:net'
import process from 'node:process'
import { describe, expect, onTestFinished, test, vi } from 'vitest'
import { DEFAULT_MAX_FRAME_LENGTH, PIECE_DATA_BYTES, PIECE_MAX_FRAME, TsToRustMessageTypes, encodeTsToRustFrame } from '../src/ipc'
import { Outbound, RunLane } from '../src/outbound'

const { BridgeResponse, Piece, Precompile, Run } = TsToRustMessageTypes
const MiB = 1024 * 1024

/**
 * A socket that keeps what it is given: the order and sizes of the frames, not
 * the payloads, which are all zero here (`client.test.ts` checks real ones).
 * It holds each write until {@link finish}, or takes everything at once when it
 * is `quick`.
 */
class FakeSocket {
  writable = true
  writableLength = 0
  readonly frames: { type: number, runId: number, left: number, length: number }[] = []
  private readonly quick: boolean
  private readonly held: { length: number, done: (error?: Error) => void }[] = []
  private head: Buffer | undefined

  constructor(quick: boolean) {
    this.quick = quick
  }

  cork(): void {}
  uncork(): void {}

  write(bytes: Uint8Array, done?: (error?: Error) => void): boolean {
    if (done === undefined) {
      this.head = Buffer.from(bytes)
      return true
    }
    const start = this.head ?? Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength)
    const length = bytes.byteLength + (this.head?.byteLength ?? 0)
    this.head = undefined
    const type = start[4]!
    this.frames.push({ type, runId: start.readUInt32BE(5), left: type === Piece ? start.readUInt32BE(9) : -1, length })
    if (!this.writable) {
      process.nextTick(done, new Error('the socket is dead'))
    } else if (this.quick) {
      process.nextTick(done)
    } else {
      this.writableLength += length
      this.held.push({ length, done })
    }
    return true
  }

  /**
   * End the oldest write.
   * @param error
   */
  finish(error?: Error): void {
    const { length, done } = this.held.shift()!
    this.writableLength = Math.max(0, this.writableLength - length)
    done(error)
  }

  /**
   * How many pieces a run has sent, an empty one not counted.
   * @param runId
   */
  pieces(runId: number): number {
    return this.frames.filter((f) => f.type === Piece && f.runId === runId && f.left > 0).length
  }
}

function open(quick: boolean): { socket: FakeSocket, outbound: Outbound, lane: (runId: number) => RunLane, turn: () => unknown } {
  const socket = new FakeSocket(quick)
  const outbound = new Outbound(socket as unknown as Socket, (error) => error, () => {})
  onTestFinished(() => outbound.close(new Error('the test is over')))
  return {
    socket,
    outbound,
    lane: (runId) => new RunLane(outbound, runId),
    turn: () => (outbound as unknown as { nextTurn: unknown }).nextTurn,
  }
}

/**
 * The payload of a message of `bytes` bytes with its type.
 * @param bytes
 */
function message(bytes: number): Uint8Array {
  return new Uint8Array(bytes - 1)
}

/**
 * The payload of a message that takes exactly `n` pieces.
 * @param n
 */
function pieces(n: number): Uint8Array {
  return message(n * PIECE_DATA_BYTES)
}

async function callbacks(): Promise<void> {
  for (let i = 0; i < 3; i++) {
    await new Promise<void>((resolve) => {
      process.nextTick(resolve)
    })
  }
}

async function eventLoopTurn(): Promise<void> {
  await new Promise((resolve) => {
    setImmediate(resolve)
  })
}

describe('Outbound', () => {
  test('four pieces go out per turn of the event loop, also when the socket takes them at once', async () => {
    const { socket, lane, turn } = open(true)
    const sent = lane(1).send(Run, pieces(10))
    expect(socket.pieces(1)).toBe(4)
    await callbacks()
    expect(socket.pieces(1)).toBe(4)
    await eventLoopTurn()
    expect(socket.pieces(1)).toBe(8)
    await eventLoopTurn()
    expect(socket.pieces(1)).toBe(10)
    await sent
    expect(turn()).toBeUndefined()
  })

  test('a message that ends with its turn asks for no other', async () => {
    const { socket, lane, turn } = open(true)
    const sent = lane(1).send(Run, pieces(4))
    expect(socket.pieces(1)).toBe(4)
    expect(turn()).toBeUndefined()
    await sent
  })

  test('a dead socket is tried once per send, and its error fails what waits', async () => {
    const { socket, lane, turn } = open(true)
    socket.writable = false
    const sent = [lane(1).send(Run, pieces(10)), lane(2).send(Run, pieces(10))]
    // One try for each send(), both with the message that is first in line.
    expect(socket.frames.map((f) => f.runId)).toEqual([1, 1])
    for (const result of await Promise.allSettled(sent))
      expect(result).toMatchObject({ status: 'rejected', reason: { message: 'the socket is dead' } })
    expect(turn()).toBeUndefined()
  })

  test('close() fails what waits and asks for no other turn', async () => {
    const { outbound, socket, lane, turn } = open(true)
    const sent = lane(1).send(Run, pieces(10))
    sent.catch(() => {})
    expect(turn()).toBeDefined()
    outbound.close(new Error('over'))
    expect(turn()).toBeUndefined()
    await expect(sent).rejects.toThrow('over')
    await eventLoopTurn()
    expect(socket.pieces(1)).toBe(4)
  })

  test('dropping the only message asks for no other turn, and the next one gets four pieces per turn', async () => {
    const { socket, lane, turn } = open(true)
    const first = lane(1)
    first.send(Run, pieces(20)).catch(() => {})
    expect(turn()).toBeDefined()
    first.drop()
    expect(turn()).toBeUndefined()
    lane(2).send(Run, pieces(20)).catch(() => {})
    expect(socket.pieces(2)).toBe(4)
    await eventLoopTurn()
    expect(socket.pieces(1)).toBe(4)
    expect(socket.pieces(2)).toBe(8)
  })

  test('dropping a message that waits for room leaves the turns of the others', async () => {
    const { socket, lane } = open(true)
    const sent = lane(1).send(Run, pieces(10))
    const waits = lane(2)
    waits.send(Run, message(DEFAULT_MAX_FRAME_LENGTH)).catch(() => {})
    await callbacks()
    expect(socket.pieces(2)).toBe(0)
    waits.drop()
    for (let i = 0; i < 2; i++)
      await eventLoopTurn()
    expect(socket.pieces(1)).toBe(10)
    await sent
  })

  test('a socket that has just emptied gets the next piece at once when a message is dropped or a frame has to wait', () => {
    for (const what of ['dropped', 'waits']) {
      const { outbound, socket, lane } = open(false)
      lane(1).send(Run, pieces(10)).catch(() => {})
      const other = lane(2)
      other.send(Run, message(DEFAULT_MAX_FRAME_LENGTH)).catch(() => {})
      expect(socket.pieces(1)).toBe(1)
      // Its bytes are out; it has yet to call back.
      socket.writableLength = 0
      if (what === 'dropped')
        other.drop()
      else
        outbound.writeLarge(encodeTsToRustFrame(Precompile, message(MiB))).catch(() => {})
      expect(socket.pieces(1), what).toBe(2)
    }
  })

  test.each(['message', 'frame'])('a long frame that fits waits behind a %s that waits for room, but not behind begun ones', (what) => {
    const { outbound, socket, lane } = open(false)
    lane(1).send(Run, message(40 * MiB)).catch(() => {})
    outbound.writeLarge(encodeTsToRustFrame(Precompile, message(MiB))).catch(() => {})
    expect(socket.frames.map((f) => f.type)).toEqual([Piece, Precompile])

    if (what === 'message')
      lane(2).send(Run, message(30 * MiB)).catch(() => {})
    else
      outbound.writeLarge(encodeTsToRustFrame(Precompile, message(30 * MiB))).catch(() => {})
    outbound.writeLarge(encodeTsToRustFrame(Precompile, message(MiB))).catch(() => {})
    expect(socket.frames).toHaveLength(2)
    // One no longer than a piece never waits.
    outbound.writeLarge(encodeTsToRustFrame(Precompile, message(PIECE_MAX_FRAME))).catch(() => {})
    expect(socket.frames).toHaveLength(3)
  })

  test('the longest frame never waits beside short messages alone, however many the socket still holds', () => {
    const { outbound, socket, lane } = open(false)
    for (let runId = 1; runId <= 200; runId++)
      lane(runId).send(Run, message(PIECE_MAX_FRAME)).catch(() => {})
    outbound.writeLarge(encodeTsToRustFrame(Precompile, message(DEFAULT_MAX_FRAME_LENGTH))).catch(() => {})
    expect(socket.frames).toHaveLength(201)
    expect(socket.frames.at(-1)!.type).toBe(Precompile)
  })

  test('a frame that waits goes out as soon as it exactly fits', () => {
    const { outbound, socket, lane } = open(false)
    lane(1).send(Run, pieces(6)).catch(() => {})
    const other = lane(2)
    other.send(Run, pieces(6)).catch(() => {})
    outbound.writeLarge(encodeTsToRustFrame(Precompile, message(DEFAULT_MAX_FRAME_LENGTH - 6 * PIECE_DATA_BYTES))).catch(() => {})
    socket.finish()
    socket.finish()
    expect(socket.pieces(2)).toBe(1)
    other.drop()
    while (socket.pieces(1) < 6)
      socket.finish()
    const order = socket.frames.map((f) => f.type === Piece ? f.runId : 'frame')
    // The empty piece gives the room back, and the next one out is the frame.
    expect(order).toEqual([1, 1, 2, 2, 'frame', 1, 1, 1, 1])
  })

  test('a long message goes on beside frames that never let the socket empty, one piece at a time', async () => {
    const { outbound, socket, lane } = open(false)
    const small = (): void => {
      outbound.write(encodeTsToRustFrame(Run, message(100))).catch(() => {})
    }
    small()
    small()
    const sent = lane(1).send(Run, pieces(10))
    for (let written = 0; written < 100; written++) {
      const before = socket.pieces(1)
      small()
      socket.finish()
      expect(socket.writableLength).toBeGreaterThan(0)
      expect(socket.pieces(1) - before).toBeLessThanOrEqual(1)
    }
    expect(socket.pieces(1)).toBe(10)
    await sent
  })

  test('no second piece goes out while the socket buffers one', () => {
    const { outbound, socket, lane } = open(false)
    outbound.write(encodeTsToRustFrame(Run, message(100))).catch(() => {})
    lane(1).send(Run, pieces(10)).catch(() => {})
    lane(2).send(Run, pieces(10)).catch(() => {})
    socket.finish()
    expect(socket.frames.filter((f) => f.type === Piece)).toHaveLength(1)
    socket.finish()
    expect(socket.frames.filter((f) => f.type === Piece)).toHaveLength(2)
  })

  test('writesDone counts each write once', async () => {
    const quick = open(true)
    const sent = quick.outbound.write(encodeTsToRustFrame(Run, message(10)))
    expect(quick.outbound.writesDone).toBe(1)
    await sent
    expect(quick.outbound.writesDone).toBe(1)

    const slow = open(false)
    slow.outbound.write(encodeTsToRustFrame(Run, message(10))).catch(() => {})
    expect(slow.outbound.writesDone).toBe(0)
    slow.socket.finish()
    expect(slow.outbound.writesDone).toBe(1)
  })
})

describe('RunLane', () => {
  describe('requestLost after a failed write', () => {
    const lost = new Error('lost')
    const frame = encodeTsToRustFrame(Run, message(100))

    test('a long request behind buffered frames, cut before its last piece', async () => {
      const { outbound, socket, lane } = open(false)
      outbound.write(frame).catch(() => {})
      const run = lane(1)
      const sent = run.send(Run, pieces(10))
      for (let i = 0; i < 4; i++)
        socket.finish()
      expect(socket.pieces(1)).toBeGreaterThan(2)
      socket.finish(lost)
      await expect(sent).rejects.toBe(lost)
      expect(run.requestLost).toBe(true)
    })

    test.each([
      ['alone', false, true],
      ['behind another frame', true, false],
    ])('a long request whose last piece went out %s', async (_how, behind, expected) => {
      const { outbound, socket, lane } = open(false)
      const run = lane(1)
      const sent = run.send(Run, pieces(2))
      if (behind)
        outbound.write(frame).catch(() => {})
      socket.finish()
      expect(socket.pieces(1)).toBe(2)
      if (behind)
        socket.finish()
      socket.finish(lost)
      await expect(sent).rejects.toBe(lost)
      expect(run.requestLost).toBe(expected)
    })

    test.each([
      ['its own write, though the one before called back only after it', true, 1, true],
      ['the write before it', false, 0, true],
      ['its own write, in a batch with others', false, 1, false],
    ])('a short request, by %s', async (_how, empty, before, expected) => {
      const { outbound, socket, lane } = open(false)
      outbound.write(frame).catch(() => {})
      if (empty)
        socket.writableLength = 0
      const run = lane(1)
      const sent = run.send(Run, message(100))
      for (let i = 0; i < before; i++)
        socket.finish()
      socket.finish(lost)
      if (before === 0)
        socket.finish(lost)
      await expect(sent).rejects.toBe(lost)
      expect(run.requestLost).toBe(expected)
    })
  })

  test('a message one byte over the frame limit throws and sends nothing', () => {
    const { socket, lane } = open(true)
    expect(() => lane(1).send(Run, message(DEFAULT_MAX_FRAME_LENGTH + 1))).toThrow('frame length 67108865 exceeds')
    expect(socket.frames).toEqual([])
  })

  test('messages behind a long one keep their order, and the lane is taken up once', async () => {
    const { outbound, socket, lane } = open(true)
    const enqueue = vi.spyOn(outbound, 'enqueue')
    const run = lane(1)
    const sent = [run.send(BridgeResponse, pieces(6)), run.send(BridgeResponse, message(10)), run.send(BridgeResponse, pieces(2)), run.send(BridgeResponse, message(10))]
    expect(enqueue).toHaveBeenCalledTimes(1)
    await Promise.all(sent)
    expect(socket.frames.map((f) => f.type)).toEqual([...Array.from({ length: 6 }, () => Piece), BridgeResponse, Piece, Piece, BridgeResponse])
  })

  test('after drop() short messages still go out unless one was dropped', async () => {
    const { socket, lane } = open(true)
    const nothingDropped = lane(1)
    nothingDropped.drop()
    await nothingDropped.send(BridgeResponse, message(10))
    expect(socket.frames).toHaveLength(1)

    const dropped = lane(2)
    dropped.send(BridgeResponse, pieces(10)).catch(() => {})
    dropped.drop()
    const { length } = socket.frames
    await dropped.send(BridgeResponse, message(10))
    expect(socket.frames).toHaveLength(length)
  })

  test('after end() nothing is sent, but a message begun is taken back and gives up its room', async () => {
    const { socket, lane } = open(true)
    const run = lane(1)
    const half = run.send(BridgeResponse, pieces(10))
    run.end()
    await half
    expect(socket.frames.at(-1)).toMatchObject({ type: Piece, runId: 1, left: 0 })
    const { length } = socket.frames
    await run.send(BridgeResponse, message(10))
    await run.send(BridgeResponse, pieces(2))
    expect(socket.frames).toHaveLength(length)

    const nothingBegun = lane(3)
    nothingBegun.end()
    await nothingBegun.send(BridgeResponse, message(10))
    expect(socket.frames).toHaveLength(length)

    lane(2).send(Run, message(DEFAULT_MAX_FRAME_LENGTH)).catch(() => {})
    expect(socket.pieces(2)).toBeGreaterThan(0)
  })
})
