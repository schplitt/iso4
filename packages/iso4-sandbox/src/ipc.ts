import { Buffer } from 'node:buffer'
import { createHash } from 'node:crypto'
import { version as packageVersion } from '../package.json' with { type: 'json' }
import { deserializeValue, serializeValue } from './v8-codec.js'
import { DESCRIPTOR_TOKEN_LEN, restamp } from './web-codec.js'
import type {
  BridgeCallEntry,
  BridgeCallFailureReason,
  CallResult,
  ResourceLimits,
  ResetCause,
  RunError,
  RunErrorCode,
  RunResult,
  SandboxExports,
} from './types.js'

/**
 * The heap block the wire carries on `Run` and `Precompile` (a prefix's cap
 * is set at prepare; `PrefixRun` carries none).
 *
 * `memoryMb` is the advertised cap (the runtime's soft line);
 * `hardMemoryMb` overrides the terminating line, and when it is absent the
 * runtime derives that line from `memoryMb` plus its headroom band.
 */
export interface WireHeapLimits {
  memoryMb?: number
  hardMemoryMb?: number
}

/**
 * This package's npm version; the runtime must carry the same one.
 */
export const VERSION: string = packageVersion

export const DEFAULT_MAX_FRAME_LENGTH: number = 64 * 1024 * 1024

/**
 * The longest `length` field (type + payload) a run message is sent whole
 * with; a longer one travels as `Piece` frames, themselves no longer than this.
 */
export const PIECE_MAX_FRAME: number = 64 * 1024
/**
 * Message bytes in every piece but the last: the frame minus its type byte,
 * run id and `left`.
 */
export const PIECE_DATA_BYTES: number = PIECE_MAX_FRAME - 9

export const TsToRustMessageTypes = {
  Authenticate: 0x01,
  Run: 0x02,
  Precompile: 0x03,
  PrefixRun: 0x04,
  DisposePrefix: 0x05,
  BridgeResponse: 0x06,
  Terminate: 0x07,
  /**
   * Request a capacity/usage snapshot. Empty payload; answered with a
   * `StatsResult` frame.
   */
  Stats: 0x08,
  /**
   * One chunk of a streamed host-type body — only inside the granted credit
   * window.
   */
  StreamChunk: 0x09,
  /**
   * End of a streamed body: clean EOF or a source failure.
   */
  StreamEnd: 0x0A,
  /**
   * Credit grant for an OUTBOUND (sandbox → host) streamed body: the
   * consumer read bytes, the runtime may send that many more (§5.5).
   */
  StreamPull: 0x0B,
  /**
   * The host dropped an outbound streamed body (consumer cancel, dispose);
   * the runtime cancels the guest source.
   */
  StreamCancel: 0x0C,
  /**
   * Orderly close: the host is done with this connection. Empty payload.
   */
  Close: 0x0D,
  /**
   * Ask for the stored prefixes; supervisor role only. Node never sends it.
   */
  ListPrefixes: 0x0E,
  /**
   * One piece of a longer run message. Payload: `u32 runId, u32 left`, then
   * data. Without data it drops the message.
   */
  Piece: 0x12,
} as const

export type TsToRustMessageType
  = (typeof TsToRustMessageTypes)[keyof typeof TsToRustMessageTypes]

export const RustToTsMessageTypes = {
  BridgeCall: 0x01,
  Result: 0x02,
  PrecompileResult: 0x03,
  Log: 0x04,
  /**
   * Handshake acknowledgement — the first frame the runtime sends on a new
   * connection, answering `Authenticate`.
   */
  Hello: 0x05,
  /**
   * Capacity/usage snapshot answering a `Stats` request.
   */
  StatsResult: 0x06,
  /**
   * Final frame of a run whose Result reported pending background work:
   * carries the `waitUntil` epilogue outcome and frees the run's
   * connection slot.
   */
  RunComplete: 0x07,
  /**
   * Streaming-body credit grant: the sandbox consumed bytes, the host may
   * have that many more in flight.
   */
  StreamPull: 0x08,
  /**
   * The sandbox cancelled a streamed body; stop pumping, release the source.
   */
  StreamCancel: 0x09,
  /**
   * One chunk of an OUTBOUND (sandbox → host) streamed body, inside the
   * host-granted credit window (§5.5).
   */
  StreamChunk: 0x0A,
  /**
   * End of an outbound streamed body: clean EOF, or a guest source failure
   * whose message the pending consumer read rejects with.
   */
  StreamEnd: 0x0B,
  /**
   * Answer to a `DisposePrefix`: the prefix is dropped. Payload: `u32 requestId`.
   */
  DisposePrefixResult: 0x0C,
  /**
   * Answer to a `ListPrefixes`. Node never receives it.
   */
  ListPrefixesResult: 0x0D,
  /**
   * The next thing the runtime does for this run is execute sandbox code.
   * Payload: `u32 runId`. A run that ends without one never executed any.
   */
  Started: 0x10,
  /**
   * One piece of a longer run message. Payload: `u32 runId, u32 left`, then
   * data. {@link FrameReader} joins them, so the frame router never sees one.
   */
  Piece: 0x11,
  /**
   * How many runs this sandbox may have in flight, sent unasked. Payload:
   * `u32 limit, u8 shared`.
   */
  SlotLimit: 0x12,
} as const

export type RustToTsMessageType
  = (typeof RustToTsMessageTypes)[keyof typeof RustToTsMessageTypes]

export interface Frame {
  messageType: number
  payload: Uint8Array
}

export interface TypedFrame<MessageType extends number> {
  messageType: MessageType
  payload: Uint8Array
}

export type TsToRustFrame = TypedFrame<TsToRustMessageType>
export type RustToTsFrame = TypedFrame<RustToTsMessageType>

/**
 * Who `Authenticate` says is connecting. Node always sends `Node`.
 */
export const PeerRole = {
  Node: 0,
  Supervisor: 1,
} as const

export interface AuthenticatePayload {
  /**
   * The package version; first in the payload, and that never moves.
   */
  version: string
  /**
   * 0 node, 1 supervisor (skips the runtime's probe comparison).
   */
  role: number
  /**
   * V8 serialization probe — a serialized `null`, whose second byte is the
   * format version this Node writes. The runtime hard-fails the connection
   * when it cannot read that version (see `HelloPayload`).
   */
  probe: Uint8Array
  /**
   * Random per-sandbox descriptor token, exactly 16 bytes
   * (`docs/protocol.md` §5.1). Host-emitted host-type descriptors are stamped
   * with the brand key derived from it (`web-codec.ts`), and the runtime
   * rehydrates only stamped descriptors. Every connection of one sandbox
   * sends the same token.
   */
  descriptorToken: Uint8Array
  /**
   * The sandbox's member number, exactly {@link MEMBER_LEN} bytes: the runtime
   * keeps prefixes per number, as long as one connection with it is open.
   * Node always sends one, a supervisor never.
   */
  member: Uint8Array | undefined
  /**
   * `maxConcurrentRuns` was set by hand: the sandbox takes no part in the
   * split of the running places. Sent with a member number only.
   * @default false
   */
  pinned?: boolean
}

/**
 * Exact byte length of {@link AuthenticatePayload.member}.
 */
export const MEMBER_LEN = 16

/**
 * Handshake status the runtime reports on its `Hello` frame.
 */
export const HelloStatus = {
  Ok: 0,
  VersionMismatch: 1,
  V8FormatMismatch: 2,
  StaleIncarnation: 3,
} as const

export type HelloStatusCode = (typeof HelloStatus)[keyof typeof HelloStatus]

export interface HelloPayload {
  status: number
  /**
   * The runtime's version; right behind `status`, and that never moves.
   */
  version: string
  /**
   * The child's `--id`. Decoded, not used yet.
   */
  childId: bigint
  /**
   * The child's `--kind`: 0 none, 1 prefix, 2 oneoff, 3 quarantine.
   */
  kind: number
  /**
   * The child's `--key`; absent for a keyless child.
   */
  key?: string
  /**
   * The runtime's own V8 serialization probe (a serialized `null`). The client
   * deserializes it to prove the runtime's format version is readable here.
   */
  probe: Uint8Array
  /**
   * Human-readable detail for a non-zero status; empty when `status = 0`.
   */
  message: string
}

/**
 * The runtime's messages that travel in pieces when they are long.
 */
const PIECED_RUST_TO_TS: ReadonlySet<number> = new Set([
  RustToTsMessageTypes.BridgeCall,
  RustToTsMessageTypes.Result,
  RustToTsMessageTypes.RunComplete,
  RustToTsMessageTypes.StreamEnd,
  RustToTsMessageTypes.StreamCancel,
])

/**
 * Every message of the runtime that belongs to a run; each leads with the run id.
 */
const RUN_MESSAGES: ReadonlySet<number> = new Set([
  ...PIECED_RUST_TO_TS,
  RustToTsMessageTypes.Started,
  RustToTsMessageTypes.StreamPull,
  RustToTsMessageTypes.StreamChunk,
])

/**
 * A message whose pieces are still arriving.
 */
interface PiecedMessage {
  total: number
  left: number
  /**
   * Views of the socket's chunks, joined once the last piece is there.
   */
  parts: Buffer[]
}

interface PendingRead {
  resolve: (frame: Frame) => void
  reject: (error: Error) => void
}

export class FrameReader {
  /**
   * Chunks exactly as the socket delivered them, oldest first, never merged
   * on arrival.
   *
   * The obvious alternative — one accumulation buffer, each chunk appended
   * with `Buffer.concat` — copies everything received so far on every chunk,
   * so the total copying grows with the square of the frame size rather than
   * linearly with it. A result at the default 16 MiB export cap arrives in
   * roughly 250 socket reads and would cost some 2 GiB of copying to receive,
   * all of it synchronous on the event loop, stalling the whole host and not
   * merely the run that asked for it. The size is chosen by sandbox code, so
   * that is untrusted input deciding how much work the host does.
   *
   * Held as a list instead, each byte is copied at most once, when a complete
   * frame is handed out — and not even then when the frame sits inside a
   * single chunk, which is every small frame.
   */
  private chunks: Buffer[] = []
  /**
   * Total bytes across {@link chunks}; kept in step rather than recomputed.
   */
  private buffered = 0
  private readonly pendingReads: PendingRead[] = []
  private closedError: Error | null = null
  /**
   * Messages arriving in pieces, by run id, and the sum of their totals.
   */
  private readonly pieced = new Map<number, PiecedMessage>()
  private piecedTotal = 0
  /**
   * Whole frames that were buffered when the reader closed, not yet read.
   */
  private readonly rest: Frame[] = []
  /**
   * A connection's first frame is the handshake: even a `Piece` is handed out as it is.
   */
  private atFirstFrame = true

  push(chunk: Uint8Array): void {
    if (this.closedError !== null) {
      return
    }

    if (chunk.byteLength > 0) {
      // A view, not a copy. Keeping an empty chunk out of the list lets the
      // readers below assume a non-empty head.
      this.chunks.push(Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength))
      this.buffered += chunk.byteLength
    }
    // `push` is called straight from the socket's 'data' listener, so a throw
    // from the drain below would land on the event loop as an uncaughtException
    // and take the host process down. Route it through `close` instead: pending
    // and future reads reject with it, which is how every other read failure on
    // this connection already surfaces.
    try {
      this.flushPendingReads()
    } catch (error) {
      this.close(error instanceof Error ? error : new Error(String(error)))
    }
  }

  readFrame(): Promise<Frame> {
    const frame = this.tryReadFrame()
    if (frame !== null) {
      return Promise.resolve(frame)
    }

    if (this.closedError !== null) {
      const next = this.rest.shift()
      return next === undefined ? Promise.reject(this.closedError) : Promise.resolve(next)
    }

    return new Promise((resolve, reject) => {
      this.pendingReads.push({ resolve, reject })
    })
  }

  async readRustToTsFrame(): Promise<RustToTsFrame> {
    const frame = await this.readFrame()
    return {
      messageType: parseRustToTsMessageType(frame.messageType),
      payload: frame.payload,
    }
  }

  async * [Symbol.asyncIterator](): AsyncGenerator<RustToTsFrame> {
    for (;;) {
      yield await this.readRustToTsFrame()
    }
  }

  close(error: Error = new Error('frame reader closed')): void {
    if (this.closedError !== null) {
      return
    }

    this.closedError = error
    // Deliver whatever whole frames are already buffered, but never let a throw
    // from that drain escape: the bad length prefix that brought us here is
    // still at the head of the buffer, so `tryReadFrame` throws again, and the
    // rejection loop below would be skipped — leaving the pending read forever
    // unsettled (the run hangs, the pool slot leaks). `close` must also stay
    // non-throwing for its callers, which include the socket event handlers.
    try {
      this.flushPendingReads()
    } catch {
      // Nothing to do: every pending read is settled with `error` below.
    }

    while (this.pendingReads.length > 0) {
      this.pendingReads.shift()?.reject(error)
    }

    // No more bytes come: keep the whole frames for later reads, free the rest.
    try {
      for (let frame = this.tryReadFrame(); frame !== null; frame = this.tryReadFrame())
        this.rest.push(frame)
    } catch (unreadable) {
      this.closedError = unreadable as Error
    }
    this.chunks = []
    this.buffered = 0
    this.pieced.clear()
    this.piecedTotal = 0
  }

  private flushPendingReads(): void {
    while (this.pendingReads.length > 0) {
      const frame = this.tryReadFrame()
      if (frame === null) {
        break
      }

      this.pendingReads.shift()?.resolve(frame)
    }
  }

  private tryReadFrame(): Frame | null {
    for (;;) {
      const length = this.wholeFrameLength()
      if (length === null) {
        return null
      }
      if (this.atFirstFrame || this.peekType() !== RustToTsMessageTypes.Piece) {
        this.atFirstFrame = false
        const frame = decodeFrame(this.take(4 + length))
        if (this.pieced.size > 0)
          this.assertInOrder(frame)
        return frame
      }
      const message = this.takePiece(length - 1)
      if (message !== null) {
        return message
      }
    }
  }

  /**
   * The `length` of the frame at the head of the buffer, once all of it is there.
   */
  private wholeFrameLength(): number | null {
    if (this.buffered < 4) {
      return null
    }

    const length = this.peekLength()
    if (length === 0) {
      const error = new Error('frame length cannot be zero')
      this.close(error)
      throw error
    }
    if (length > DEFAULT_MAX_FRAME_LENGTH) {
      const error = new Error(
        `frame length ${length} exceeds max frame length ${DEFAULT_MAX_FRAME_LENGTH}`,
      )
      this.close(error)
      throw error
    }
    return this.buffered < 4 + length ? null : length
  }

  /**
   * Take the `Piece` frame at the head of the buffer. Returns the message it
   * completes, if it does.
   * @param payloadLength
   */
  private takePiece(payloadLength: number): Frame | null {
    if (payloadLength < 8) {
      throw this.corruptPiece(`piece payload is ${payloadLength} bytes, expected at least 8`)
    }
    const head = this.take(13)
    const runId = head.readUInt32BE(5)
    const left = head.readUInt32BE(9)
    let size = payloadLength - 8
    let message = this.pieced.get(runId)
    if (message !== undefined && left !== message.left) {
      throw this.corruptPiece(`piece for run ${runId} says ${left} bytes are left, expected ${message.left}`)
    }
    if (size === 0 || size !== Math.min(left, PIECE_DATA_BYTES)) {
      throw this.corruptPiece(`piece for run ${runId} carries ${size} bytes with ${left} left`)
    }
    if (message === undefined) {
      if (left <= PIECE_MAX_FRAME || left > DEFAULT_MAX_FRAME_LENGTH) {
        throw this.corruptPiece(`message of ${left} bytes cannot travel in pieces`)
      }
      if (this.piecedTotal + left > DEFAULT_MAX_FRAME_LENGTH) {
        throw this.corruptPiece(`messages in pieces exceed ${DEFAULT_MAX_FRAME_LENGTH} bytes together`)
      }
      const front = this.take(5)
      if (!PIECED_RUST_TO_TS.has(front[0]!)) {
        throw this.corruptPiece(`message type ${formatByte(front[0]!)} cannot travel in pieces`)
      }
      if (front.readUInt32BE(1) !== runId) {
        throw this.corruptPiece(`piece for run ${runId} carries a message of run ${front.readUInt32BE(1)}`)
      }
      message = { total: left, left: left - 5, parts: [front] }
      size -= 5
      this.pieced.set(runId, message)
      this.piecedTotal += left
    }
    this.takeViews(size, message.parts)
    message.left -= size
    if (message.left > 0) {
      return null
    }
    this.pieced.delete(runId)
    this.piecedTotal -= message.total
    const body = Buffer.concat(message.parts, message.total)
    return { messageType: body[0]!, payload: body.subarray(1) }
  }

  /**
   * A run's next message may only come once its message in pieces is complete.
   * @param frame
   */
  private assertInOrder(frame: Frame): void {
    const { messageType, payload } = frame
    if (!RUN_MESSAGES.has(messageType) || payload.byteLength < 4)
      return
    const runId = Buffer.from(payload.buffer, payload.byteOffset, 4).readUInt32BE(0)
    if (this.pieced.has(runId))
      throw this.corruptPiece(`message type ${formatByte(messageType)} for run ${runId} came between the pieces of another`)
  }

  /**
   * Close the reader over a bad piece. Nothing behind it may be read.
   * @param detail
   */
  private corruptPiece(detail: string): Error {
    const error = new Error(detail)
    this.chunks = []
    this.buffered = 0
    this.close(error)
    return error
  }

  /**
   * The type byte of the frame at the head of the buffer, which is all there.
   */
  private peekType(): number {
    let at = 4
    for (const chunk of this.chunks) {
      if (at < chunk.byteLength) {
        return chunk[at]!
      }
      at -= chunk.byteLength
    }
    throw new Error('frame is missing message type')
  }

  /**
   * Remove the first `n` buffered bytes and add them to `into` without copying.
   * @param n
   * @param into
   */
  private takeViews(n: number, into: Buffer[]): void {
    this.buffered -= n
    while (n > 0) {
      const chunk = this.chunks[0]!
      if (chunk.byteLength > n) {
        into.push(chunk.subarray(0, n))
        this.chunks[0] = chunk.subarray(n)
        return
      }
      into.push(chunk)
      this.chunks.shift()
      n -= chunk.byteLength
    }
  }

  /**
   * The frame's `u32` length prefix, which the socket may have split across
   * chunks — a 4-byte field arriving in two reads is rare but perfectly legal,
   * and reading it out of the head chunk alone would silently misread it.
   */
  private peekLength(): number {
    const first = this.chunks[0]
    if (first !== undefined && first.byteLength >= 4) {
      return first.readUInt32BE(0)
    }
    let value = 0
    let seen = 0
    for (const chunk of this.chunks) {
      for (let i = 0; i < chunk.byteLength && seen < 4; i++, seen++) {
        // Multiplication rather than `<< 8`: a shift works on signed 32-bit
        // values, so a length with the top bit set would come out negative.
        value = value * 256 + chunk[i]!
      }
      if (seen === 4) {
        break
      }
    }
    return value
  }

  /**
   * Remove and return the first `n` buffered bytes. The caller has already
   * established that `n` bytes are there.
   * @param n how many bytes to take, frame length prefix included
   */
  private take(n: number): Buffer {
    const first = this.chunks[0]!
    // Whole frame inside one chunk — the common case, and no copy at all.
    if (first.byteLength === n) {
      this.chunks.shift()
      this.buffered -= n
      return first
    }
    if (first.byteLength > n) {
      this.chunks[0] = first.subarray(n)
      this.buffered -= n
      return first.subarray(0, n)
    }

    // Spans chunks: one allocation the size of the frame, each byte copied
    // once into it.
    const out = Buffer.allocUnsafe(n)
    let offset = 0
    while (offset < n) {
      const chunk = this.chunks[0]!
      const needed = n - offset
      if (chunk.byteLength <= needed) {
        chunk.copy(out, offset)
        offset += chunk.byteLength
        this.chunks.shift()
      } else {
        chunk.copy(out, offset, 0, needed)
        this.chunks[0] = chunk.subarray(needed)
        offset = n
      }
    }
    this.buffered -= n
    return out
  }
}

export function assertFrameLength(length: number, maxFrameLength: number = DEFAULT_MAX_FRAME_LENGTH): void {
  if (length > maxFrameLength) {
    throw new Error(
      `frame length ${length} exceeds max frame length ${maxFrameLength}`,
    )
  }
}

/**
 * Everything of a `Piece` frame that comes before its data.
 * @param messageType the direction's `Piece` byte
 * @param runId
 * @param left message bytes still to come, this piece's data included
 * @param dataLength this piece's data
 */
export function encodePieceHead(
  messageType: typeof TsToRustMessageTypes.Piece | typeof RustToTsMessageTypes.Piece,
  runId: number,
  left: number,
  dataLength: number,
): Buffer {
  const head = Buffer.allocUnsafe(13)
  head.writeUInt32BE(9 + dataLength, 0)
  head[4] = messageType
  head.writeUInt32BE(runId, 5)
  head.writeUInt32BE(left, 9)
  return head
}

export function encodeFrame(
  messageType: number,
  payload: Uint8Array,
  maxFrameLength: number = DEFAULT_MAX_FRAME_LENGTH,
): Buffer {
  if (!Number.isInteger(messageType) || messageType < 0 || messageType > 255) {
    throw new Error(`message type must fit in one byte: ${messageType}`)
  }

  const length = payload.byteLength + 1
  assertFrameLength(length, maxFrameLength)

  const frame = Buffer.allocUnsafe(4 + length)
  frame.writeUInt32BE(length, 0)
  frame[4] = messageType
  Buffer.from(payload.buffer, payload.byteOffset, payload.byteLength).copy(
    frame,
    5,
  )
  return frame
}

export function decodeFrame(
  bytes: Uint8Array,
  maxFrameLength: number = DEFAULT_MAX_FRAME_LENGTH,
): Frame {
  if (bytes.byteLength < 4) {
    throw new Error('frame is missing 4-byte length prefix')
  }

  const view = Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength)
  const length = view.readUInt32BE(0)
  if (length === 0) {
    throw new Error('frame length cannot be zero')
  }
  if (length > maxFrameLength) {
    throw new Error(
      `frame length ${length} exceeds max frame length ${maxFrameLength}`,
    )
  }
  if (view.byteLength < 4 + length) {
    throw new Error('frame body is truncated')
  }
  if (view.byteLength > 4 + length) {
    throw new Error('buffer contains trailing bytes after frame')
  }

  const messageType = view[4]
  if (messageType === undefined) {
    throw new Error('frame is missing message type')
  }

  return {
    messageType,
    payload: view.subarray(5),
  }
}

export function encodeTsToRustFrame(
  messageType: TsToRustMessageType,
  payload: Uint8Array,
): Buffer {
  return encodeFrame(messageType, payload)
}

export function encodeRustToTsFrame(
  messageType: RustToTsMessageType,
  payload: Uint8Array,
): Buffer {
  return encodeFrame(messageType, payload)
}

export function decodeTsToRustFrame(bytes: Uint8Array): TsToRustFrame {
  const frame = decodeFrame(bytes)
  return {
    messageType: parseTsToRustMessageType(frame.messageType),
    payload: frame.payload,
  }
}

export function decodeRustToTsFrame(bytes: Uint8Array): RustToTsFrame {
  const frame = decodeFrame(bytes)
  return {
    messageType: parseRustToTsMessageType(frame.messageType),
    payload: frame.payload,
  }
}

/**
 * Encode an `Authenticate` payload per `docs/protocol.md` §5.1:
 * `String version`, `u8 role`, `Optional<u64> incarnation` (always absent), then
 * `u32 probeLength + probe bytes`, then `u32 tokenLength + descriptor token
 * bytes` (exactly 16), then `Optional<16 bytes member, u8 pinned>`.
 * @param auth
 */
export function encodeAuthenticatePayload(
  auth: AuthenticatePayload,
): Buffer {
  if (auth.descriptorToken.byteLength !== DESCRIPTOR_TOKEN_LEN) {
    throw new Error(
      `descriptor token must be exactly ${DESCRIPTOR_TOKEN_LEN} bytes, got ${auth.descriptorToken.byteLength}`,
    )
  }
  if (auth.member !== undefined && auth.member.byteLength !== MEMBER_LEN)
    throw new Error(`member number must be exactly ${MEMBER_LEN} bytes, got ${auth.member.byteLength}`)
  const writer = new PayloadWriter()
    .writeString(auth.version)
    .writeU8(auth.role)
    .writeU8(0) // incarnation: absent
    .writeLengthPrefixedBytes(auth.probe)
    .writeLengthPrefixedBytes(auth.descriptorToken)
  if (auth.member === undefined)
    writer.writeU8(0)
  else
    writer.writeU8(1).writeBytes(auth.member).writeU8(auth.pinned ? 1 : 0)
  return writer.toBuffer()
}

export function decodeAuthenticatePayload(
  payload: Uint8Array,
): AuthenticatePayload {
  const reader = new PayloadReader(payload)
  let version: string
  try {
    version = reader.readString()
  } catch {
    throw new Error('payload too short for Authenticate')
  }
  const truncated = <T>(what: string, read: () => T): T => {
    try {
      return read()
    } catch {
      throw new Error(`Authenticate payload truncated (${what})`)
    }
  }
  const role = truncated('role', () => reader.readU8())
  if (role !== PeerRole.Node && role !== PeerRole.Supervisor) {
    throw new Error(`unknown peer role ${role}`)
  }
  const present = truncated('incarnation', () => reader.readU8())
  if (present !== 0 && present !== 1) {
    throw new Error(`invalid optional presence byte: ${present}`)
  }
  if (present === 1)
    truncated('incarnation', () => reader.skipBytes(8))
  const probeLength = truncated('probe', () => reader.readU32())
  if (reader.remaining < probeLength + 4) {
    throw new Error('Authenticate payload truncated (probe)')
  }
  const probe = reader.readRawBytes(probeLength)
  const tokenLength = reader.readU32()
  if (tokenLength !== DESCRIPTOR_TOKEN_LEN) {
    throw new Error(
      `descriptor token must be exactly ${DESCRIPTOR_TOKEN_LEN} bytes, got ${tokenLength}`,
    )
  }
  const descriptorToken = truncated('descriptor token', () => reader.readRawBytes(tokenLength))
  const memberPresent = truncated('member', () => reader.readU8())
  if (memberPresent !== 0 && memberPresent !== 1) {
    throw new Error(`invalid optional presence byte: ${memberPresent}`)
  }
  const member = memberPresent === 1 ? truncated('member', () => reader.readRawBytes(MEMBER_LEN)) : undefined
  if ((member !== undefined) !== (role === PeerRole.Node)) {
    throw new Error('Authenticate must carry a member number from a node peer only')
  }
  const pinned = member === undefined ? 0 : truncated('pinned', () => reader.readU8())
  if (pinned !== 0 && pinned !== 1) {
    throw new Error(`invalid pinned byte ${pinned}`)
  }
  if (reader.remaining > 0) {
    throw new Error('Authenticate payload has trailing bytes')
  }
  return { version, role, probe, descriptorToken, member, pinned: pinned === 1 }
}

/**
 * Encode a `Hello` payload — the runtime's handshake acknowledgement:
 * `u8 status`, `String version`, `u64 childId`, `u8 kind`,
 * `Optional<String> key`, `u32 probeLength + probe bytes`, `String message`.
 * Exported for tests and for the mock servers in `tests/client.test.ts`; the
 * real encoder lives in the Rust runtime.
 * @param hello
 */
export function encodeHelloPayload(hello: HelloPayload): Buffer {
  const id = Buffer.allocUnsafe(8)
  id.writeBigUInt64BE(hello.childId, 0)
  return new PayloadWriter()
    .writeU8(hello.status)
    .writeString(hello.version)
    .writeBytes(id)
    .writeU8(hello.kind)
    .writeOptionalString(hello.key)
    .writeLengthPrefixedBytes(hello.probe)
    .writeString(hello.message)
    .toBuffer()
}

/**
 * Decode only `status` and `version`, the front of a `Hello` that never
 * moves; past it, a runtime of another version may lay out fields differently.
 * @param payload
 */
export function decodeHelloFront(payload: Uint8Array): { status: number, version: string } {
  const reader = new PayloadReader(payload)
  try {
    return { status: reader.readU8(), version: reader.readString() }
  } catch {
    throw new Error('payload too short for Hello')
  }
}

/**
 * Decode a `Hello` payload; trailing bytes are rejected, as the runtime does
 * for every frame it reads.
 * @param payload
 */
export function decodeHelloPayload(payload: Uint8Array): HelloPayload {
  const reader = new PayloadReader(payload)
  const status = reader.readU8()
  const version = reader.readString()
  const childId = Buffer.from(reader.readRawBytes(8)).readBigUInt64BE(0)
  const kind = reader.readU8()
  const key = reader.readBool() ? reader.readString() : undefined
  const probe = reader.readRawBytes(reader.readU32())
  const message = reader.readString()
  reader.assertDone()
  const hello: HelloPayload = { status, version, childId, kind, probe, message }
  if (key !== undefined)
    hello.key = key
  return hello
}

// ── Payload encoder helpers ───────────────────────────────────────────────
//
// Mirror of the Rust `PayloadReader` primitive encoders in `crates/wire/src/frame.rs`.
// All integers are big-endian per docs/protocol.md §3.

// ── GlobalDef (wire form) ─────────────────────────────────────────────────────

/**
 * Wire-shaped host-global declaration for `Run`/`Precompile`/`PrefixRun`
 * payloads. The runtime installs every global kind natively, so the client
 * sends structured data and generates no sandbox source.
 *
 * - `bridge` — a plain host function; Rust installs a bridge stub under `name`.
 * - `string` — a JS expression Rust evaluates as its own script and sets on
 *   `globalThis[name]`.
 * - `data` — a constant carried as a value blob, materialised natively.
 * - `shim` — a bridge handler (installed as a stub under `handlerName`) plus a
 *   shim expression Rust wraps and sets on `globalThis[name]`.
 *
 * The name of the global is always a plain string here — it reaches the sandbox
 * global object through the V8 API (`object.set`), never through interpolation
 * into an identifier position.
 *
 * `enumerable` defaults to `true` when omitted; the wire always carries an
 * explicit bool.
 */
export type GlobalDefPayload =
  | { kind: 'bridge', name: string, enumerable?: boolean }
  | { kind: 'string', name: string, expr: string, enumerable?: boolean }
  | { kind: 'data', name: string, value: unknown, enumerable?: boolean }
  | { kind: 'shim', name: string, shim: string, handlerName: string, enumerable?: boolean }

/**
 * Wire tag for each `GlobalDefPayload` kind. Mirrors `HostGlobalDef` on the
 * Rust side (`types.rs`).
 */
const GLOBAL_DEF_KIND = {
  bridge: 0,
  string: 1,
  data: 2,
  shim: 3,
} as const

class PayloadWriter {
  readonly parts: Buffer[] = []

  writeU8(n: number): this {
    const b = Buffer.allocUnsafe(1)
    b.writeUInt8(n, 0)
    this.parts.push(b)
    return this
  }

  writeU32(n: number): this {
    const b = Buffer.allocUnsafe(4)
    b.writeUInt32BE(n, 0)
    this.parts.push(b)
    return this
  }

  writeString(s: string): this {
    const encoded = Buffer.from(s, 'utf8')
    this.writeU32(encoded.byteLength)
    this.parts.push(encoded)
    return this
  }

  writeBytes(bytes: Uint8Array): this {
    this.parts.push(Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength))
    return this
  }

  /**
   * Write a value slot: `u32 byteLength` + the V8 serialization blob.
   * The single encoding for every value crossing the boundary — there is no
   * tag byte because there is only one codec (`docs/protocol.md` §4).
   * @param value
   */
  writeValueBlob(value: unknown): this {
    return this.writeLengthPrefixedBytes(serializeValue(value))
  }

  /**
   * Write an already-serialized value slot: `u32 byteLength` + blob bytes.
   * @param blob
   */
  writeLengthPrefixedBytes(blob: Uint8Array): this {
    this.writeU32(blob.byteLength)
    return this.writeBytes(blob)
  }

  writeOptionalString(s: string | undefined): this {
    if (s === undefined) {
      this.writeU8(0)
    } else {
      this.writeU8(1)
      this.writeString(s)
    }
    return this
  }

  writeOptionalU32(n: number | undefined): this {
    if (n === undefined) {
      this.writeU8(0)
    } else {
      this.writeU8(1)
      this.writeU32(n)
    }
    return this
  }

  writeOptionalU64(n: number | undefined): this {
    if (n === undefined)
      return this.writeU8(0)
    const bytes = Buffer.alloc(8)
    bytes.writeBigUInt64BE(BigInt(n))
    return this.writeU8(1).writeBytes(bytes)
  }

  writeGlobalDefs(defs: readonly GlobalDefPayload[]): this {
    // Wire layout per docs/protocol.md §5.2: a length-prefixed list of
    // tagged global definitions. Each entry is `u8 kind, String name,
    // bool enumerable` followed by a kind-specific tail. See
    // `GlobalDefPayload`.
    this.writeU32(defs.length)
    for (const def of defs) {
      this.writeU8(GLOBAL_DEF_KIND[def.kind])
      this.writeString(def.name)
      this.writeU8((def.enumerable ?? true) ? 1 : 0)
      switch (def.kind) {
        case 'bridge':
          break
        case 'string':
          this.writeString(def.expr)
          break
        case 'data':
          this.writeValueBlob(def.value)
          break
        case 'shim':
          this.writeString(def.shim)
          this.writeString(def.handlerName)
          break
      }
    }
    return this
  }

  writeImports(imports: readonly ImportBindingPayload[]): this {
    // Wire layout per docs/protocol.md §5.2 and the Rust parser in `crates/wire/src/frame.rs`:
    //   u32   count
    //   for each: String specifier, u8 kind,
    //     kind 0 (source): String source
    //     kind 1 (host):   u32 exportCount, then per export:
    //                      String name, HostModuleNode
    this.writeU32(imports.length)
    for (const imp of imports) {
      this.writeString(imp.specifier)
      if ('source' in imp) {
        this.writeU8(0)
        this.writeString(imp.source)
      } else {
        this.writeU8(1)
        this.writeU32(imp.module.length)
        for (const [name, node] of imp.module) {
          this.writeString(name)
          this.writeHostModuleNode(node)
        }
      }
    }
    return this
  }

  writeHostModuleNode(node: HostModuleNodePayload): this {
    // u8 tag: 0 = function leaf, 1 = data leaf (value blob), 2 = object.
    switch (node.kind) {
      case 'function':
        this.writeU8(0)
        break
      case 'data':
        this.writeU8(1)
        this.writeValueBlob(node.value)
        break
      case 'object':
        this.writeU8(2)
        this.writeU32(node.entries.length)
        for (const [key, child] of node.entries) {
          this.writeString(key)
          this.writeHostModuleNode(child)
        }
        break
    }
    return this
  }

  writeImportRebinds(rebinds: readonly ImportRebindPayload[]): this {
    // Wire layout per docs/protocol.md §5.2 (PrefixRun only):
    //   u32   count
    //   for each: String specifier, List<String> path
    this.writeU32(rebinds.length)
    for (const rebind of rebinds) {
      this.writeString(rebind.specifier)
      this.writeU32(rebind.path.length)
      for (const segment of rebind.path)
        this.writeString(segment)
    }
    return this
  }

  writeCall(call: CallPayload): this {
    // CallSpec: `String exportPath` + a value slot holding the
    // pre-serialized argument-array blob.
    this.writeString(call.exportPath)
    this.writeLengthPrefixedBytes(call.argsBlob)
    return this
  }

  writeOptionalCall(call: CallPayload | undefined): this {
    // Optional<CallSpec>: presence byte, then the CallSpec.
    if (call === undefined) {
      this.writeU8(0)
    } else {
      this.writeU8(1)
      this.writeCall(call)
    }
    return this
  }

  writeHeapLimits(heap: WireHeapLimits): this {
    this.writeOptionalU32(heap.memoryMb)
    this.writeOptionalU32(heap.hardMemoryMb)
    return this
  }

  writeRunLimits(limits: ResourceLimits): this {
    // Each field is `Optional<u32>`: the client sends only the limits the
    // caller explicitly set. Absent fields are filled in by the runtime, which
    // owns the default safety posture (see `ResourceLimits` jsdoc). An explicit
    // `0` is distinct from absent — it disables that limit entirely.
    this.writeOptionalU32(limits.cpuTimeMs)
    this.writeOptionalU32(limits.wallTimeMs)
    this.writeOptionalU32(limits.maxExportBytes)
    this.writeOptionalU32(limits.maxStdoutBytes)
    this.writeOptionalU32(limits.maxStderrBytes)
    this.writeOptionalU32(limits.maxBridgeCallBytes)
    this.writeOptionalU32(limits.maxBridgeCalls)
    this.writeOptionalU32(limits.graceMs)
    return this
  }

  toBuffer(): Buffer {
    return Buffer.concat(this.parts)
  }
}

// ── The supervisor's control socket (docs/protocol.md §9) ──────────────────

/**
 * How a process ended; exactly one of the two is set, as on a `ChildProcess`.
 */
export interface ProcessExit {
  code: number | null
  signal: number | null
}

export type SupervisorEvent =
  /**
   * `socket` is below the pool directory.
   */
  | { type: 'ready', id: bigint, pid: number, socket: string }
  | {
    type: 'gone'
    id: bigint
    wasReady: boolean
    otherVersion: boolean
    noMemory: boolean
    /**
     * The supervisor ended it to keep the container from running out of memory.
     */
    containerFull: boolean
    /**
     * Absent if the supervisor ended it or did not see how it ended.
     */
    exit?: ProcessExit
    retryMs: number
    text: string
  }
  | { type: 'unavailable', noMemory: boolean, text: string }

/**
 * What the supervisor says to a {@link encodeJoin}.
 */
export type JoinAnswer =
  | {
    type: 'welcome'
    warmBudgetBytes: number
    hostReserveBytes: number
    binaryPath: string
    /**
     * The main process of the app, whose end ends the supervisor.
     */
    mainPid: number
    mainStart: bigint
    /**
     * The descriptor token (§5.1) of all members.
     */
    secret: Uint8Array
  }
  | { type: 'refused', setting: RefusedSetting, running: string }
  | { type: 'otherVersion', version: string }

export type RefusedSetting = 'memory budget' | 'host reserve' | 'sandbox program' | 'app' | 'OS sandbox'

/**
 * What the caller of `createSandbox` set by hand; a running supervisor with
 * another value refuses the host.
 */
export interface JoinSettings {
  warmBudgetBytes?: number
  hostReserveBytes?: number
  binaryPath?: string
  /**
   * Whether the sandbox process has to lock itself. Named on Linux only.
   */
  osSandbox?: boolean
}

/**
 * The first message to the supervisor.
 * @param app the one whose directory it must be
 * @param secret the one of an earlier `Welcome`
 * @param settings
 */
export function encodeJoin(app: string, secret?: Uint8Array, settings: JoinSettings = {}): Buffer {
  const payload = new PayloadWriter()
    .writeString(VERSION)
    .writeOptionalU64(settings.warmBudgetBytes)
    .writeOptionalU64(settings.hostReserveBytes)
    .writeOptionalString(settings.binaryPath)
  if (settings.osSandbox === undefined)
    payload.writeU8(0)
  else
    payload.writeU8(1).writeU8(Number(settings.osSandbox))
  if (secret === undefined)
    payload.writeU8(0)
  else
    payload.writeU8(1).writeLengthPrefixedBytes(secret)
  payload.writeU8(1).writeString(app)
  return encodeFrame(1, payload.toBuffer())
}

/**
 * Decode the supervisor's first message.
 * @param messageType
 * @param payload
 */
export function decodeJoinAnswer(messageType: number, payload: Uint8Array): JoinAnswer {
  if (messageType !== 4 && messageType !== 5)
    throw new PayloadDecodeError(`not an answer to a join: ${formatByte(messageType)}`)
  const reader = new PayloadReader(payload)
  // Past the version, another version's layout may differ.
  const version = reader.readString()
  if (version !== VERSION)
    return { type: 'otherVersion', version }
  let answer: JoinAnswer
  if (messageType === 4) {
    answer = {
      type: 'welcome',
      warmBudgetBytes: reader.readU64(),
      hostReserveBytes: reader.readU64(),
      binaryPath: reader.readString(),
      mainPid: reader.readU32(),
      mainStart: Buffer.from(reader.readRawBytes(8)).readBigUInt64BE(0),
      secret: reader.readRawBytes(reader.readU32()),
    }
    if (answer.secret.byteLength !== DESCRIPTOR_TOKEN_LEN)
      throw new PayloadDecodeError(`the secret must be ${DESCRIPTOR_TOKEN_LEN} bytes, got ${answer.secret.byteLength}`)
  } else {
    const number = reader.readU8()
    const setting = ([undefined, 'memory budget', 'host reserve', 'sandbox program', 'app', 'OS sandbox'] as const)[number]
    if (setting === undefined)
      throw new PayloadDecodeError(`unknown setting ${number}`)
    answer = { type: 'refused', setting, running: reader.readString() }
  }
  reader.assertDone()
  return answer
}

/**
 * Decode one message of the supervisor after the first.
 * @param messageType
 * @param payload
 */
export function decodeSupervisorEvent(messageType: number, payload: Uint8Array): SupervisorEvent {
  const reader = new PayloadReader(payload)
  const readId = (): bigint => Buffer.from(reader.readRawBytes(8)).readBigUInt64BE(0)
  let event: SupervisorEvent
  if (messageType === 1) {
    event = { type: 'ready', id: readId(), pid: reader.readU32(), socket: reader.readString() }
    // Nothing may lead out of the directory.
    if (event.socket.split('/').some((part) => ['', '.', '..'].includes(part)))
      throw new PayloadDecodeError(`not a path in the pool directory: ${event.socket}`)
  } else if (messageType === 2) {
    const id = readId()
    const wasReady = reader.readBool()
    const otherVersion = reader.readBool()
    const noMemory = reader.readBool()
    const containerFull = reader.readBool()
    const exitKind = reader.readU8()
    const exitValue = reader.readU32()
    event = { type: 'gone', id, wasReady, otherVersion, noMemory, containerFull, retryMs: reader.readU32(), text: reader.readString() }
    if (exitKind !== 0)
      event.exit = exitKind === 1 ? { code: exitValue, signal: null } : { code: null, signal: exitValue }
  } else if (messageType === 3) {
    event = { type: 'unavailable', noMemory: reader.readBool(), text: reader.readString() }
  } else {
    throw new PayloadDecodeError(`unknown supervisor message type ${formatByte(messageType)}`)
  }
  reader.assertDone()
  return event
}

// ── Payload reader ─────────────────────────────────────────────────────────

/**
 * Raised when a frame payload cannot be decoded: truncated data, an invalid
 * presence byte, trailing bytes, or a value blob that does not hold the shape
 * the slot promises. Internal — never surfaces through the public API.
 */
export class PayloadDecodeError extends Error {
  override readonly name = 'PayloadDecodeError'
}

/**
 * Stateful cursor over a frame payload — the mirror of `PayloadReader` in
 * `crates/wire/src/frame.rs`. Every read advances the offset; out-of-bounds reads throw
 * immediately so callers never see partial state.
 */
class PayloadReader {
  private readonly view: DataView
  private offset = 0
  /**
   * Byte length of the blob the last `readValueBlob()` consumed.
   */
  lastValueBlobBytes = 0

  constructor(buf: Uint8Array) {
    // Respect the byteOffset of sliced Uint8Arrays.
    this.view = new DataView(buf.buffer, buf.byteOffset, buf.byteLength)
  }

  get remaining(): number {
    return this.view.byteLength - this.offset
  }

  readU8(): number {
    if (this.remaining < 1)
      throw new PayloadDecodeError('unexpected end of payload reading u8')
    return this.view.getUint8(this.offset++)
  }

  readU32(): number {
    if (this.remaining < 4)
      throw new PayloadDecodeError('unexpected end of payload reading u32')
    const n = this.view.getUint32(this.offset, false) // big-endian
    this.offset += 4
    return n
  }

  readF64(): number {
    if (this.remaining < 8)
      throw new PayloadDecodeError('unexpected end of payload reading f64')
    const n = this.view.getFloat64(this.offset, false) // big-endian
    this.offset += 8
    return n
  }

  /**
   * Read a `u64` (8 big-endian bytes) as a JS number — the u64s on the
   * wire are byte counts (heap, budget, RSS), far below 2^53. A value
   * above that is not a real byte count but frame corruption or
   * misalignment; failing loudly beats returning a silently rounded
   * number.
   */
  readU64(): number {
    if (this.remaining < 8)
      throw new PayloadDecodeError('unexpected end of payload reading u64')
    const n = this.view.getBigUint64(this.offset, false) // big-endian
    this.offset += 8
    if (n > BigInt(Number.MAX_SAFE_INTEGER))
      throw new PayloadDecodeError(`u64 exceeds the JS safe-integer range: ${n}`)
    return Number(n)
  }

  /**
   * Read an `Optional<u64>`: a presence byte, then 8 big-endian bytes.
   * Returned as a JS number — the only u64 on the wire is a heap byte count,
   * far below 2^53.
   */
  readOptionalU64(): number | undefined {
    const present = this.readU8()
    if (present === 0)
      return undefined
    return this.readU64()
  }

  readBool(): boolean {
    const b = this.readU8()
    if (b !== 0 && b !== 1) {
      throw new PayloadDecodeError(
        `invalid bool byte: 0x${b.toString(16).padStart(2, '0')}`,
      )
    }
    return b === 1
  }

  readRawBytes(len: number): Uint8Array {
    if (this.remaining < len) {
      throw new PayloadDecodeError(
        `unexpected end of payload: need ${len} bytes, have ${this.remaining}`,
      )
    }
    const slice = new Uint8Array(
      this.view.buffer,
      this.view.byteOffset + this.offset,
      len,
    )
    this.offset += len
    return slice
  }

  /**
   * Advance past `len` bytes with the same bounds check as {@link readRawBytes}.
   * @param len
   */
  skipBytes(len: number): void {
    if (this.remaining < len) {
      throw new PayloadDecodeError(
        `unexpected end of payload: need ${len} bytes, have ${this.remaining}`,
      )
    }
    this.offset += len
  }

  readString(): string {
    return Buffer.from(this.readRawBytes(this.readU32())).toString('utf8')
  }

  readStringList(): string[] {
    const count = this.readU32()
    const items: string[] = []
    for (let i = 0; i < count; i++) items.push(this.readString())
    return items
  }

  /**
   * Read a `String specifier` + `List<String> path` and return exactly those
   * validated bytes as a latin1 string: the import key, see {@link encodeImportKey}.
   */
  readImportKey(): string {
    const start = this.offset
    this.skipBytes(this.readU32())
    const count = this.readU32()
    for (let i = 0; i < count; i++)
      this.skipBytes(this.readU32())
    return Buffer.from(this.view.buffer, this.view.byteOffset + start, this.offset - start).toString('latin1')
  }

  /**
   * Read a value slot: `u32 byteLength` + V8 serialization blob.
   */
  readValueBlob(): unknown {
    this.lastValueBlobBytes = this.readU32()
    return deserializeValue(this.readRawBytes(this.lastValueBlobBytes))
  }

  /**
   * Read an `Optional<value slot>`: a presence byte, then the slot when set.
   */
  readOptionalValueBlob(): unknown {
    return this.readU8() === 1 ? this.readValueBlob() : undefined
  }

  assertDone(): void {
    if (this.remaining !== 0) {
      throw new PayloadDecodeError(
        `${this.remaining} trailing bytes after expected end of payload`,
      )
    }
  }
}

// ── ResourceLimits ──────────────────────────────────────────────────────────
//
// The wire form is the public `ResourceLimits` from `types.ts` (single source
// of truth — rich jsdoc and `@default` values live there). Every field is
// optional: the client sends only what the caller explicitly set, and the
// runtime fills any absent field from its own defaults. An explicit `0` is
// distinct from absent and disables that limit entirely. `writeRunLimits`
// encodes each field as `Optional<u32>` accordingly; the heap caps travel in
// their own block (`writeHeapLimits`).

// ── ImportBinding (wire form) ───────────────────────────────────────────────

/**
 * One node of a host-module shape tree, mirrored by `HostModuleNode` in the
 * Rust parser (`crates/wire/src/frame.rs`). The tree is plain data — function leaves are bare
 * markers (the runtime assigns handle IDs in tree-walk order), data leaves
 * cross as value blobs, and no JS source is ever generated from the tree.
 */
export type HostModuleNodePayload =
  | { kind: 'function' }
  | { kind: 'data', value: unknown }
  | { kind: 'object', entries: readonly (readonly [string, HostModuleNodePayload])[] }

/**
 * Wire-shaped import declaration for `Run`/`Precompile` payloads.
 *
 * A source module carries ESM text verbatim; a host module carries its shape
 * as ordered `(exportName, node)` pairs. The runtime builds host modules
 * natively — the client generates no sandbox source.
 */
export type ImportBindingPayload =
  | { specifier: string, source: string }
  | { specifier: string, module: readonly (readonly [string, HostModuleNodePayload])[] }

/**
 * One host-import function-leaf rebinding for a `PrefixRun` payload. Only the
 * location crosses the wire — the replacement handler stays in the client's
 * dispatch map. The runtime validates it against the shape declared at
 * precompile time (`ERR_UNDECLARED_BINDING` for undeclared locations,
 * `ERR_FROZEN_BINDING` for frozen ones), unifying enforcement with the
 * Rust-side check for undeclared globals.
 */
export interface ImportRebindPayload {
  specifier: string
  /**
   * Key segments of the function leaf inside the host module
   * (e.g. `['someObj', 'someMethod']`); a key may itself contain dots.
   */
  path: readonly string[]
}

// ── CallPayload ─────────────────────────────────────────────────────────────

/**
 * A host → sandbox function call carried by a `Run`/`PrefixRun` payload.
 *
 * `exportPath` addresses a callable relative to the module's exports
 * (`"named"`, `"default.fetch"`), never `globalThis`. `argsBlob` is **one**
 * pre-serialized V8 blob holding the argument array — the same convention as
 * `BridgeCall` args (identity between arguments preserved). It is produced by
 * `serializeHostValue` in `index.ts`, because draining a `Request` body is
 * async and this encoder is not.
 */
export interface CallPayload {
  exportPath: string
  argsBlob: Uint8Array
}

// ── RunPayload ──────────────────────────────────────────────────────────────

export interface RunPayloadOptions {
  runId: number
  code: string
  filename?: string
  heap?: WireHeapLimits
  limits?: ResourceLimits
  globals?: readonly GlobalDefPayload[]
  imports?: readonly ImportBindingPayload[]
  /**
   * When present, the run's result is the called function's return value
   * instead of the exports, resolved against the freshly evaluated module.
   */
  call?: CallPayload
}

/**
 * Encode a `RunPayload` per `docs/protocol.md` §5.2.
 * @param options
 */
export function encodeRunPayload(options: RunPayloadOptions): Buffer {
  return new PayloadWriter()
    .writeU32(options.runId)
    .writeOptionalString(undefined) // key: Node sends none yet
    .writeString(options.code)
    .writeOptionalString(options.filename)
    .writeHeapLimits(options.heap ?? {})
    .writeRunLimits(options.limits ?? {})
    .writeGlobalDefs(options.globals ?? [])
    .writeImports(options.imports ?? [])
    .writeOptionalCall(options.call)
    .toBuffer()
}

// ── PrecompilePayload ──────────────────────────────────────────

export interface PrecompilePayloadOptions {
  /**
   * Correlation id echoed on the `PrecompileResult`: precompiles are
   * answered on runtime worker threads, so with several in flight on one
   * multiplexed connection the replies can return out of request order —
   * the router matches them by this id (the run frames' leading-id pattern).
   */
  requestId: number
  /**
   * The host-chosen prefix id, 1 to 200 UTF-8 bytes.
   */
  id: string
  code: string
  filename?: string
  /**
   * The prefix's heap caps, applied to every run on it.
   */
  heap?: WireHeapLimits
  globals?: readonly GlobalDefPayload[]
  imports?: readonly ImportBindingPayload[]
}

/**
 * The prefix code hash: SHA-256 over the code + filename bytes, then the
 * globals + imports bytes, as encoded; the first 16 bytes. See `docs/protocol.md` §5.2.
 * @param codeFields
 * @param shapeFields
 */
export function prefixHash(codeFields: Uint8Array, shapeFields: Uint8Array): Buffer {
  return createHash('sha256').update(codeFields).update(shapeFields).digest().subarray(0, 16)
}

/**
 * Encode a `PrecompilePayload` per `docs/protocol.md` §5.2, with the code
 * hash the prefix's runs must carry.
 * @param options
 */
export function encodePrecompilePayload(options: PrecompilePayloadOptions): { payload: Buffer, hash: Buffer } {
  const writer = new PayloadWriter()
    .writeU32(options.requestId)
    .writeBytes(new Uint8Array(16)) // the hash, filled in below
    .writeString(options.id)
    .writeOptionalString(undefined) // key: Node sends none yet
  const written = (): number => writer.parts.reduce((n, part) => n + part.byteLength, 0)
  const codeStart = written()
  writer.writeString(options.code).writeOptionalString(options.filename)
  const codeEnd = written()
  writer.writeHeapLimits(options.heap ?? {})
  const shapeStart = written()
  const payload = writer
    .writeGlobalDefs(options.globals ?? [])
    .writeImports(options.imports ?? [])
    .toBuffer()
  const hash = prefixHash(payload.subarray(codeStart, codeEnd), payload.subarray(shapeStart))
  hash.copy(payload, 4)
  return { payload, hash }
}

/**
 * The code hash in an encoded `PrecompilePayload`.
 * @param payload
 */
export function precompileHashOf(payload: Buffer): Buffer {
  return payload.subarray(4, 20)
}

/**
 * {@link restamp} for an encoded `PrecompilePayload`: its hash follows.
 * @param payload
 * @param from
 * @param to
 */
export function restampPrecompilePayload(payload: Buffer, from: string, to: string): Buffer {
  const out = restamp(payload, from, to)
  const reader = new PayloadReader(out)
  const at = (): number => out.byteLength - reader.remaining
  const skipOptional = (skip: () => void): void => {
    if (reader.readBool())
      skip()
  }
  const skipString = (): void => reader.skipBytes(reader.readU32())
  reader.skipBytes(20)
  skipString()
  skipOptional(skipString)
  const codeStart = at()
  skipString()
  skipOptional(skipString)
  const codeEnd = at()
  skipOptional(() => reader.skipBytes(4))
  skipOptional(() => reader.skipBytes(4))
  prefixHash(out.subarray(codeStart, codeEnd), out.subarray(at())).copy(out, 4)
  return out
}

// ── PrefixRunPayload ────────────────────────────────────────────

export interface PrefixRunPayloadOptions {
  prefixId: string
  /**
   * The code hash sent at precompile; another hash is `ERR_PREFIX_UNKNOWN`.
   */
  hash: Uint8Array
  limits?: ResourceLimits
  globals?: readonly GlobalDefPayload[]
  /**
   * Host-import function-leaf rebindings. The declared module shapes are
   * frozen with the stored prefix on the Rust side; only rebind locations cross.
   */
  importRebinds?: readonly ImportRebindPayload[]
  /**
   * The call into the prefix module's exports; the result is the function's
   * return value.
   */
  call: CallPayload
}

/**
 * Encode a `PrefixRunPayload` per `docs/protocol.md` §5.2.
 * `runId` is managed by the client and injected at call time — not part of
 * the public options interface.
 * @param options
 */
export function encodePrefixRunPayload(
  options: PrefixRunPayloadOptions & { runId: number },
): Buffer {
  return new PayloadWriter()
    .writeU32(options.runId)
    .writeString(options.prefixId)
    .writeBytes(options.hash)
    .writeRunLimits(options.limits ?? {})
    .writeGlobalDefs(options.globals ?? [])
    .writeImportRebinds(options.importRebinds ?? [])
    .writeCall(options.call)
    .toBuffer()
}

// ── DisposePrefixPayload ────────────────────────────────────────────────────

/**
 * Encode a `DisposePrefix` payload: the `u32 requestId` its
 * `DisposePrefixResult` echoes, then the PrefixId string.
 * @param requestId
 * @param prefixId
 */
export function encodeDisposePrefixPayload(requestId: number, prefixId: string): Buffer {
  return new PayloadWriter().writeU32(requestId).writeString(prefixId).toBuffer()
}

// ── TerminatePayload ────────────────────────────────────────────────────────

/**
 * Encode a `Terminate` payload: the RunId (u32) of the run to stop plus a
 * mode byte. Soft (`0`, the default abort) abandons the run at its next
 * turn boundary — nothing is interrupted mid-execution, the instance
 * survives. Hard (`1`, opt-in via `hardAbortSignal`) interrupts executing
 * JS immediately; landing mid-turn costs the instance (see client.ts).
 * @param runId
 * @param hard
 */
export function encodeTerminatePayload(runId: number, hard: boolean): Buffer {
  return new PayloadWriter().writeU32(runId).writeU8(hard ? 1 : 0).toBuffer()
}

// ── BridgeCall decoder (Rust → TS) ───────────────────────────────────────────

export interface BridgeCallInfo {
  /**
   * The owning run's wire id, leading the frame like every other run-scoped
   * frame. 0 only for direct-API runs with no wire identity (never seen by
   * this client). Echoed back on the `BridgeResponse` so the runtime's
   * session demux routes the answer statelessly.
   */
  runId: number
  callId: number
  target: BridgeTarget
  args: unknown[]
}

/**
 * What a `BridgeCall` targets: a global by name (`targetKind = 0`), or a
 * host-module function leaf by its import key (`targetKind = 1`).
 */
export type BridgeTarget =
  | { targetKind: 0, exportName: string }
  | { targetKind: 1, key: string }

/**
 * The handler-map key of a host-module function leaf: its specifier and path
 * in wire encoding (`String` + `List<String>`), as latin1. Unambiguous, and
 * equal to the bytes a `BridgeCall` carries, so dispatch needs no decoding.
 * @param specifier
 * @param path the leaf's key segments
 */
export function encodeImportKey(specifier: string, path: readonly string[]): string {
  const writer = new PayloadWriter().writeString(specifier).writeU32(path.length)
  for (const segment of path)
    writer.writeString(segment)
  return writer.toBuffer().toString('latin1')
}

/**
 * Decode an import key back to its specifier and path, for messages.
 * @param key a key from {@link encodeImportKey} or a `BridgeCall`
 */
export function decodeImportKey(key: string): { specifier: string, path: string[] } {
  const reader = new PayloadReader(Buffer.from(key, 'latin1'))
  return { specifier: reader.readString(), path: reader.readStringList() }
}

/**
 * Decode a `BridgeCallPayload` from a `BridgeCall` frame sent by Rust.
 * Per `docs/protocol.md` §5.4.
 *
 * The whole argument list crosses as **one** value blob holding an array —
 * serializing N arguments together is measurably cheaper than N blobs, and it
 * preserves identity between arguments that reference the same object.
 * @param buf
 */
/**
 * Read just the `callId` off a `BridgeCall` frame payload.
 *
 * `callId` is the first field, ahead of the guest-controlled value blob, so it
 * is still recoverable when {@link decodeBridgeCallPayload} throws on the args.
 * That lets the client answer a call it could not decode instead of stranding
 * the peer on a response that never comes.
 *
 * Returns `undefined` only when the payload is too short to carry one.
 * @param buf
 */
export function peekBridgeCallId(buf: Uint8Array): number | undefined {
  // runId leads the payload; callId is the second field.
  if (buf.byteLength < 8)
    return undefined
  return (
    (buf[4]! << 24) | (buf[5]! << 16) | (buf[6]! << 8) | buf[7]!
  ) >>> 0
}

/**
 * Read just the `runId` off a `BridgeCall` frame payload — the leading
 * field, recoverable even when the args blob fails to decode, so the error
 * response can echo the right run for demux routing.
 * @param buf
 */
export function peekBridgeCallRunId(buf: Uint8Array): number | undefined {
  if (buf.byteLength < 4)
    return undefined
  return (
    (buf[0]! << 24) | (buf[1]! << 16) | (buf[2]! << 8) | buf[3]!
  ) >>> 0
}

export function decodeBridgeCallPayload(buf: Uint8Array): BridgeCallInfo {
  const reader = new PayloadReader(buf)

  const runId = reader.readU32()
  const callId = reader.readU32()
  const targetKindRaw = reader.readU8()
  if (targetKindRaw !== 0 && targetKindRaw !== 1)
    throw new Error(`invalid bridge targetKind: ${targetKindRaw}`)
  const specifierPresent = reader.readU8() === 1
  if (specifierPresent !== (targetKindRaw === 1))
    throw new PayloadDecodeError('BridgeCall specifier must be present exactly for an import target')
  const target: BridgeTarget = targetKindRaw === 0
    ? { targetKind: 0, exportName: reader.readString() }
    : { targetKind: 1, key: reader.readImportKey() }
  const decoded = reader.readValueBlob()
  if (!Array.isArray(decoded)) {
    throw new PayloadDecodeError(
      `BridgeCall args must decode to an array, got ${
        decoded === null ? 'null' : typeof decoded
      }`,
    )
  }
  assertNoArrayHoles(decoded, reader.lastValueBlobBytes)
  return { runId, callId, target, args: decoded }
}

/**
 * Refuse bridge arguments holding an array with holes, at any depth
 * (DESIGN.md §12.1). A dense slot costs at least one wire byte, so array
 * lengths summing past the blob size prove a hole before any index is read.
 * @param args the decoded argument list
 * @param blobBytes byte length of the value blob the arguments arrived in
 */
function assertNoArrayHoles(args: unknown[], blobBytes: number): void {
  const seen = new Set<object>()
  const stack: object[] = [args]
  let slots = 0
  for (let v = stack.pop(); v !== undefined; v = stack.pop()) {
    if (seen.has(v))
      continue
    seen.add(v)
    if (Array.isArray(v)) {
      slots += v.length
      if (slots > blobBytes)
        throw new PayloadDecodeError('bridge call argument contains an array with holes')
      for (let i = 0; i < v.length; i++) {
        if (!(i in v))
          throw new PayloadDecodeError('bridge call argument contains an array with holes')
        const item: unknown = v[i]
        if (item !== null && typeof item === 'object')
          stack.push(item)
      }
      // Named props follow the index keys, which the loop above already visited.
      const keys = Object.keys(v)
      for (let j = v.length; j < keys.length; j++) {
        const item: unknown = (v as unknown as Record<string, unknown>)[keys[j]!]
        if (item !== null && typeof item === 'object')
          stack.push(item)
      }
      continue
    }
    const proto: unknown = Object.getPrototypeOf(v)
    if (proto === Object.prototype || proto === null) {
      // `for..in` over a decoded plain object allocates nothing per key.
      for (const key in v) {
        const item: unknown = (v as Record<string, unknown>)[key]
        if (item !== null && typeof item === 'object')
          stack.push(item)
      }
    } else if (v instanceof Map) {
      for (const k of v.keys()) {
        if (k !== null && typeof k === 'object')
          stack.push(k)
      }
      for (const item of v.values()) {
        if (item !== null && typeof item === 'object')
          stack.push(item)
      }
    } else if (v instanceof Set) {
      for (const item of v) {
        if (item !== null && typeof item === 'object')
          stack.push(item)
      }
    } else if (v instanceof Error) {
      // A decoded Error carries only message, stack and cause.
      if (v.cause !== null && typeof v.cause === 'object')
        stack.push(v.cause)
    }
    // Anything else (Date, RegExp, buffers, host web types, boxed primitives) is a leaf.
  }
}

// ── BridgeResponse encoder (TS → Rust) ──────────────────────────────────────

/**
 * Error reported to the sandbox when a host bridge handler throws or rejects.
 * Mirrors `RunErrorPayload` minus `code` (always `ERR_HOST_BRIDGE`) and
 * `stack` — the host stack is never carried across the bridge because it can
 * expose host file paths and infrastructure details to sandbox code.
 */
export interface BridgeErrorPayload {
  name: string
  message: string
  /**
   * Pre-serialized value blob holding the error's own-enumerable properties
   * beyond `name`/`message`/`stack` (reserved keys). Absent when there are
   * none. The Rust side re-attaches these as direct own properties on the
   * Error it rejects the sandbox promise with.
   *
   * These are host-controlled and cross to untrusted sandbox code verbatim —
   * whatever the handler (or a third-party SDK it re-throws) attached to the
   * error. Sanitising is the handler's responsibility: throw a clean Error
   * rather than forwarding one that may carry credentials or request context.
   * The stack is withheld separately because the runtime populates it
   * implicitly, not the host.
   */
  encodedFields?: Uint8Array
}

/**
 * Build a `BridgeErrorPayload` from whatever a host handler threw.
 *
 * Own-enumerable properties beyond `name`/`message`/`stack` travel as
 * `fields` and reappear as direct own properties on the sandbox-side Error;
 * properties V8 refuses to clone (functions, symbols, …) are silently
 * dropped, mirroring the sandbox → host direction (`RunError.fields`).
 * @param err
 */
export function bridgeErrorPayloadFromUnknown(err: unknown): BridgeErrorPayload {
  // Must never throw: it runs inside a rejection handler whose own failure
  // would be swallowed, leaving the sandbox blocked until the wall timeout.
  try {
    if (typeof err !== 'object' || err === null)
      return { name: 'Error', message: String(err) }

    const obj = err as Record<string, unknown>
    const name = typeof obj.name === 'string' && obj.name.length > 0 ? obj.name : 'Error'
    const message = typeof obj.message === 'string' ? obj.message : String(err)

    const fields: Record<string, unknown> = {}
    let hasFields = false
    for (const key of Object.keys(obj)) {
      if (key === 'name' || key === 'message' || key === 'stack')
        continue
      try {
        const value = obj[key] // may invoke a throwing getter
        serializeValue(value)
        fields[key] = value
        hasFields = true
      } catch {
        continue // not serializable — drop it
      }
    }
    if (!hasFields)
      return { name, message }
    return { name, message, encodedFields: serializeValue(fields) }
  } catch {
    return { name: 'Error', message: 'host handler failed' }
  }
}

/**
 * Encode a `BridgeResponsePayload` per `docs/protocol.md` §5.4.
 *
 * When `ok = true`, `encodedValue` holds the pre-serialized value blob.
 * When `ok = false`, `error` describes the handler rejection. The stack slot
 * is always written as absent — host stacks must not leak into the sandbox.
 * @param runId
 * @param callId
 * @param ok
 * @param encodedValue
 * @param error the handler rejection, when `ok = false`
 */
export function encodeBridgeResponsePayload(
  runId: number,
  callId: number,
  ok: boolean,
  encodedValue?: Uint8Array,
  error?: BridgeErrorPayload,
): Buffer {
  const w = new PayloadWriter()
  // Echo the run id off the BridgeCall being answered — the runtime's
  // session demux routes the response by it, statelessly.
  w.writeU32(runId)
  w.writeU32(callId)
  if (ok) {
    w.writeU8(1) // ok = true
    if (encodedValue !== undefined && encodedValue.byteLength > 0) {
      w.writeU8(1) // value present
      w.writeLengthPrefixedBytes(encodedValue)
    } else {
      w.writeU8(0) // value absent → Undefined
    }
  } else {
    w.writeU8(0) // ok = false
    w.writeString('ERR_HOST_BRIDGE')
    w.writeString(error?.name ?? 'Error')
    w.writeString(error?.message ?? 'host handler failed')
    w.writeU8(0) // stack: never carried host → sandbox
    if (error?.encodedFields !== undefined && error.encodedFields.byteLength > 0) {
      w.writeU8(1) // fields present
      w.writeLengthPrefixedBytes(error.encodedFields)
    } else {
      w.writeU8(0) // no fields
    }
  }
  return w.toBuffer()
}

// ── RunCompletionPayload decoder ───────────────────────────────────────────

export interface DecodedRunCompletion {
  /**
   * Run identifier echoed from the `Run` request.
   */
  runId: number
  /**
   * Runs the runtime is currently granting this host, from the shape of the
   * work it is serving. `0` = no opinion yet, or several sandboxes share the
   * process and `SlotLimit` carries the number. See `SlotPool`.
   */
  slotAllowance: number
  result: RunResult
  /**
   * Post-Result flags: bit 0 = `waitUntil` background work still running,
   * bit 1 = outbound stream bodies open. Nonzero means a `RunComplete`
   * frame follows on this connection. Always 0 on failures.
   */
  backgroundFlags: number
  /**
   * Present only on an `ERR_PREFIX_BROKEN` refusal: the stored cold-start
   * failure the runtime refused the run with.
   */
  prefixCause?: RunError
}

/**
 * `decodeRunCompletionPayload` result for a run that carried a call:
 * the value blob holds the called function's return value, not an exports
 * object.
 */
export interface DecodedCallCompletion {
  runId: number
  /**
   * See {@link DecodedRunCompletion.slotAllowance}.
   */
  slotAllowance: number
  result: CallResult
  /**
   * See {@link DecodedRunCompletion.backgroundFlags}.
   */
  backgroundFlags: number
  /**
   * See {@link DecodedRunCompletion.prefixCause}.
   */
  prefixCause?: RunError
}

/**
 * Decoded `RunComplete` frame payload — the `waitUntil` epilogue's
 * outcome. Mirrors `encode_run_complete_payload` in `wire.rs`.
 */
export interface DecodedRunComplete {
  runId: number
  status: 'settled' | 'truncated' | 'failed'
  durationMs: number
  wallTimeMs: number
  cpuTimeMs: number
  stdout: string[]
  stderr: string[]
  bridgeCalls: BridgeCallEntry[]
  error?: { name: string, message: string }
}

/**
 * Decode a `RunComplete` frame payload.
 * @param buf the frame payload
 * @param droppedCallIds bridge calls the client skipped because the run was
 * already aborted; their records are reported as `dropped`
 */
export function decodeRunCompletePayload(
  buf: Uint8Array,
  droppedCallIds?: ReadonlySet<number>,
): DecodedRunComplete {
  const reader = new PayloadReader(buf)
  const runId = reader.readU32()
  const statusByte = reader.readU8()
  const status = (['settled', 'truncated', 'failed'] as const)[statusByte]
  if (status === undefined) {
    throw new PayloadDecodeError(`unknown RunComplete status byte: ${statusByte}`)
  }
  const durationMs = reader.readF64()
  const wallTimeMs = reader.readF64()
  const cpuTimeMs = reader.readF64()
  const stdout = reader.readStringList()
  const stderr = reader.readStringList()
  const bridgeCalls = readBridgeCallRecords(reader, droppedCallIds)
  const errorPresent = reader.readU8()
  const error = errorPresent === 1
    ? { name: reader.readString(), message: reader.readString() }
    : undefined
  reader.assertDone()
  const decoded: DecodedRunComplete = { runId, status, durationMs, wallTimeMs, cpuTimeMs, stdout, stderr, bridgeCalls }
  if (error !== undefined)
    decoded.error = error
  return decoded
}

/**
 * Streaming bodies — wire constants mirroring the runtime's `types.rs`.
 */
export const STREAM_CHUNK_MAX_BYTES: number = 64 * 1024
export const STREAM_CREDIT_WINDOW_BYTES: number = 256 * 1024
/**
 * Bodies that end within this many bytes take the buffered path unchanged;
 * larger ones stream. Host-side policy, not wire contract.
 */
export const STREAM_PROBE_BYTES: number = 64 * 1024

/**
 * Encode a `StreamChunk` payload: `u32 runId, u32 streamId, Bytes data`.
 * @param runId the run the stream belongs to
 * @param streamId the stream
 * @param data at most {@link STREAM_CHUNK_MAX_BYTES} bytes
 */
export function encodeStreamChunkPayload(runId: number, streamId: number, data: Uint8Array): Buffer {
  const out = Buffer.allocUnsafe(12 + data.byteLength)
  out.writeUInt32BE(runId, 0)
  out.writeUInt32BE(streamId, 4)
  out.writeUInt32BE(data.byteLength, 8)
  Buffer.from(data.buffer, data.byteOffset, data.byteLength).copy(out, 12)
  return out
}

/**
 * Encode a `StreamEnd` payload: `u32 runId, u32 streamId, bool ok,
 * Optional<String> error` (only when `ok = false`).
 * @param runId the run
 * @param streamId the stream
 * @param error present = the source failed with this message
 */
export function encodeStreamEndPayload(runId: number, streamId: number, error?: string): Buffer {
  const writer = new PayloadWriter()
  writer.writeU32(runId)
  writer.writeU32(streamId)
  writer.writeU8(error === undefined ? 1 : 0)
  if (error !== undefined) {
    writer.writeU8(1)
    writer.writeString(error)
  }
  return Buffer.concat(writer.parts)
}

/**
 * Decode a `StreamPull` payload: `u32 runId, u32 streamId, u32 credit`.
 * @param payload the frame payload
 */
export function decodeStreamPullPayload(payload: Uint8Array): { runId: number, streamId: number, credit: number } {
  const reader = new PayloadReader(payload)
  const runId = reader.readU32()
  const streamId = reader.readU32()
  const credit = reader.readU32()
  reader.assertDone()
  return { runId, streamId, credit }
}

/**
 * Decode a `StreamCancel` payload: `u32 runId, u32 streamId, String reason`.
 * @param payload the frame payload
 */
export function decodeStreamCancelPayload(payload: Uint8Array): { runId: number, streamId: number, reason: string } {
  const reader = new PayloadReader(payload)
  const runId = reader.readU32()
  const streamId = reader.readU32()
  const reason = reader.readString()
  reader.assertDone()
  return { runId, streamId, reason }
}

/**
 * Decode a `StreamChunk` payload (outbound direction — runtime → host):
 * `u32 runId, u32 streamId, Bytes data`.
 * @param payload the frame payload
 */
export function decodeStreamChunkPayload(payload: Uint8Array): { runId: number, streamId: number, data: Uint8Array } {
  const reader = new PayloadReader(payload)
  const runId = reader.readU32()
  const streamId = reader.readU32()
  const data = reader.readRawBytes(reader.readU32())
  reader.assertDone()
  return { runId, streamId, data }
}

/**
 * Decode a `StreamEnd` payload (outbound direction): `u32 runId,
 * u32 streamId, bool ok, Optional<String> error`.
 * @param payload the frame payload
 */
export function decodeStreamEndPayload(payload: Uint8Array): { runId: number, streamId: number, error?: string } {
  const reader = new PayloadReader(payload)
  const runId = reader.readU32()
  const streamId = reader.readU32()
  const ok = reader.readU8() === 1
  let error: string | undefined
  if (!ok)
    error = reader.readU8() === 1 ? reader.readString() : 'the sandbox body source failed'
  reader.assertDone()
  const out: { runId: number, streamId: number, error?: string } = { runId, streamId }
  if (error !== undefined)
    out.error = error
  return out
}

/**
 * Encode a `StreamPull` payload for an outbound stream: `u32 runId,
 * u32 streamId, u32 credit` — the consumer read `credit` bytes, the runtime
 * may send that many more.
 * @param runId the run
 * @param streamId the stream
 * @param credit consumed byte count
 */
export function encodeStreamPullPayload(runId: number, streamId: number, credit: number): Buffer {
  const writer = new PayloadWriter()
  writer.writeU32(runId)
  writer.writeU32(streamId)
  writer.writeU32(credit)
  return Buffer.concat(writer.parts)
}

/**
 * Encode a `StreamCancel` payload for an outbound stream: `u32 runId,
 * u32 streamId, String reason` — the consumer dropped the body.
 * @param runId the run
 * @param streamId the stream
 * @param reason forwarded to the guest source's cancel path
 */
export function encodeStreamCancelPayload(runId: number, streamId: number, reason: string): Buffer {
  const writer = new PayloadWriter()
  writer.writeU32(runId)
  writer.writeU32(streamId)
  writer.writeString(reason)
  return Buffer.concat(writer.parts)
}

/**
 * Read just the post-Result flags byte off a `Result` frame payload,
 * without decoding the rest: bit 0 = `waitUntil` work pending, bit 1 =
 * outbound stream bodies open; nonzero = a `RunComplete` frame follows.
 * Both encoders write strict layouts with no trailing bytes, so on a
 * success payload the byte is second-to-last (followed only by the
 * `failurePresent = 0` byte); failures never carry post-Result work.
 * @param payload the raw Result frame payload
 */
export function peekRunCompletionBackgroundFlags(payload: Uint8Array): number {
  if (payload.byteLength < 11)
    return 0
  // runId (4) + slotAllowance (4), then the ok byte.
  const ok = payload[8] === 1
  return ok ? payload[payload.byteLength - 2]! : 0
}

/**
 * Read just the `runId` off a `Result` frame payload, without decoding the rest.
 *
 * The client correlates every `Result` against the `runId` it sent before it
 * accepts the frame as its own, so this runs on a payload that may belong to a
 * different run entirely — decoding the value blob first would be both wasted
 * work and a chance for another run's bytes to throw. `runId` is the first
 * field of the layout documented on {@link decodeRunCompletionPayload}.
 *
 * Returns `undefined` when the payload is too short to carry one, which is
 * itself a desync rather than a run this client can claim.
 * @param buf
 */
export function peekRunCompletionRunId(buf: Uint8Array): number | undefined {
  if (buf.byteLength < 4)
    return undefined
  return (
    (buf[0]! << 24) | (buf[1]! << 16) | (buf[2]! << 8) | buf[3]!
  ) >>> 0
}

/**
 * Read just the runtime's concurrency allowance, the second field. Applied
 * on every completion, so it must not decode the rest. `0` = no opinion.
 * @param buf
 */
export function peekRunCompletionSlotAllowance(buf: Uint8Array): number {
  if (buf.byteLength < 8)
    return 0
  return (
    (buf[4]! << 24) | (buf[5]! << 16) | (buf[6]! << 8) | buf[7]!
  ) >>> 0
}

/**
 * Decode a `SlotLimit` payload per `docs/protocol.md` §5.17.
 * @param buf
 */
export function decodeSlotLimitPayload(buf: Uint8Array): { limit: number, shared: boolean } {
  const reader = new PayloadReader(buf)
  const limit = reader.readU32()
  const shared = reader.readBool()
  reader.assertDone()
  return { limit, shared }
}

/**
 * Decode a `RunCompletionPayload` from a `Result` frame payload.
 *
 * The value blob is one slot either way: pass `resultKind: 'call'` when the
 * run carried a call, so the blob decodes as the return `value` instead of
 * the exports object — the wire does not tag it; the host knows what it
 * asked for.
 *
 * Wire layout per `docs/protocol.md` §5.6:
 * ```
 * u32   runId
 * u8    ok
 * u8    successPresent   (1 when ok = 1)
 *   ValueBlob  exports (or the call's return value)
 *   List<String>  skippedExports
 *   List<String>  stdout
 *   List<String>  stderr
 *   f64  durationMs
 *   f64  wallTimeMs
 *   f64  cpuTimeMs
 *   List<BridgeCallRecord>  bridgeCalls
 *   Optional<u64>  memoryBytes     (absent: refused before it ran; 0: no reading)
 * u8    failurePresent   (1 when ok = 0)
 *   String  code
 *   String  name
 *   String  message
 *   Optional<String>  stack
 *   Optional<ValueBlob>  fields
 *   List<String>  stdout
 *   List<String>  stderr
 *   f64  durationMs
 *   f64  wallTimeMs
 *   f64  cpuTimeMs
 *   List<BridgeCallRecord>  bridgeCalls
 *   Optional<u64>  memoryBytes     (absent: refused before it ran; 0: no reading)
 * ```
 * @param buf
 * @param resultKind
 * @param droppedCallIds
 * @param started whether a `Started` frame arrived for the run; a failure carries it
 */
export function decodeRunCompletionPayload(
  buf: Uint8Array,
  resultKind?: undefined,
  droppedCallIds?: ReadonlySet<number>,
  started?: boolean,
): DecodedRunCompletion
export function decodeRunCompletionPayload(
  buf: Uint8Array,
  resultKind: 'call',
  droppedCallIds?: ReadonlySet<number>,
  started?: boolean,
): DecodedCallCompletion
export function decodeRunCompletionPayload(
  buf: Uint8Array,
  resultKind?: 'call',
  droppedCallIds?: ReadonlySet<number>,
  started = true,
): DecodedRunCompletion | DecodedCallCompletion {
  const reader = new PayloadReader(buf)
  const runId = reader.readU32()
  const slotAllowance = reader.readU32()
  const ok = reader.readBool()

  if (ok) {
    const successPresent = reader.readU8()
    if (successPresent !== 1) {
      throw new PayloadDecodeError(
        'expected success present byte = 1 when ok = true',
      )
    }
    const valueRaw = reader.readValueBlob()
    const skippedExports = reader.readStringList()
    const stdout = reader.readStringList()
    const stderr = reader.readStringList()
    const durationMs = reader.readF64()
    const wallTimeMs = reader.readF64()
    const cpuTimeMs = reader.readF64()
    const bridgeCalls = readBridgeCallRecords(reader, droppedCallIds)
    const memoryBytes = reader.readOptionalU64()
    const backgroundFlags = reader.readU8()
    reader.readU8() // failurePresent = 0; consumed for forward-compat

    reader.assertDone()
    if (resultKind === 'call') {
      return {
        runId,
        slotAllowance,
        backgroundFlags,
        result: {
          status: 'completed',
          ok: true,
          value: valueRaw,
          stdout,
          stderr,
          durationMs,
          wallTimeMs,
          cpuTimeMs,
          bridgeCalls,
          memoryBytes,
        },
      }
    }
    return {
      runId,
      slotAllowance,
      backgroundFlags,
      result: {
        status: 'completed',
        ok: true,
        exports: exportsBlobToExports(valueRaw),
        skippedExports,
        stdout,
        stderr,
        durationMs,
        wallTimeMs,
        cpuTimeMs,
        bridgeCalls,
        memoryBytes,
      },
    }
  }

  reader.readU8() // successPresent = 0
  const failurePresent = reader.readU8()
  if (failurePresent !== 1) {
    throw new PayloadDecodeError(
      'expected failure present byte = 1 when ok = false',
    )
  }
  // May be a SetupErrorCode, which the caller throws instead of returning.
  const code = reader.readString() as RunErrorCode
  const name = reader.readString()
  const message = reader.readString()
  const stackPresent = reader.readU8()
  const stack = stackPresent === 1 ? reader.readString() : undefined
  const fields = reader.readOptionalValueBlob() as Record<string, unknown> | undefined
  const reset = readResetInfo(reader)
  const stage = readPrefixStage(reader)
  const prefixCause = readErrorCause(reader)
  const stdout = reader.readStringList()
  const stderr = reader.readStringList()
  const durationMs = reader.readF64()
  const wallTimeMs = reader.readF64()
  const cpuTimeMs = reader.readF64()
  const bridgeCalls = readBridgeCallRecords(reader, droppedCallIds)
  const memoryBytes = reader.readOptionalU64()

  reader.assertDone()
  return {
    runId,
    slotAllowance,
    backgroundFlags: 0,
    result: {
      status: 'failed',
      ok: false,
      started,
      error: { code, name, message, stack, fields, ...reset, ...stage },
      stdout,
      stderr,
      durationMs,
      wallTimeMs,
      cpuTimeMs,
      bridgeCalls,
      memoryBytes,
    },
    ...(prefixCause === undefined ? {} : { prefixCause }),
  }
}

/**
 * The stage byte trailing every `RunErrorPayload`: `1` when the prefix failed
 * to evaluate on this run's cold start. A spreadable fragment, so run-stage
 * errors add nothing.
 * @param reader
 */
function readPrefixStage(reader: PayloadReader): { stage: 'prefix' } | Record<never, never> {
  const byte = reader.readU8()
  if (byte === 0)
    return {}
  if (byte !== 1)
    throw new PayloadDecodeError(`invalid prefix-stage byte: ${byte}`)
  return { stage: 'prefix' }
}

/**
 * The optional cause trailing every `RunErrorPayload`, present only on an
 * `ERR_PREFIX_BROKEN` refusal: the stored cold-start failure's code, name,
 * message and stack.
 * @param reader
 */
function readErrorCause(reader: PayloadReader): RunError | undefined {
  const present = reader.readU8()
  if (present === 0)
    return undefined
  if (present !== 1)
    throw new PayloadDecodeError(`invalid error-cause presence byte: ${present}`)
  const code = reader.readString() as RunErrorCode
  const name = reader.readString()
  const message = reader.readString()
  const stackPresent = reader.readU8()
  const stack = stackPresent === 1 ? reader.readString() : undefined
  return stack === undefined ? { code, name, message } : { code, name, message, stack }
}

/**
 * The `ERR_INSTANCE_RESET` extras trailing every `RunErrorPayload`: an
 * optional cause class + culprit run id, present only on that code. Returned
 * as a spreadable fragment so plain errors add nothing to the error object.
 * @param reader
 */
function readResetInfo(
  reader: PayloadReader,
): { resetCause: ResetCause, culpritRunId: number } | undefined {
  const present = reader.readU8()
  if (present === 0)
    return undefined
  if (present !== 1)
    throw new PayloadDecodeError(`invalid reset-info presence byte: ${present}`)
  const causeByte = reader.readU8()
  const causes: readonly ResetCause[] = ['cpu', 'memory', 'abort', 'internal', 'wall', 'unsupported']
  const resetCause = causes[causeByte]
  if (resetCause === undefined)
    throw new PayloadDecodeError(`invalid instance-reset cause byte: ${causeByte}`)
  return { resetCause, culpritRunId: reader.readU32() }
}

/**
 * Decode `List<BridgeCallRecord>` per `docs/protocol.md` §5.6. Names arrive
 * already resolved — the runtime owns the import handle table and the shim
 * naming convention, so no client-side mapping remains.
 * @param reader
 * @param droppedCallIds
 */
function readBridgeCallRecords(
  reader: PayloadReader,
  droppedCallIds?: ReadonlySet<number>,
): BridgeCallEntry[] {
  const count = reader.readU32()
  const entries: BridgeCallEntry[] = []
  for (let i = 0; i < count; i++) {
    const name = reader.readString()
    const startMs = reader.readF64()
    const durationMs = reader.readF64()
    const argBytes = reader.readU32()
    const responseBytes = reader.readU32()
    const callId = reader.readU32()
    const outcome = reader.readU8()
    const base = { name, startMs, durationMs, argBytes, responseBytes }
    // The runtime cannot tell a call the client never dispatched from one
    // whose answer came too late; only the client knows which it skipped.
    let reason: BridgeCallFailureReason
    switch (outcome) {
      case 0:
        entries.push({ ...base, ok: true })
        continue
      case 1:
        reason = 'blocked'
        break
      case 2:
        reason = 'error'
        break
      case 3:
        reason = droppedCallIds?.has(callId) ? 'dropped' : 'unanswered'
        break
      default:
        throw new PayloadDecodeError(`unknown bridge call outcome byte: ${outcome}`)
    }
    entries.push({ ...base, ok: false, reason })
  }
  return entries
}

function exportsBlobToExports(raw: unknown): SandboxExports {
  if (raw === null || typeof raw !== 'object' || Array.isArray(raw)) {
    throw new PayloadDecodeError(
      `exports must decode to an object, got: ${
        Array.isArray(raw) ? 'array' : typeof raw
      }`,
    )
  }
  return raw as SandboxExports
}

// ── PrecompileResultPayload decoder ────────────────────────────────────────

export type PrecompileResult =
  | { ok: true, requestId: number }
  | { ok: false, requestId: number, error: { code: string, name: string, message: string, stack?: string } }

/**
 * The leading `u32 requestId` of a `PrecompileResult` or
 * `DisposePrefixResult` payload — how the router matches a reply to its
 * in-flight request (replies can return out of request order; see
 * `PrecompilePayloadOptions.requestId`). `undefined` when the payload is
 * too short to carry one.
 * @param buf
 */
export function peekRequestId(buf: Uint8Array): number | undefined {
  if (buf.byteLength < 4)
    return undefined
  return Buffer.from(buf.buffer, buf.byteOffset, 4).readUInt32BE(0)
}

/**
 * Decode a `PrecompileResultPayload` from a `PrecompileResult` frame.
 *
 * Wire layout per `docs/protocol.md` §5.7:
 * ```
 * u32   requestId          (echo of the Precompile's)
 * u8    ok
 * u8    errorPresent      (1 when ok = false)
 *   RunErrorPayload  error
 * ```
 * @param buf
 */
export function decodePrecompileResultPayload(buf: Uint8Array): PrecompileResult {
  const reader = new PayloadReader(buf)
  const requestId = reader.readU32()
  const ok = reader.readBool()

  if (ok) {
    reader.readU8() // errorPresent = 0
    reader.assertDone()
    return { ok: true, requestId }
  }

  const errorPresent = reader.readU8()
  if (errorPresent !== 1)
    throw new PayloadDecodeError('expected error present byte = 1 when ok = false')
  const code = reader.readString()
  const name = reader.readString()
  const message = reader.readString()
  const stackPresent = reader.readU8()
  const stack = stackPresent === 1 ? reader.readString() : undefined
  reader.readOptionalValueBlob() // consume; precompile errors never carry fields
  readResetInfo(reader) // consume; precompile errors never carry one
  readPrefixStage(reader) // consume; never set before a run
  readErrorCause(reader) // consume; only ERR_PREFIX_BROKEN carries one
  reader.assertDone()
  return { ok: false, requestId, error: { code, name, message, stack } }
}

/**
 * The runtime's capacity/usage snapshot as decoded off a `StatsResult`
 * frame. Raw registry numbers; `sandbox.stats()` merges them with
 * host-side pool counters into the public `SandboxStats` shape.
 */
export interface RuntimeStatsPayload {
  /**
   * Runs of the asking sandbox, on all its connections, those with
   * `waitUntil` work left included. Everything below is the whole process's.
   */
  activeRuns: number
  /**
   * Warm instances currently serving at least one run.
   */
  warmBusy: number
  /**
   * Idle warm instances ready for reuse.
   */
  warmIdle: number
  /**
   * Summed memory of the idle instances, in bytes: last-call or settled readings.
   */
  idleMemoryBytes: number
  /**
   * The warm budget in bytes the runtime sheds against (never 0).
   */
  warmBudgetBytes: number
  /**
   * The runtime process's own resident set size in bytes at snapshot time
   * (0 when unreadable) — the signal both capacity lines act on.
   */
  rssBytes: number
  /**
   * The isolate admission line in bytes (90% of container limit − host
   * reserve); 0 = no container limit readable, line disabled.
   */
  hardLineBytes: number
  /**
   * True while the shedding latch is held: the child's RSS reached the
   * warm budget and has not yet fallen back to 4/5 of it.
   */
  underPressure: boolean
  /**
   * Per-prefix instance counts, sorted by prefix id.
   */
  prefixes: { prefixId: string, idle: number, busy: number }[]
}

/**
 * Decode a `StatsPayload` from a `StatsResult` frame.
 *
 * Wire layout per `docs/protocol.md` §5.7:
 * ```
 * u32   activeRuns
 * u32   warmBusy
 * u32   warmIdle
 * u64   idleMemoryBytes
 * u64   warmBudgetBytes
 * u64   rssBytes
 * u64   hardLineBytes
 * u8    underPressure
 * u32   prefixCount, then per prefix:
 *   String  prefixId
 *   u32     idle
 *   u32     busy
 * ```
 * @param buf the `StatsResult` frame payload
 */
export function decodeStatsPayload(buf: Uint8Array): RuntimeStatsPayload {
  const reader = new PayloadReader(buf)
  const activeRuns = reader.readU32()
  const warmBusy = reader.readU32()
  const warmIdle = reader.readU32()
  const idleMemoryBytes = reader.readU64()
  const warmBudgetBytes = reader.readU64()
  const rssBytes = reader.readU64()
  const hardLineBytes = reader.readU64()
  // readBool, not readU8: any byte other than 0/1 here means the frame is
  // misaligned — fail loudly (strict frame handling on the control path).
  const underPressure = reader.readBool()
  const prefixCount = reader.readU32()
  const prefixes: RuntimeStatsPayload['prefixes'] = []
  for (let i = 0; i < prefixCount; i++) {
    const prefixId = reader.readString()
    const idle = reader.readU32()
    const busy = reader.readU32()
    prefixes.push({ prefixId, idle, busy })
  }
  reader.assertDone()
  return { activeRuns, warmBusy, warmIdle, idleMemoryBytes, warmBudgetBytes, rssBytes, hardLineBytes, underPressure, prefixes }
}

export function parseTsToRustMessageType(
  byte: number,
): TsToRustMessageType {
  switch (byte) {
    case TsToRustMessageTypes.Authenticate:
    case TsToRustMessageTypes.Run:
    case TsToRustMessageTypes.Precompile:
    case TsToRustMessageTypes.PrefixRun:
    case TsToRustMessageTypes.DisposePrefix:
    case TsToRustMessageTypes.BridgeResponse:
    case TsToRustMessageTypes.Terminate:
    case TsToRustMessageTypes.Stats:
    case TsToRustMessageTypes.StreamPull:
    case TsToRustMessageTypes.StreamCancel:
    case TsToRustMessageTypes.Close:
    case TsToRustMessageTypes.ListPrefixes:
    case TsToRustMessageTypes.Piece:
      return byte
    default:
      throw new Error(`unknown TS->Rust message type: ${formatByte(byte)}`)
  }
}

export function parseRustToTsMessageType(
  byte: number,
): RustToTsMessageType {
  switch (byte) {
    case RustToTsMessageTypes.BridgeCall:
    case RustToTsMessageTypes.Result:
    case RustToTsMessageTypes.PrecompileResult:
    case RustToTsMessageTypes.Log:
    case RustToTsMessageTypes.Hello:
    case RustToTsMessageTypes.StatsResult:
    case RustToTsMessageTypes.RunComplete:
    case RustToTsMessageTypes.StreamPull:
    case RustToTsMessageTypes.StreamCancel:
    case RustToTsMessageTypes.StreamChunk:
    case RustToTsMessageTypes.StreamEnd:
    case RustToTsMessageTypes.DisposePrefixResult:
    case RustToTsMessageTypes.ListPrefixesResult:
    case RustToTsMessageTypes.Started:
    case RustToTsMessageTypes.Piece:
    case RustToTsMessageTypes.SlotLimit:
      return byte
    default:
      throw new Error(`unknown Rust->TS message type: ${formatByte(byte)}`)
  }
}

function formatByte(byte: number): string {
  return `0x${byte.toString(16).padStart(2, '0')}`
}
